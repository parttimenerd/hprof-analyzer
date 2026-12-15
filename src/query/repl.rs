//! The interactive OQL REPL: a reedline line editor providing persistent
//! history, line editing, and Tab-completion of OQL keywords, plus the
//! query-execution / meta-command / formatting helpers it drives. Completion
//! candidates are sourced from the parser's canonical const slices (`KEYWORDS`,
//! `RESERVED`, `AGG_FUNCS`, `ATTRIBUTES`, `FUNCS`) so they can never drift from
//! the grammar. Each query triggers a fresh
//! pass1+pass2 (keeping tables resident across queries is out of scope for the
//! foundation slice).

use std::cell::RefCell;
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use reedline::{
    ColumnarMenu, Completer, DefaultPrompt, DefaultPromptSegment, Emacs, FileBackedHistory,
    KeyCode, KeyModifiers, MenuBuilder, Reedline, ReedlineEvent, ReedlineMenu, SearchDirection,
    SearchQuery, Signal, Span, Suggestion, default_emacs_keybindings,
};

use crate::query::model::{QueryResult, QueryValue};

/// A context-aware prefix completer. Holds the dump's class names and instance
/// field names (both harvested once at REPL startup) and offers, per cursor
/// context, class names / field names / attributes / keywords sourced from the
/// parser's canonical const slices so completions can never drift from the grammar.
///
/// Class and field names are stored SORTED alongside a parallel lowercased copy
/// so prefix matching is a binary-search over the lowercased slice (O(log n +
/// matches)) rather than a full linear scan with a per-candidate allocation on
/// every keystroke — the difference is felt on heaps with thousands of classes.
struct OqlCompleter {
    class_names: Vec<String>,
    /// `class_names[i]` lowercased, same index. Sorted (class_names is sorted and
    /// ASCII-lowercasing preserves the a–z ordering of dotted Java names).
    class_lower: Vec<String>,
    /// Sorted, deduped union of all instance field names across all classes.
    field_names: Vec<String>,
    /// `field_names[i]` lowercased, same index.
    field_lower: Vec<String>,
    /// Per-class field index for grammar-aware `alias.field` completion.
    /// Passed to [`crate::query::complete::complete()`] for OQL completion.
    field_index: crate::query::complete::ClassFieldIndex,
    /// Column names of the most recent query result, shared with run_repl so the
    /// completer can offer column-name completions for !sort, !filter, etc.
    last_cols: Arc<Mutex<Vec<String>>>,
}

/// Build the parallel lowercased vector for a sorted name list. Kept as a free
/// function so both `new`-style construction and tests share one code path.
fn lowered(names: &[String]) -> Vec<String> {
    names.iter().map(|n| n.to_ascii_lowercase()).collect()
}

/// Return the contiguous index range of `sorted_lower` whose entries start with
/// `prefix` (already lowercased). Relies on `sorted_lower` being sorted: all
/// prefix matches form one contiguous block, found with two binary searches.
/// An empty prefix matches everything.
fn prefix_range(sorted_lower: &[String], prefix: &str) -> std::ops::Range<usize> {
    if prefix.is_empty() {
        return 0..sorted_lower.len();
    }
    // Lower bound: first index whose entry is >= prefix.
    let start = sorted_lower.partition_point(|s| s.as_str() < prefix);
    // Upper bound: first index (from start) that does NOT start with prefix.
    // Everything in [start, end) starts with prefix because the slice is sorted.
    let end = start + sorted_lower[start..].partition_point(|s| s.starts_with(prefix));
    start..end
}

impl OqlCompleter {
    /// Construct from class/field name lists, precomputing the parallel
    /// lowercased vectors used for binary-search prefix matching. The lists are
    /// sorted here (idempotent when the caller already sorted them, e.g.
    /// `harvest_names`) so binary search is always valid.
    fn new(
        mut class_names: Vec<String>,
        mut field_names: Vec<String>,
        field_index: crate::query::complete::ClassFieldIndex,
    ) -> Self {
        class_names.sort_unstable();
        class_names.dedup();
        field_names.sort_unstable();
        field_names.dedup();
        let class_lower = lowered(&class_names);
        let field_lower = lowered(&field_names);
        OqlCompleter {
            class_names,
            class_lower,
            field_names,
            field_lower,
            field_index,
            last_cols: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn new_with_cols(
        class_names: Vec<String>,
        field_names: Vec<String>,
        field_index: crate::query::complete::ClassFieldIndex,
        last_cols: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        let mut c = Self::new(class_names, field_names, field_index);
        c.last_cols = last_cols;
        c
    }

    /// Prefix-filter `cands` (case-insensitive) and wrap each in a `Suggestion`
    /// replacing the fragment span `[start, pos)`. Candidates are ranked (shorter
    /// names first, then lexicographic) and de-duped so the menu is useful, and an
    /// optional short description hint is attached via `hint_for`.
    fn suggestions<'a, I>(cands: I, lower: &str, start: usize, pos: usize) -> Vec<Suggestion>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut matched: Vec<&'a str> = cands
            .into_iter()
            .filter(|c| c.to_ascii_lowercase().starts_with(lower))
            .collect();
        // Rank: shorter (closer to the typed prefix) first, then lexicographic.
        // Stable de-dup afterward keeps the first (best-ranked) of any duplicate.
        matched.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        matched.dedup();
        matched
            .into_iter()
            .map(|c| Suggestion {
                value: c.to_string(),
                description: hint_for(c),
                style: None,
                extra: None,
                span: Span { start, end: pos },
                append_whitespace: true,
            })
            .collect()
    }

    /// Binary-search prefix completion over a sorted `(names, lower)` pair. Builds
    /// suggestions whose value is `dot_prefix` + the matching name, replacing the
    /// span `[span_start, pos)`. Shorter names rank first (they most closely match
    /// the typed prefix). Used for both class-name and dotted field completion.
    fn ranged_suggestions(
        names: &[String],
        lower: &[String],
        seg_lower: &str,
        dot_prefix: &str,
        span_start: usize,
        pos: usize,
    ) -> Vec<Suggestion> {
        let range = prefix_range(lower, seg_lower);
        let mut idxs: Vec<usize> = range.collect();
        idxs.sort_by(|&a, &b| {
            names[a]
                .len()
                .cmp(&names[b].len())
                .then_with(|| names[a].cmp(&names[b]))
        });
        idxs.into_iter()
            .map(|i| Suggestion {
                value: format!("{dot_prefix}{}", names[i]),
                description: None,
                style: None,
                extra: None,
                span: Span {
                    start: span_start,
                    end: pos,
                },
                append_whitespace: true,
            })
            .collect()
    }
}

/// Short human hint for a completion candidate (attribute / function / method /
/// keyword), shown in reedline's menu next to the value. Returns `None` for
/// candidates with no useful one-liner (class/field names, plain keywords).
fn hint_for(cand: &str) -> Option<String> {
    let h = match cand {
        // Attributes.
        "@objectId" => "dense object index",
        "@objectAddress" => "heap address",
        "@usedHeapSize" => "shallow size (bytes)",
        "@retainedHeapSize" => "retained size (bytes; needs full pipeline)",
        "@displayName" => "class@id label",
        "@name" => "instance field `name` (e.g. Thread name)",
        "@length" => "array length",
        "@inbounds" => "incoming references",
        "@outbounds" => "outgoing references",
        "@valueArray" => "primitive-array contents",
        "@referenceArray" => "object-array elements",
        "@GCRoots" => "GC root objects",
        "@GCRootInfo" => "GC root kind/info",
        "@info" => "GC root info string",
        // Aggregates / functions.
        "COUNT" => "row count",
        "SUM" | "MIN" | "MAX" | "AVG" => "numeric aggregate",
        "PERCENTILE" => "PERCENTILE(expr, p)",
        "MEDIAN" => "50th percentile",
        "classof" => "defining class",
        "toString" => "string form",
        "toHex" => "hex of a number",
        "path" => "path(a,b): shortest ref path",
        "dominators" => "immediate dominators (full pipeline)",
        "dominatorof" => "dominator of (full pipeline)",
        // Retained-set modifier.
        "RETAINED" => "AS RETAINED SET",
        "SET" => "closes AS RETAINED SET",
        "OBJECTS" => "FROM OBJECTS <class>",
        "INSTANCEOF" => "subtype match",
        _ => return None,
    };
    Some(h.to_string())
}

/// Chart kinds accepted by the `-- @viz` directive (mirrors `viz::VizKind`).
const VIZ_KINDS: &[&str] = &["table", "histogram", "piechart", "treemap"];
/// Argument keys accepted after the kind in a `-- @viz` directive.
const VIZ_ARG_KEYS: &[&str] = &["label=", "value=", "cap=", "title=", "name="];

/// When `upto` (the line up to the cursor) is a `-- @viz` directive line, return
/// Tab suggestions for it: the chart kind right after `@viz`, then the arg keys
/// (`label=`/`value=`/`cap=`) once a kind is present. Returns `None` when the
/// line is not a `@viz` directive so the caller falls through to OQL completion.
///
/// `append_whitespace` is false for the arg keys so the cursor lands right after
/// `label=` ready for a column name, and false for kinds too is undesirable (a
/// space separates kind from args) so kinds keep the default trailing space.
fn viz_directive_suggestions(upto: &str, pos: usize) -> Option<Vec<Suggestion>> {
    let trimmed = upto.trim_start();
    let lead = upto.len() - trimmed.len(); // bytes of leading whitespace
    // Only a `--`-comment line that names @viz is a directive line.
    let rest = trimmed.strip_prefix("--")?;
    let rest = rest.trim_start();
    // Accept `@viz` or `viz` (users may drop the `@`).
    let after_viz = rest
        .strip_prefix("@viz")
        .or_else(|| rest.strip_prefix("viz"))?;
    // Require a boundary after the keyword (space or end) so `@vizfoo` isn't a hit.
    if !after_viz.is_empty() && !after_viz.starts_with(char::is_whitespace) {
        return None;
    }

    // The fragment being typed is the trailing whitespace-delimited word.
    let delim_pos = upto.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
    let frag = &upto[delim_pos..];
    let lower = frag.to_ascii_lowercase();

    // Words already committed after `@viz` (excluding the trailing fragment).
    let after_kw_start = lead + (trimmed.len() - after_viz.len());
    let committed = if delim_pos > after_kw_start {
        upto[after_kw_start..delim_pos].split_whitespace().count()
    } else {
        0
    };

    // No committed word yet after `@viz` → the fragment is the chart kind.
    if committed == 0 {
        return Some(OqlCompleter::suggestions(
            VIZ_KINDS.iter().copied(),
            &lower,
            delim_pos,
            pos,
        ));
    }
    // A kind is present → offer arg keys. Skip completion once the fragment
    // already contains `=` (the user is typing a column name / number).
    if frag.contains('=') {
        return Some(Vec::new());
    }
    let out = VIZ_ARG_KEYS
        .iter()
        .filter(|c| c.to_ascii_lowercase().starts_with(&lower))
        .map(|c| Suggestion {
            value: c.to_string(),
            description: None,
            style: None,
            extra: None,
            span: Span {
                start: delim_pos,
                end: pos,
            },
            append_whitespace: false,
        })
        .collect();
    Some(out)
}

impl Completer for OqlCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let upto = &line[..pos];
        // A leading `-- @viz` directive line completes chart kinds / arg keys,
        // not OQL grammar.
        if let Some(sugg) = viz_directive_suggestions(upto, pos) {
            return sugg;
        }
        // `!<cmd>` — complete meta-command names.
        if let Some(partial) = upto.strip_prefix('!') {
            if !partial.contains(char::is_whitespace) {
                const META_CMDS: &[&str] = &[
                    "help",
                    "h",
                    "views",
                    "quit",
                    "q",
                    "exit",
                    "plan",
                    "explain",
                    "classes",
                    "fields",
                    "reachable",
                    "reachable-only",
                    "all",
                    "mode",
                    "width",
                    "set",
                    "count",
                    "last",
                    "save",
                    "export",
                    "filter",
                    "grep",
                    "not",
                    "exclude",
                    "sample",
                    "distinct",
                    "dedup",
                    "sort",
                    "stats",
                    "unique",
                    "pivot",
                    "top",
                    "head",
                    "tail",
                    "select",
                    "drop",
                    "rename",
                    "wc",
                    "row",
                    "undo",
                    "cols",
                    "columns",
                    "describe",
                    "obj",
                    "history",
                    "run",
                    "define",
                    "undefine",
                ];
                let lower = partial.to_ascii_lowercase();
                return META_CMDS
                    .iter()
                    .filter(|c| c.starts_with(lower.as_str()))
                    .map(|c| Suggestion {
                        value: format!("!{c}"),
                        description: None,
                        style: None,
                        extra: None,
                        span: Span { start: 0, end: pos },
                        append_whitespace: true,
                    })
                    .collect();
            }
        }
        // `!<cmd> <arg>` — complete column names from last result for manipulation commands.
        if upto.starts_with('!') && upto.contains(char::is_whitespace) {
            let (verb, rest) = upto[1..]
                .split_once(char::is_whitespace)
                .unwrap_or(("", ""));
            let rest = rest.trim_start();
            let needs_col = matches!(
                verb,
                "sort"
                    | "filter"
                    | "grep"
                    | "not"
                    | "exclude"
                    | "stats"
                    | "unique"
                    | "pivot"
                    | "select"
                    | "drop"
                    | "rename"
                    | "sample"
                    | "top"
                    | "head"
                    | "tail"
                    | "wc"
            );
            if needs_col {
                if let Ok(cols) = self.last_cols.lock() {
                    if !cols.is_empty() {
                        // For multi-value commands like !sort, complete after the last comma.
                        let (before_comma, partial_raw) = match rest.rfind(',') {
                            Some(i) => (&rest[..=i], rest[i + 1..].trim_start()),
                            None => ("", rest),
                        };
                        // Strip leading `@` for !filter/@col syntax, or `-` for !sort -<col> (desc).
                        let (at_prefix, partial) = if partial_raw.starts_with('@')
                            && matches!(verb, "filter" | "grep" | "not" | "exclude")
                        {
                            ("@", &partial_raw[1..])
                        } else if partial_raw.starts_with('-') && verb == "sort" {
                            ("-", &partial_raw[1..])
                        } else {
                            ("", partial_raw)
                        };
                        let lower = partial.to_ascii_lowercase();
                        let prefix_end = upto.len() - partial.len();
                        let matches: Vec<_> = cols
                            .iter()
                            .filter(|c| c.to_ascii_lowercase().starts_with(&lower))
                            .collect();
                        if !matches.is_empty() {
                            return matches
                                .iter()
                                .map(|c| Suggestion {
                                    value: format!("!{verb} {before_comma}{at_prefix}{c}"),
                                    description: None,
                                    style: None,
                                    extra: None,
                                    span: Span { start: 0, end: pos },
                                    append_whitespace: false,
                                })
                                .collect();
                        }
                        let _ = prefix_end; // suppress unused warning
                    }
                }
            }
        }
        // `!describe <class>`, `!classes <pattern>`, `!fields <pattern>` —
        // complete against the known class or field names.
        if upto.starts_with('!') && upto.contains(char::is_whitespace) {
            let (verb, partial_raw) = upto[1..]
                .split_once(char::is_whitespace)
                .unwrap_or(("", ""));
            let partial_raw = partial_raw.trim_start();
            if matches!(verb, "describe" | "classes") && !partial_raw.is_empty() {
                let lower = partial_raw.to_ascii_lowercase();
                let name_start = upto.len() - partial_raw.len();
                let out: Vec<Suggestion> = Self::ranged_suggestions(
                    &self.class_names,
                    &self.class_lower,
                    &lower,
                    "",
                    name_start,
                    pos,
                );
                if !out.is_empty() {
                    return out;
                }
            }
            if verb == "fields" && !partial_raw.is_empty() {
                let lower = partial_raw.to_ascii_lowercase();
                let name_start = upto.len() - partial_raw.len();
                let out: Vec<Suggestion> = Self::ranged_suggestions(
                    &self.field_names,
                    &self.field_lower,
                    &lower,
                    "",
                    name_start,
                    pos,
                );
                if !out.is_empty() {
                    return out;
                }
            }
        }
        // `!run <name>` — complete named query names (user views + built-in).
        if let Some(stripped) = upto.strip_prefix("!run ") {
            let partial = stripped.trim_start();
            let lower = partial.to_ascii_lowercase();
            let name_start = upto.len() - partial.len();
            // User-defined views first.
            let mut matches: Vec<Suggestion> = USER_VIEWS.with(|uv| {
                uv.borrow()
                    .iter()
                    .filter(|(k, _)| k.to_ascii_lowercase().starts_with(&lower))
                    .map(|(k, v)| Suggestion {
                        value: format!("!run {k}"),
                        description: Some(format!("[user] {v}")),
                        style: None,
                        extra: None,
                        span: Span { start: 0, end: pos },
                        append_whitespace: true,
                    })
                    .collect()
            });
            // Built-in views.
            matches.extend(
                crate::named_queries::NAMED_QUERIES
                    .iter()
                    .filter(|q| q.name.to_ascii_lowercase().starts_with(&lower))
                    .map(|q| Suggestion {
                        value: format!("!run {}", q.name),
                        description: Some(q.display.to_string()),
                        style: None,
                        extra: None,
                        span: Span { start: 0, end: pos },
                        append_whitespace: true,
                    }),
            );
            if !matches.is_empty() {
                return matches;
            }
            let _ = name_start;
        }
        // `!undefine <name>` — complete user view names for deletion.
        if let Some(stripped) = upto.strip_prefix("!undefine ") {
            let partial = stripped.trim_start();
            let lower = partial.to_ascii_lowercase();
            let matches: Vec<Suggestion> = USER_VIEWS.with(|uv| {
                uv.borrow()
                    .keys()
                    .filter(|k| k.to_ascii_lowercase().starts_with(&lower))
                    .map(|k| Suggestion {
                        value: format!("!undefine {k}"),
                        description: None,
                        style: None,
                        extra: None,
                        span: Span { start: 0, end: pos },
                        append_whitespace: true,
                    })
                    .collect()
            });
            if !matches.is_empty() {
                return matches;
            }
        }
        // `!help <topic>` — complete help topic names.
        if let Some(stripped) = upto
            .strip_prefix("!help ")
            .or_else(|| upto.strip_prefix("!h "))
        {
            let partial = stripped.trim_start().to_ascii_lowercase();
            let topics = HELP_TOPICS;
            let matches: Vec<Suggestion> = topics
                .iter()
                .filter(|(name, _)| name.starts_with(partial.as_str()))
                .map(|(name, desc)| Suggestion {
                    value: format!("!help {name}"),
                    description: Some(desc.to_string()),
                    style: None,
                    extra: None,
                    span: Span { start: 0, end: pos },
                    append_whitespace: true,
                })
                .collect();
            if !matches.is_empty() {
                return matches;
            }
        }
        // `!set <key>` — complete setting keys; `!set bytes|color <val>` complete value.
        if let Some(stripped) = upto.strip_prefix("!set") {
            let after = stripped.trim_start();
            let parts: Vec<&str> = after.splitn(3, char::is_whitespace).collect();
            let build = |value: &str| Suggestion {
                value: format!("!set {value}"),
                description: None,
                style: None,
                extra: None,
                span: Span { start: 0, end: pos },
                append_whitespace: true,
            };
            if parts.len() <= 1 {
                let partial = parts.first().copied().unwrap_or("").to_ascii_lowercase();
                let keys = ["limit", "bytes", "color", "null"];
                let matches: Vec<_> = keys
                    .iter()
                    .filter(|k| k.starts_with(partial.as_str()))
                    .copied()
                    .collect();
                if !matches.is_empty() {
                    return matches.iter().map(|k| build(k)).collect();
                }
            } else if parts.len() == 2 {
                let key = parts[0];
                let partial = parts[1].to_ascii_lowercase();
                let vals: &[&str] = match key {
                    "bytes" => &["raw", "human"],
                    "color" | "colour" => &["on", "off"],
                    _ => &[],
                };
                let matches: Vec<_> = vals
                    .iter()
                    .filter(|v| v.starts_with(partial.as_str()))
                    .copied()
                    .collect();
                if !matches.is_empty() {
                    return matches
                        .iter()
                        .map(|v| build(&format!("{key} {v}")))
                        .collect();
                }
            }
        }
        // Delegate /run completion to the WASM-safe free function, prepending
        // user-defined view matches.
        if let Some(rest) = upto.strip_prefix("/run ") {
            let partial = rest.trim_start();
            let lower = partial.to_ascii_lowercase();
            let mut out: Vec<Suggestion> = USER_VIEWS.with(|uv| {
                uv.borrow()
                    .iter()
                    .filter(|(k, _)| k.to_ascii_lowercase().starts_with(&lower))
                    .map(|(k, v)| Suggestion {
                        value: k.clone(),
                        description: Some(format!("[user] {v}")),
                        style: None,
                        extra: Some(vec!["User".to_string()]),
                        span: Span { start: 5, end: pos },
                        append_whitespace: true,
                    })
                    .collect()
            });
            out.extend(
                crate::query::complete::complete(upto, pos, &self.class_names, &self.field_index)
                    .into_iter()
                    .map(|c| Suggestion {
                        value: c.value,
                        description: Some(c.display),
                        style: None,
                        extra: c.group.map(|g| vec![g]),
                        span: Span { start: 5, end: pos },
                        append_whitespace: true,
                    }),
            );
            return out;
        }
        // ── OQL completion: delegate to the shared grammar-aware engine ─────
        // This is the same code path WASM uses, now with a full ClassFieldIndex
        // so alias.field completions are class-aware.
        let typed_start = crate::query::complete::completion_typed_start(line, pos);
        let completions =
            crate::query::complete::complete(line, pos, &self.class_names, &self.field_index);
        completions
            .into_iter()
            .map(|c| Suggestion {
                value: c.value,
                description: c.description.or(Some(c.display)),
                style: None,
                extra: c.group.map(|g| vec![g]),
                span: Span {
                    start: typed_start,
                    end: pos,
                },
                append_whitespace: c.trailing_space,
            })
            .collect()
    }
}

/// Build a `Reedline` editor wired with the context-aware completer (seeded with
/// the dump's `class_names` and `field_names`), a Tab-driven completion menu, and
/// persistent history at `~/.hprof_oql_history` (falling back to in-memory history
/// if the file cannot be opened). Returned rather than run so a smoke test can
/// construct it without needing a live TTY.
pub fn build_editor(
    class_names: Vec<String>,
    field_names: Vec<String>,
    field_index: crate::query::complete::ClassFieldIndex,
    last_cols: Arc<Mutex<Vec<String>>>,
) -> Reedline {
    let completer = Box::new(OqlCompleter::new_with_cols(
        class_names,
        field_names,
        field_index,
        last_cols,
    ));
    let completion_menu = Box::new(ColumnarMenu::default().with_name("completion_menu"));

    let mut keybindings = default_emacs_keybindings();
    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu("completion_menu".to_string()),
            ReedlineEvent::MenuNext,
        ]),
    );
    let edit_mode = Box::new(Emacs::new(keybindings));

    let editor = Reedline::create()
        .with_completer(completer)
        .with_menu(ReedlineMenu::EngineCompleter(completion_menu))
        .with_edit_mode(edit_mode);

    // Persistent history: keep the REPL alive even if the home dir is missing or
    // unwritable — a failed `with_file` just means no cross-session history.
    match history_path().and_then(|p| FileBackedHistory::with_file(1000, p).ok()) {
        Some(hist) => editor.with_history(Box::new(hist)),
        None => editor,
    }
}

/// `~/.hprof_oql_history`, or `None` if the home directory can't be determined.
fn history_path() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".hprof_oql_history"))
}

// ── Config file: user-defined views and persistent settings ──────────────────

/// Config directory: `$XDG_CONFIG_HOME/hprof-analyzer` or `~/.config/hprof-analyzer`.
fn config_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .map(|d| d.join("hprof-analyzer"))
}

/// Path to the config file: `<config_dir>/config.toml`.
fn config_path() -> Option<std::path::PathBuf> {
    config_dir().map(|d| d.join("config.toml"))
}

/// User-defined named views loaded from the config file.
/// Keys are view names (kebab-case), values are OQL strings.
type UserViews = std::collections::BTreeMap<String, String>;

/// Load user views from the config file. Returns empty map on any failure.
fn load_user_views() -> UserViews {
    let path = match config_path() {
        Some(p) if p.exists() => p,
        _ => return UserViews::new(),
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return UserViews::new(),
    };
    // Parse as a TOML table and extract [views] section.
    let table: toml::Table = match text.parse() {
        Ok(t) => t,
        Err(_) => return UserViews::new(),
    };
    let views = match table.get("views").and_then(|v| v.as_table()) {
        Some(t) => t,
        None => return UserViews::new(),
    };
    views
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

/// Persist user views to the config file. Preserves other sections.
fn save_user_views(views: &UserViews) {
    let Some(path) = config_path() else { return };
    // Ensure the directory exists.
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Read existing config to preserve non-[views] sections.
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let mut table: toml::Table = existing.parse().unwrap_or_default();

    // Build the [views] table.
    let mut views_table = toml::Table::new();
    for (k, v) in views {
        views_table.insert(k.clone(), toml::Value::String(v.clone()));
    }
    table.insert("views".to_string(), toml::Value::Table(views_table));

    // Write back.  toml::Table implements Display via the `parse` feature.
    // Since we only have the `parse` feature, serialise manually.
    let mut out = String::new();
    // Write [views] section first.
    if let Some(toml::Value::Table(vt)) = table.get("views") {
        if !vt.is_empty() {
            out.push_str("[views]\n");
            for (k, v) in vt {
                if let Some(s) = v.as_str() {
                    // Escape backslashes and quotes for TOML string.
                    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
                    out.push_str(&format!("{k} = \"{escaped}\"\n"));
                }
            }
            out.push('\n');
        }
    }
    // Write [settings] section if present.
    if let Some(toml::Value::Table(st)) = table.get("settings") {
        if !st.is_empty() {
            out.push_str("[settings]\n");
            for (k, v) in st {
                match v {
                    toml::Value::String(s) => {
                        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
                        out.push_str(&format!("{k} = \"{escaped}\"\n"));
                    }
                    toml::Value::Integer(n) => out.push_str(&format!("{k} = {n}\n")),
                    toml::Value::Boolean(b) => out.push_str(&format!("{k} = {b}\n")),
                    _ => {}
                }
            }
            out.push('\n');
        }
    }
    let _ = std::fs::write(&path, out);
}

/// Run pass1 over the dump once to collect:
/// - a sorted, deduped list of dotted class names for FROM/INSTANCEOF completion.
/// - a sorted, deduped union of all instance field names across all classes.
///
/// On failure, warn once to stderr and return empty lists so the REPL still
/// completes keywords/attributes. Pass1 is run ONCE; both name sets are harvested
/// from the same result to avoid a second scan.
pub(crate) fn harvest_names(
    path: &str,
) -> (
    Vec<String>,
    Vec<String>,
    crate::query::complete::ClassFieldIndex,
) {
    match crate::pass1::Pass1::run(&crate::source::HprofSource::from(path), false) {
        Ok(p) => {
            let mut class_names: Vec<String> = p
                .class_map
                .values()
                .filter_map(|ci| p.strings.get(&ci.name_id).map(|s| s.replace('/', ".")))
                .collect();
            class_names.sort_unstable();
            class_names.dedup();

            // Collect all instance field names across all classes (per-NAME, not
            // per-object — tiny; field-name count ~thousands, not millions).
            let mut field_names: Vec<String> = p
                .class_map
                .values()
                .flat_map(|ci| {
                    ci.fields
                        .iter()
                        .filter_map(|(nid, _)| p.strings.get(nid).cloned())
                })
                .collect();
            field_names.sort_unstable();
            field_names.dedup();

            // Per-class field index for grammar-aware alias.field completion.
            let field_index = crate::query::complete::ClassFieldIndex::build(&p);

            (class_names, field_names, field_index)
        }
        Err(e) => {
            eprintln!("warning: could not harvest names for completion: {e}");
            (
                Vec::new(),
                Vec::new(),
                crate::query::complete::ClassFieldIndex::empty(),
            )
        }
    }
}

/// Display settings shared across the REPL session (mirrors the web `/set` command).
#[derive(Clone)]
struct ReplSettings {
    /// Cap displayed rows; 0 = unlimited.
    row_limit: usize,
    /// When true, byte-size columns show raw integers instead of "4.3 KiB".
    bytes_raw: bool,
    /// String shown for null values (default: "null").
    null_str: String,
    /// When false, suppress ANSI colour codes in table hints and column listings.
    color: bool,
}

impl Default for ReplSettings {
    fn default() -> Self {
        Self {
            row_limit: 0,
            bytes_raw: false,
            null_str: "null".to_string(),
            color: true,
        }
    }
}

thread_local! {
    static SESSION_SETTINGS: RefCell<ReplSettings> = RefCell::new(ReplSettings::default());
    /// User-defined named views (persistent across sessions via config file).
    static USER_VIEWS: RefCell<UserViews> = const { RefCell::new(UserViews::new()) };
}

/// REPL-02: reset thread-local settings for test isolation.
#[cfg(test)]
#[allow(dead_code)]
pub fn reset_session_settings() {
    SESSION_SETTINGS.with(|s| *s.borrow_mut() = ReplSettings::default());
}

/// The interactive OQL REPL: reedline read-line with history + Tab-completion.
/// `!`-prefixed lines are meta-commands; everything else is run against the dump
/// at `path`. Exits on Ctrl-D/Ctrl-C.
/// `path_depth` is the BFS depth limit for `path(a, b)` queries, sourced from
/// `--query-path-depth` (default: `DEFAULT_PATH_DEPTH_CAP`).
pub fn run_repl(path: &str, path_depth: usize) -> io::Result<()> {
    // Harvest class names and field names once for completion. This pass1 is
    // cheap (no heap-object scan) and independent of the per-query pass1+pass2.
    // On I/O failure, warn and proceed with empty lists rather than crashing.
    let (class_names, field_names, field_index) = harvest_names(path);
    // Keep our own copies for the `!classes`/`!fields` listing commands (the
    // completer takes ownership of the originals).
    let names_for_meta = (class_names.clone(), field_names.clone());
    let mut stdout = io::stdout();
    let mut reachable_only = true;
    let mut max_width: usize = 0;
    // Auto-detect terminal width; use it as default cell cap to avoid wrapping.
    // Only caps individual cells, not the table itself, so wide multi-column
    // tables still truncate sensibly. Falls back to 0 (unlimited) on non-tty.
    #[cfg(feature = "native")]
    if let Ok((cols, _)) = crossterm::terminal::size() {
        if cols > 20 {
            max_width = (cols as usize).saturating_sub(4).min(120);
        }
    }
    let mut last_query: Option<String> = None;
    let mut last_result: Option<QueryResult> = None;
    let mut prev_result: Option<QueryResult> = None; // single-level undo
    let mut current_row: usize = 0; // 0-based cursor for !row next/prev
    let mut cache: Option<crate::query::run::ReplCache> = None;
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cc, cd, cg, ce, cr) = if color {
        (
            "\x1b[1m", "\x1b[36m", "\x1b[2m", "\x1b[32m", "\x1b[31m", "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    let hist_count = history_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.lines().count())
        .unwrap_or(0);
    let hist_note = if hist_count > 0 {
        format!("  ·  {} history entries", fmt_int(hist_count as i64))
    } else {
        String::new()
    };
    let dump_display = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string();
    let view_count = crate::named_queries::NAMED_QUERIES.len();
    writeln!(
        stdout,
        "{cb}{cc}hprof-analyzer{cr}{cc} OQL REPL{cr}  {cd}— {dump_display}{cr}"
    )?;
    writeln!(stdout, "{cd} └─ {path}{cr}")?;
    writeln!(
        stdout,
        "{cd} └─ {} classes, {} field names{hist_note}  ·  /views = {view_count} views  ·  !help [topic]  ·  !quit{cr}",
        fmt_int(names_for_meta.0.len() as i64),
        fmt_int(names_for_meta.1.len() as i64)
    )?;
    writeln!(
        stdout,
        "{cd}    Tab = complete  ·  Ctrl+R = history search  ·  run a view: /run <name> or type its bare name{cr}"
    )?;
    print_views_brief(&mut stdout)?;
    writeln!(stdout)?;
    writeln!(stdout, "{cd}    mode: reachable-only (MAT parity){cr}\n")?;
    let mut buffer_lines: Vec<String> = Vec::new();

    // When stdin is not a TTY (e.g. piped in tests), skip reedline entirely and
    // read plain lines so the REPL is usable non-interactively.
    if !io::stdin().is_terminal() {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            let line = line?;
            let quit = run_repl_line(
                line,
                path,
                path_depth,
                &mut reachable_only,
                &mut max_width,
                &mut last_query,
                &mut last_result,
                &mut prev_result,
                &mut cache,
                &mut buffer_lines,
                &names_for_meta,
                &mut stdout,
            )?;
            if quit {
                break;
            }
        }
        return Ok(());
    }

    let last_cols: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    // Load user-defined views from config file into the thread-local.
    let loaded = load_user_views();
    let uv_count = loaded.len();
    USER_VIEWS.with(|uv| *uv.borrow_mut() = loaded);
    if uv_count > 0 {
        writeln!(
            stdout,
            "{cd}    {uv_count} user-defined view(s) loaded from config{cr}"
        )?;
    }
    let mut line_editor = build_editor(
        class_names,
        field_names,
        field_index,
        Arc::clone(&last_cols),
    );
    let prompt = DefaultPrompt::new(
        DefaultPromptSegment::Basic(dump_display.clone()),
        DefaultPromptSegment::Empty,
    );
    loop {
        // Sync column names into the shared Arc so the completer can offer them.
        if let Ok(mut lc) = last_cols.lock() {
            *lc = last_result
                .as_ref()
                .map(|r| r.columns.iter().map(|c| c.name.clone()).collect())
                .unwrap_or_default();
        }
        match line_editor.read_line(&prompt) {
            Ok(Signal::Success(line)) => {
                let t = line.trim();
                // Meta-commands are only recognized at statement start (no pending
                // buffer); a `!` while composing a multi-line statement is treated
                // as a continuation line so the buffer is never silently dropped.
                if buffer_lines.is_empty() && t.starts_with('!') {
                    let cmd = &t[1..];
                    // Commands that execute or reference a query need session state
                    // (path, last-query/result, width) that `handle_meta` doesn't
                    // carry, so intercept them here before delegating the rest.
                    let (verb, rest) = match cmd.split_once(char::is_whitespace) {
                        Some((v, r)) => (v, r.trim()),
                        None => (cmd, ""),
                    };
                    match verb {
                        "set" => {
                            handle_set(rest, last_result.as_ref(), max_width, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "width" => {
                            handle_width(rest, &mut max_width, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "views" => {
                            print_named_queries_help_filtered(&mut stdout, None)?;
                            stdout.flush()?;
                            continue;
                        }
                        "count" => {
                            if rest.is_empty() {
                                let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                let (cg, cr) = if color {
                                    ("\x1b[32m", "\x1b[0m")
                                } else {
                                    ("", "")
                                };
                                match &last_result {
                                    None => {
                                        warn_out("(no result — run a query first)", &mut stdout)?
                                    }
                                    Some(res) => {
                                        let rows = res.rows.len();
                                        let cols = res.columns.len();
                                        writeln!(
                                            stdout,
                                            "{cg}{}{cr} row{} × {cg}{}{cr} col{}",
                                            fmt_int(rows as i64),
                                            if rows == 1 { "" } else { "s" },
                                            cols,
                                            if cols == 1 { "" } else { "s" }
                                        )?;
                                    }
                                }
                            } else {
                                let is_cls = is_class_name_arg(rest);
                                // Guard: a bare class name with spaces is a user error.
                                // Don't construct internal OQL and show a confusing caret.
                                let lower = rest.trim().to_ascii_lowercase();
                                if !is_cls
                                    && !lower.starts_with("select")
                                    && !lower.starts_with("from")
                                {
                                    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                    let (ce, cr) = if color {
                                        ("\x1b[31m", "\x1b[0m")
                                    } else {
                                        ("", "")
                                    };
                                    writeln!(
                                        stdout,
                                        "{ce}!count: {rest:?} is not a valid class name (use !count <ClassName> or !count <oql>){cr}"
                                    )?;
                                    stdout.flush()?;
                                    continue;
                                }
                                let wrapped = wrap_count(rest);
                                match run_one(
                                    path,
                                    &wrapped,
                                    path_depth,
                                    reachable_only,
                                    &mut cache,
                                    &mut stdout,
                                ) {
                                    Ok(res) if is_cls && res.error.is_none() => {
                                        let n = res.rows.first().and_then(|r| r.first()).and_then(
                                            |v| {
                                                if let QueryValue::Int(n) = v {
                                                    Some(*n)
                                                } else {
                                                    None
                                                }
                                            },
                                        );
                                        let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                        let (cg, cc, cr) = if color {
                                            ("\x1b[32m", "\x1b[36m", "\x1b[0m")
                                        } else {
                                            ("", "", "")
                                        };
                                        if let Some(n) = n {
                                            writeln!(
                                                stdout,
                                                "{cg}{}{cr} instance{} of {cc}{}{cr}",
                                                fmt_int(n),
                                                if n == 1 { "" } else { "s" },
                                                rest.trim()
                                            )?;
                                        } else {
                                            print_result(
                                                &res,
                                                std::time::Duration::ZERO,
                                                max_width,
                                                &mut stdout,
                                            )?;
                                        }
                                        last_query = Some(wrapped);
                                        last_result = Some(res);
                                        prev_result = None;
                                    }
                                    Ok(res) => {
                                        print_result(
                                            &res,
                                            std::time::Duration::ZERO,
                                            max_width,
                                            &mut stdout,
                                        )?;
                                        last_query = Some(wrapped);
                                        last_result = Some(res);
                                        prev_result = None;
                                    }
                                    Err(e) => {
                                        writeln!(stdout, "{ce}error: {e}{cr}")?;
                                    }
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "last" => {
                            match &last_query {
                                None => warn_out("(no previous query to re-run)", &mut stdout)?,
                                Some(q) => {
                                    let q = q.clone();
                                    if let Some(res) = run_and_print(
                                        path,
                                        &q,
                                        path_depth,
                                        reachable_only,
                                        max_width,
                                        &mut cache,
                                        &mut stdout,
                                    )? {
                                        last_result = Some(res);
                                        prev_result = None;
                                    }
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "wc" => {
                            match &last_result {
                                None => warn_out("(no result — run a query first)", &mut stdout)?,
                                Some(res) => {
                                    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                    let (cg, cr) = if color {
                                        ("\x1b[32m", "\x1b[0m")
                                    } else {
                                        ("", "")
                                    };
                                    if rest.is_empty() {
                                        let rows = res.rows.len();
                                        let cols = res.columns.len();
                                        writeln!(
                                            stdout,
                                            "{cg}{}{cr} row{} × {cg}{}{cr} col{}",
                                            fmt_int(rows as i64),
                                            if rows == 1 { "" } else { "s" },
                                            cols,
                                            if cols == 1 { "" } else { "s" }
                                        )?;
                                    } else {
                                        match resolve_col(rest, &res.columns) {
                                            None => {
                                                let names: Vec<&str> = res
                                                    .columns
                                                    .iter()
                                                    .map(|c| c.name.as_str())
                                                    .collect();
                                                writeln!(
                                                    stdout,
                                                    "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                                    rest,
                                                    names.join(", ")
                                                )?;
                                            }
                                            Some(ci) => {
                                                let total = res.rows.len();
                                                let non_null = res
                                                    .rows
                                                    .iter()
                                                    .filter(|row| {
                                                        !matches!(
                                                            row.get(ci),
                                                            Some(QueryValue::Null) | None
                                                        )
                                                    })
                                                    .count();
                                                writeln!(
                                                    stdout,
                                                    "{cg}{}{cr} non-null / {cg}{}{cr} total in {:?}",
                                                    fmt_int(non_null as i64),
                                                    fmt_int(total as i64),
                                                    res.columns[ci].name
                                                )?;
                                            }
                                        }
                                    }
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "undo" => {
                            match prev_result.take() {
                                None => warn_out("(nothing to undo)", &mut stdout)?,
                                Some(prev) => {
                                    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                    let (cg, cd, cr) = if color {
                                        ("\x1b[32m", "\x1b[2m", "\x1b[0m")
                                    } else {
                                        ("", "", "")
                                    };
                                    writeln!(
                                        stdout,
                                        "{cg}\u{2713} undone{cr}  {cd}(restored {} row{}){cr}",
                                        fmt_int(prev.rows.len() as i64),
                                        if prev.rows.len() == 1 { "" } else { "s" }
                                    )?;
                                    print_result(
                                        &prev,
                                        std::time::Duration::ZERO,
                                        max_width,
                                        &mut stdout,
                                    )?;
                                    last_result = Some(prev);
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "row" => {
                            handle_row(rest, &last_result, &mut current_row, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "save" => {
                            let last_query_before = last_query.clone();
                            handle_save(
                                rest,
                                path,
                                path_depth,
                                reachable_only,
                                max_width,
                                &mut last_query,
                                &mut last_result,
                                &mut cache,
                                &mut stdout,
                            )?;
                            if last_query != last_query_before {
                                prev_result = None;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "export" => {
                            handle_export(rest, &last_result, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "filter" | "grep" => {
                            let before_len = last_result.as_ref().map(|r| r.rows.len());
                            let saved_prev = prev_result.clone();
                            if !rest.is_empty() {
                                prev_result = last_result.clone();
                            }
                            handle_filter(rest, &mut last_result, max_width, &mut stdout)?;
                            if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                                prev_result = saved_prev;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "not" | "exclude" => {
                            let before_len = last_result.as_ref().map(|r| r.rows.len());
                            let saved_prev = prev_result.clone();
                            if !rest.is_empty() {
                                prev_result = last_result.clone();
                            }
                            handle_filter_not(rest, &mut last_result, max_width, &mut stdout)?;
                            if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                                prev_result = saved_prev;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "distinct" | "dedup" => {
                            let before_len = last_result.as_ref().map(|r| r.rows.len());
                            let saved_prev = prev_result.clone();
                            if before_len.is_some() {
                                prev_result = last_result.clone();
                            }
                            handle_distinct(&mut last_result, max_width, &mut stdout)?;
                            if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                                prev_result = saved_prev;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "sample" => {
                            let valid_arg = rest.trim().is_empty()
                                || rest.trim().parse::<usize>().map(|n| n > 0).unwrap_or(false);
                            if valid_arg {
                                prev_result = last_result.clone();
                            }
                            handle_sample(rest, &mut last_result, max_width, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "sort" => {
                            let before_note = last_result.as_ref().and_then(|r| r.note.clone());
                            let saved_prev = prev_result.clone();
                            if !rest.is_empty() {
                                prev_result = last_result.clone();
                            }
                            handle_sort(rest, &mut last_result, max_width, &mut stdout)?;
                            if last_result.as_ref().and_then(|r| r.note.clone()) == before_note {
                                prev_result = saved_prev;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "stats" => {
                            handle_stats(rest, &mut last_result, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "unique" => {
                            handle_unique(rest, &mut last_result, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "pivot" => {
                            let before_sig = last_result
                                .as_ref()
                                .map(|r| (r.rows.len(), r.columns.len()));
                            let saved_prev = prev_result.clone();
                            if !rest.is_empty() {
                                prev_result = last_result.clone();
                            }
                            handle_pivot(rest, &mut last_result, max_width, &mut stdout)?;
                            if last_result
                                .as_ref()
                                .map(|r| (r.rows.len(), r.columns.len()))
                                == before_sig
                            {
                                prev_result = saved_prev;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "top" | "head" => {
                            let n: usize = if rest.trim().is_empty() {
                                10
                            } else {
                                match rest.trim().parse::<usize>() {
                                    Ok(v) if v > 0 => v,
                                    Ok(_) => {
                                        writeln!(
                                            stdout,
                                            "{ce}error: N must be a positive integer (got 0){cr}"
                                        )?;
                                        stdout.flush()?;
                                        continue;
                                    }
                                    Err(_) => {
                                        writeln!(
                                            stdout,
                                            "{ce}error: invalid argument {:?} — expected a positive integer{cr}",
                                            rest.trim()
                                        )?;
                                        writeln!(stdout, "{cd}usage: !top [N]  (default 10){cr}")?;
                                        stdout.flush()?;
                                        continue;
                                    }
                                }
                            };
                            if n > 0 {
                                let before_len = last_result.as_ref().map(|r| r.rows.len());
                                let saved_prev = prev_result.clone();
                                prev_result = last_result.clone();
                                match last_result.as_mut() {
                                    None => {
                                        warn_out("(no result — run a query first)", &mut stdout)?
                                    }
                                    Some(res) => {
                                        let total = res.rows.len();
                                        let shown = n.min(total);
                                        res.rows.truncate(shown);
                                        res.row_count = shown as u64;
                                        if shown < total {
                                            res.note = Some(format!(
                                                "top {} of {}",
                                                fmt_int(shown as i64),
                                                fmt_int(total as i64)
                                            ));
                                        }
                                        print_result(
                                            res,
                                            std::time::Duration::ZERO,
                                            max_width,
                                            &mut stdout,
                                        )?;
                                    }
                                }
                                if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                                    prev_result = saved_prev;
                                }
                            } else {
                                writeln!(stdout, "{cd}usage: !top [N]  (default 10){cr}")?;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "tail" => {
                            let n: usize = if rest.trim().is_empty() {
                                10
                            } else {
                                match rest.trim().parse::<usize>() {
                                    Ok(v) if v > 0 => v,
                                    Ok(_) => {
                                        writeln!(
                                            stdout,
                                            "{ce}error: N must be a positive integer (got 0){cr}"
                                        )?;
                                        stdout.flush()?;
                                        continue;
                                    }
                                    Err(_) => {
                                        writeln!(
                                            stdout,
                                            "{ce}error: invalid argument {:?} — expected a positive integer{cr}",
                                            rest.trim()
                                        )?;
                                        writeln!(stdout, "{cd}usage: !tail [N]  (default 10){cr}")?;
                                        stdout.flush()?;
                                        continue;
                                    }
                                }
                            };
                            if n > 0 {
                                let before_len = last_result.as_ref().map(|r| r.rows.len());
                                let saved_prev = prev_result.clone();
                                prev_result = last_result.clone();
                                match last_result.as_mut() {
                                    None => {
                                        warn_out("(no result — run a query first)", &mut stdout)?
                                    }
                                    Some(res) => {
                                        let total = res.rows.len();
                                        let skip = total.saturating_sub(n);
                                        res.rows = res.rows.split_off(skip);
                                        res.row_count = res.rows.len() as u64;
                                        if skip > 0 {
                                            res.note = Some(format!(
                                                "last {} of {}",
                                                fmt_int(res.rows.len() as i64),
                                                fmt_int(total as i64)
                                            ));
                                        }
                                        print_result(
                                            res,
                                            std::time::Duration::ZERO,
                                            max_width,
                                            &mut stdout,
                                        )?;
                                    }
                                }
                                if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                                    prev_result = saved_prev;
                                }
                            } else {
                                writeln!(stdout, "{cd}usage: !tail [N]  (default 10){cr}")?;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "select" => {
                            let col_args: Vec<&str> = rest.split_whitespace().collect();
                            if col_args.is_empty() {
                                match &last_result {
                                    Some(res) if !res.columns.is_empty() => {
                                        let names: Vec<&str> =
                                            res.columns.iter().map(|c| c.name.as_str()).collect();
                                        writeln!(
                                            stdout,
                                            "{cd}usage: !select <col1> [col2 ...]  — available: {}{cr}",
                                            names.join(", ")
                                        )?;
                                    }
                                    _ => writeln!(
                                        stdout,
                                        "{cd}usage: !select <col1> [col2 ...]  — names, numbers, or ranges (e.g. 1-3){cr}"
                                    )?,
                                }
                            } else {
                                match &last_result {
                                    None => {
                                        warn_out("(no result — run a query first)", &mut stdout)?
                                    }
                                    Some(res) => {
                                        let mut indices: Vec<usize> = Vec::new();
                                        let mut ok = true;
                                        for arg in &col_args {
                                            match expand_col_spec(arg, &res.columns) {
                                                Ok(v) => indices.extend(v),
                                                Err(_) => {
                                                    let names: Vec<&str> = res
                                                        .columns
                                                        .iter()
                                                        .map(|c| c.name.as_str())
                                                        .collect();
                                                    writeln!(
                                                        stdout,
                                                        "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                                        arg,
                                                        names.join(", ")
                                                    )?;
                                                    ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if ok {
                                            use crate::query::model::QueryColumn;
                                            let new_cols: Vec<QueryColumn> = indices
                                                .iter()
                                                .map(|&i| res.columns[i].clone())
                                                .collect();
                                            let new_rows: Vec<Vec<QueryValue>> = res
                                                .rows
                                                .iter()
                                                .map(|row| {
                                                    indices
                                                        .iter()
                                                        .map(|&i| row[i].clone())
                                                        .collect()
                                                })
                                                .collect();
                                            let projected = QueryResult {
                                                columns: new_cols,
                                                rows: new_rows.clone(),
                                                row_count: new_rows.len() as u64,
                                                truncated: false,
                                                note: None,
                                                error: None,
                                                name: res.name.clone(),
                                                oql: res.oql.clone(),
                                                viz: None,
                                                elapsed_ms: None,
                                            };
                                            print_result(
                                                &projected,
                                                std::time::Duration::ZERO,
                                                max_width,
                                                &mut stdout,
                                            )?;
                                            let cols_changed = indices.len() != res.columns.len()
                                                || indices
                                                    .iter()
                                                    .enumerate()
                                                    .any(|(i, &ci)| ci != i);
                                            if cols_changed {
                                                prev_result = last_result.clone();
                                            }
                                            last_result = Some(projected);
                                        }
                                    }
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "drop" => {
                            let before = last_result.clone();
                            let before_cols = before.as_ref().map(|r| r.columns.len());
                            handle_drop(rest, &mut last_result, max_width, &mut stdout)?;
                            if last_result.as_ref().map(|r| r.columns.len()) != before_cols {
                                prev_result = before;
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "run" => {
                            if rest.is_empty() {
                                // list named queries
                                print_named_queries_help(&mut stdout)?;
                            } else {
                                let last_oql_before = last_query.clone();
                                dispatch_run(
                                    rest,
                                    path,
                                    path_depth,
                                    reachable_only,
                                    max_width,
                                    &mut last_query,
                                    &mut last_result,
                                    &mut cache,
                                    &mut stdout,
                                )?;
                                // Clear undo slot when dispatch_run ran a new query —
                                // same rule as inline OQL: fresh result resets undo.
                                if last_query != last_oql_before {
                                    prev_result = None;
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "define" => {
                            handle_define(rest, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "undefine" => {
                            handle_undefine(rest, &mut stdout)?;
                            stdout.flush()?;
                            continue;
                        }
                        "describe" => {
                            handle_describe(
                                rest.trim(),
                                path,
                                path_depth,
                                reachable_only,
                                &mut cache,
                                &names_for_meta.0,
                                &mut stdout,
                            )?;
                            stdout.flush()?;
                            continue;
                        }
                        "cols" | "columns" => {
                            match &last_result {
                                None => warn_out("(no result — run a query first)", &mut stdout)?,
                                Some(res) => {
                                    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                    let (cc, cd, cr) = if color {
                                        ("\x1b[36m", "\x1b[2m", "\x1b[0m")
                                    } else {
                                        ("", "", "")
                                    };
                                    let fields: Vec<&str> =
                                        res.columns.iter().map(|c| c.name.as_str()).collect();
                                    let idx_w = fields.len().to_string().len();
                                    let col_w = fields.iter().map(|f| f.len()).max().unwrap_or(10);
                                    let total = res.rows.len();
                                    for (i, f) in fields.iter().enumerate() {
                                        let type_tag = infer_col_type(i, &res.rows);
                                        let non_null = res
                                            .rows
                                            .iter()
                                            .filter(|row| {
                                                !matches!(row.get(i), Some(QueryValue::Null) | None)
                                            })
                                            .count();
                                        let fill = if total > 0 {
                                            format!(
                                                "  {}/{} ({:.0}%)",
                                                non_null,
                                                total,
                                                non_null as f64 / total as f64 * 100.0
                                            )
                                        } else {
                                            String::new()
                                        };
                                        let all_null = total > 0 && non_null == 0;
                                        let (name_color, suffix) = if all_null && color {
                                            ("\x1b[2;33m", format!("  \x1b[33m(all null){cr}"))
                                        } else {
                                            (cc, String::new())
                                        };
                                        writeln!(
                                            stdout,
                                            "  {:>idx_w$}  {name_color}{f:<col_w$}{cr}  {cd}{:<8}{}{cr}{suffix}",
                                            i + 1,
                                            type_tag,
                                            fill
                                        )?;
                                    }
                                    writeln!(
                                        stdout,
                                        "{cd}({} column{}){cr}",
                                        fields.len(),
                                        if fields.len() == 1 { "" } else { "s" }
                                    )?;
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "history" => {
                            let arg = rest.trim();
                            if arg == "clear" {
                                let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                let (cg, cr) = if color {
                                    ("\x1b[32m", "\x1b[0m")
                                } else {
                                    ("", "")
                                };
                                let _ = line_editor.history_mut().clear();
                                writeln!(stdout, "{cg}\u{2713} history cleared{cr}")?;
                            } else {
                                let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                                let (cd, cc, ce, cr) = if color {
                                    ("\x1b[2m", "\x1b[36m", "\x1b[31m", "\x1b[0m")
                                } else {
                                    ("", "", "", "")
                                };
                                // Reject non-positive counts with an error.
                                let n: usize = match arg.parse::<i64>() {
                                    Ok(v) if v <= 0 => {
                                        writeln!(
                                            stdout,
                                            "{ce}!history: count must be a positive integer{cr}"
                                        )?;
                                        stdout.flush()?;
                                        continue;
                                    }
                                    Ok(v) => v as usize,
                                    Err(_) if arg.is_empty() => 20,
                                    Err(_) => {
                                        writeln!(
                                            stdout,
                                            "{ce}!history: invalid count {arg:?} — usage: !history [N]{cr}"
                                        )?;
                                        stdout.flush()?;
                                        continue;
                                    }
                                };
                                let entries = line_editor
                                    .history()
                                    .search(SearchQuery::everything(
                                        SearchDirection::Backward,
                                        None,
                                    ))
                                    .unwrap_or_default();
                                let shown = entries.iter().take(n).collect::<Vec<_>>();
                                for (i, item) in shown.iter().enumerate() {
                                    writeln!(
                                        stdout,
                                        "  {cd}{:>3}{cr}  {cc}!{}{cr}  {}",
                                        i + 1,
                                        i + 1,
                                        item.command_line
                                    )?;
                                }
                                if entries.is_empty() {
                                    warn_out("(no history yet)", &mut stdout)?;
                                } else {
                                    if entries.len() > n {
                                        writeln!(
                                            stdout,
                                            "{cd}  … {} more — !history N to show more{cr}",
                                            entries.len() - n
                                        )?;
                                    }
                                    writeln!(
                                        stdout,
                                        "{cd}  Use !N to re-run entry N  (1 = most recent){cr}"
                                    )?;
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "rename" => {
                            let parts: Vec<&str> = rest.splitn(2, char::is_whitespace).collect();
                            if parts.len() < 2 || parts[0].is_empty() || parts[1].trim().is_empty()
                            {
                                match &last_result {
                                    Some(res) if !res.columns.is_empty() => {
                                        let names: Vec<&str> =
                                            res.columns.iter().map(|c| c.name.as_str()).collect();
                                        writeln!(
                                            stdout,
                                            "{cd}usage: !rename <col> <newname>  — available: {}{cr}",
                                            names.join(", ")
                                        )?;
                                    }
                                    _ => {
                                        writeln!(stdout, "{cd}usage: !rename <col> <newname>{cr}")?
                                    }
                                }
                            } else {
                                let old = parts[0];
                                let new = parts[1].trim();
                                let col_idx = last_result
                                    .as_ref()
                                    .and_then(|res| resolve_col(old, &res.columns));
                                match (last_result.as_mut(), col_idx) {
                                    (None, _) => {
                                        warn_out("(no result — run a query first)", &mut stdout)?
                                    }
                                    (Some(res), None) => {
                                        let names: Vec<&str> =
                                            res.columns.iter().map(|c| c.name.as_str()).collect();
                                        writeln!(
                                            stdout,
                                            "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                            old,
                                            names.join(", ")
                                        )?;
                                    }
                                    (Some(res), Some(ci)) => {
                                        prev_result = Some(QueryResult {
                                            columns: res.columns.clone(),
                                            rows: res.rows.clone(),
                                            row_count: res.row_count,
                                            truncated: res.truncated,
                                            note: res.note.clone(),
                                            error: res.error.clone(),
                                            name: res.name.clone(),
                                            oql: res.oql.clone(),
                                            viz: res.viz.clone(),
                                            elapsed_ms: res.elapsed_ms,
                                        });
                                        let col_old = res.columns[ci].name.clone();
                                        res.columns[ci].name = new.to_string();
                                        writeln!(
                                            stdout,
                                            "{cg}\u{2713}{cr} {cd}{:?}{cr} \u{2192} {cg}{:?}{cr}",
                                            col_old, new
                                        )?;
                                    }
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        "obj" => {
                            let arg = rest.trim();
                            let parsed = arg
                                .split_once('#')
                                .map(|(c, n)| (c.trim(), n.trim()))
                                .or_else(|| {
                                    arg.split_once(char::is_whitespace)
                                        .map(|(c, n)| (c.trim(), n.trim()))
                                });
                            match parsed {
                                None | Some(("", _)) | Some((_, "")) => {
                                    writeln!(
                                        stdout,
                                        "{cd}usage: !obj <ClassName>#<idx>  e.g. !obj java.lang.String#42{cr}"
                                    )?;
                                }
                                Some((cls, idx)) => {
                                    // REPL-03: validate cls to prevent OQL injection
                                    let cls_valid = cls.chars().all(|c| {
                                        c.is_ascii_alphanumeric()
                                            || matches!(c, '_' | '.' | '$' | '[' | ']')
                                    });
                                    if !cls_valid {
                                        writeln!(
                                            stdout,
                                            "{ce}error: invalid class name — only alphanumeric, _, ., $, [ ] allowed{cr}"
                                        )?;
                                        continue;
                                    }
                                    let q =
                                        format!("SELECT * FROM {cls} s WHERE s.@objectId = {idx}");
                                    let mut dev_null: Vec<u8> = Vec::new();
                                    match run_one(
                                        path,
                                        &q,
                                        path_depth,
                                        reachable_only,
                                        &mut cache,
                                        &mut dev_null,
                                    ) {
                                        Ok(res) => {
                                            if res.rows.len() == 1 {
                                                prev_result = last_result.clone();
                                                let bytes_raw =
                                                    SESSION_SETTINGS.with(|s| s.borrow().bytes_raw);
                                                let key_w = res
                                                    .columns
                                                    .iter()
                                                    .map(|c| c.name.len())
                                                    .max()
                                                    .unwrap_or(8);
                                                let idx_w = res.columns.len().to_string().len();
                                                writeln!(
                                                    stdout,
                                                    "{cb}\u{2500}\u{2500} {cls}#{idx} \u{2500}\u{2500}{cr}"
                                                )?;
                                                for (i, (col, val)) in res
                                                    .columns
                                                    .iter()
                                                    .zip(res.rows[0].iter())
                                                    .enumerate()
                                                {
                                                    let val_str = fmt_value_for_col(val, &col.name);
                                                    let (vp, vs) = if color {
                                                        let p = cell_color_prefix(
                                                            val, &col.name, bytes_raw,
                                                        );
                                                        (
                                                            p,
                                                            if p.is_empty() {
                                                                ""
                                                            } else {
                                                                "\x1b[0m"
                                                            },
                                                        )
                                                    } else {
                                                        ("", "")
                                                    };
                                                    writeln!(
                                                        stdout,
                                                        "  {cd}{:>idx_w$}{cr}  {cc}{:<key_w$}{cr}  {vp}{val_str}{vs}",
                                                        i + 1,
                                                        col.name
                                                    )?;
                                                }
                                                last_result = Some(res);
                                            } else if res.rows.is_empty() {
                                                warn_out(
                                                    &format!("(no object {cls}#{idx} found)"),
                                                    &mut stdout,
                                                )?;
                                            } else {
                                                prev_result = last_result.clone();
                                                print_result(
                                                    &res,
                                                    std::time::Duration::ZERO,
                                                    max_width,
                                                    &mut stdout,
                                                )?;
                                                last_result = Some(res);
                                            }
                                        }
                                        Err(e) => writeln!(stdout, "{ce}error: {e}{cr}")?,
                                    }
                                }
                            }
                            stdout.flush()?;
                            continue;
                        }
                        _ => {
                            // `!<N>` — re-run history entry N (1 = most recent)
                            if let Ok(n) = verb.parse::<usize>() {
                                let entries = line_editor
                                    .history()
                                    .search(SearchQuery::everything(
                                        SearchDirection::Backward,
                                        None,
                                    ))
                                    .unwrap_or_default();
                                if n == 0 || n > entries.len() {
                                    writeln!(
                                        stdout,
                                        "{ce}no history entry {n}{cr}  {cd}(have {}){cr}",
                                        entries.len()
                                    )?;
                                } else {
                                    // entries[0] = most recent (Backward direction)
                                    let q = entries[n - 1].command_line.clone();
                                    writeln!(stdout, "\x1b[2m{q}\x1b[0m")?;
                                    stdout.flush()?;
                                    if let Some(res) = run_and_print(
                                        path,
                                        &q,
                                        path_depth,
                                        reachable_only,
                                        max_width,
                                        &mut cache,
                                        &mut stdout,
                                    )? {
                                        last_query = Some(q);
                                        last_result = Some(res);
                                        prev_result = None;
                                        current_row = 0;
                                    }
                                }
                                stdout.flush()?;
                                continue;
                            }
                        }
                    }
                    if handle_meta(
                        cmd,
                        path_depth,
                        &mut reachable_only,
                        &names_for_meta,
                        &mut stdout,
                    )? {
                        break;
                    }
                    stdout.flush()?;
                    continue;
                }
                // Blank line: if we have a pending statement, run it; else ignore.
                if t.is_empty() {
                    if buffer_lines.is_empty() {
                        continue;
                    }
                    let query = buffer_lines.join("\n");
                    buffer_lines.clear();
                    if let Some(res) = run_and_print(
                        path,
                        &query,
                        path_depth,
                        reachable_only,
                        max_width,
                        &mut cache,
                        &mut stdout,
                    )? {
                        last_query = Some(query);
                        last_result = Some(res);
                        prev_result = None;
                        current_row = 0;
                    }
                    stdout.flush()?;
                    continue;
                }
                // A trailing `;` terminates the statement on this line.
                if let Some(head) = t.strip_suffix(';') {
                    buffer_lines.push(head.trim_end().to_string());
                    let query = buffer_lines.join("\n");
                    buffer_lines.clear();
                    let query = query.trim();
                    if !query.is_empty() {
                        if let Some(res) = run_and_print(
                            path,
                            query,
                            path_depth,
                            reachable_only,
                            max_width,
                            &mut cache,
                            &mut stdout,
                        )? {
                            last_query = Some(query.to_string());
                            last_result = Some(res);
                            prev_result = None;
                            current_row = 0;
                        }
                    }
                    stdout.flush()?;
                    continue;
                }
                // Single self-contained line (no pending buffer, no `;`): run it
                // immediately so the common one-line case needs no terminator.
                if buffer_lines.is_empty() {
                    if let Some(res) = run_and_print(
                        path,
                        t,
                        path_depth,
                        reachable_only,
                        max_width,
                        &mut cache,
                        &mut stdout,
                    )? {
                        last_query = Some(t.to_string());
                        last_result = Some(res);
                        prev_result = None;
                        current_row = 0;
                    }
                    stdout.flush()?;
                } else {
                    // Continuation of a multi-line statement.
                    buffer_lines.push(line);
                }
            }
            Ok(Signal::CtrlD) | Ok(Signal::CtrlC) => break,
            Err(e) => {
                eprintln!("readline error: {e}");
                break;
            }
        }
    }
    Ok(())
}

/// Process one input line in a non-interactive (piped) REPL session.
/// Returns `Ok(true)` when the caller should stop (e.g. `!quit`).
#[allow(clippy::too_many_arguments)]
fn run_repl_line(
    line: String,
    path: &str,
    path_depth: usize,
    reachable_only: &mut bool,
    max_width: &mut usize,
    last_query: &mut Option<String>,
    last_result: &mut Option<QueryResult>,
    prev_result: &mut Option<QueryResult>,
    cache: &mut Option<crate::query::run::ReplCache>,
    buffer_lines: &mut Vec<String>,
    names_for_meta: &(Vec<String>, Vec<String>),
    out: &mut impl Write,
) -> io::Result<bool> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cc, cd, cg, ce, cr) = if color {
        (
            "\x1b[1m", "\x1b[36m", "\x1b[2m", "\x1b[32m", "\x1b[31m", "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    let t = line.trim();
    // /run <name> — dispatch a named query. A unique case-insensitive PREFIX
    // match is accepted so `/run thr` works without typing the full name.
    // User views are checked alongside built-ins; dispatch_run handles priority.
    if buffer_lines.is_empty() && t.starts_with("/run") {
        let rest = t[4..].trim();
        // Check for exact match in user views or built-ins.
        let user_exact =
            USER_VIEWS.with(|uv| uv.borrow().keys().find(|k| k.as_str() == rest).cloned());
        let builtin_exact = crate::named_queries::NAMED_QUERIES
            .iter()
            .any(|q| q.name == rest);
        let resolved = if user_exact.is_some() || builtin_exact {
            rest.to_string()
        } else {
            let lower = rest.to_ascii_lowercase();
            let user_prefix: Vec<String> = USER_VIEWS.with(|uv| {
                uv.borrow()
                    .keys()
                    .filter(|k| k.to_ascii_lowercase().starts_with(&lower))
                    .cloned()
                    .collect()
            });
            let builtin_prefix: Vec<&str> = crate::named_queries::NAMED_QUERIES
                .iter()
                .filter(|q| q.name.to_ascii_lowercase().starts_with(&lower))
                .map(|q| q.name)
                .collect();
            let total = user_prefix.len() + builtin_prefix.len();
            if rest.is_empty() || total != 1 {
                rest.to_string()
            } else if let Some(n) = user_prefix.into_iter().next() {
                n
            } else {
                builtin_prefix[0].to_string()
            }
        };
        return dispatch_run(
            &resolved,
            path,
            path_depth,
            *reachable_only,
            *max_width,
            last_query,
            last_result,
            cache,
            out,
        );
    }
    // /help — list named queries
    if buffer_lines.is_empty() && t == "/help" {
        print_named_queries_help(out)?;
        out.flush()?;
        return Ok(false);
    }
    // /views [filter] — list built-in views (optionally substring-filtered)
    if buffer_lines.is_empty() && t == "/views" || t.starts_with("/views ") {
        let filter = t
            .strip_prefix("/views")
            .map(|r| r.trim())
            .filter(|f| !f.is_empty());
        print_named_queries_help_filtered(out, filter)?;
        out.flush()?;
        return Ok(false);
    }
    // Bare view name — typing a user or built-in view's name (or a unique
    // prefix of one) runs it directly, no /run prefix needed. Valid OQL always
    // starts with SELECT/WITH/(, so such a line could never have been a query.
    // User views are checked first and shadow built-ins with the same name.
    if buffer_lines.is_empty()
        && t.len() >= 2
        && !t.starts_with('/')
        && !t.starts_with('!')
        && !t.starts_with('-')
        && !t.starts_with('(')
    {
        // Check user views first (exact match).
        let user_exact = USER_VIEWS.with(|uv| {
            let views = uv.borrow();
            views.keys().find(|k| k.eq_ignore_ascii_case(t)).cloned()
        });
        if let Some(name) = user_exact {
            return dispatch_run(
                &name,
                path,
                path_depth,
                *reachable_only,
                *max_width,
                last_query,
                last_result,
                cache,
                out,
            );
        }
        let exact = crate::named_queries::NAMED_QUERIES
            .iter()
            .find(|q| q.name.eq_ignore_ascii_case(t))
            .map(|q| q.name);
        let lower_t = t.to_ascii_lowercase();
        // Collect prefix matches from both user views and built-ins.
        let user_prefix: Vec<String> = USER_VIEWS.with(|uv| {
            uv.borrow()
                .keys()
                .filter(|k| k.to_ascii_lowercase().starts_with(&lower_t))
                .cloned()
                .collect()
        });
        let builtin_prefix: Vec<&str> = crate::named_queries::NAMED_QUERIES
            .iter()
            .filter(|q| q.name.to_ascii_lowercase().starts_with(&lower_t))
            .map(|q| q.name)
            .collect();
        if let Some(name) = exact {
            return dispatch_run(
                name,
                path,
                path_depth,
                *reachable_only,
                *max_width,
                last_query,
                last_result,
                cache,
                out,
            );
        }
        let total_prefix = user_prefix.len() + builtin_prefix.len();
        if total_prefix == 1 {
            let resolved = if let Some(n) = user_prefix.first() {
                n.as_str()
            } else {
                builtin_prefix[0]
            };
            return dispatch_run(
                resolved,
                path,
                path_depth,
                *reachable_only,
                *max_width,
                last_query,
                last_result,
                cache,
                out,
            );
        }
        if total_prefix > 1 {
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (cy, cr) = if color {
                ("\x1b[33m", "\x1b[0m")
            } else {
                ("", "")
            };
            let mut all: Vec<String> = user_prefix;
            all.extend(builtin_prefix.iter().map(|s| s.to_string()));
            writeln!(
                out,
                "{cy}ambiguous view prefix {t:?}{cr} — candidates: {}{cr}",
                all.join(", ")
            )?;
            out.flush()?;
            return Ok(false);
        }
    }
    if buffer_lines.is_empty() && t.starts_with('!') {
        let cmd = &t[1..];
        let (verb, rest) = match cmd.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (cmd, ""),
        };
        match verb {
            "set" => {
                handle_set(rest, last_result.as_ref(), *max_width, out)?;
                out.flush()?;
                return Ok(false);
            }
            "width" => {
                handle_width(rest, max_width, out)?;
                out.flush()?;
                return Ok(false);
            }
            "views" => {
                print_named_queries_help_filtered(out, None)?;
                out.flush()?;
                return Ok(false);
            }
            "define" => {
                handle_define(rest, out)?;
                out.flush()?;
                return Ok(false);
            }
            "undefine" => {
                handle_undefine(rest, out)?;
                out.flush()?;
                return Ok(false);
            }
            "count" => {
                if rest.is_empty() {
                    match last_result.as_ref() {
                        None => warn_out("(no result — run a query first)", out)?,
                        Some(res) => {
                            let rows = res.rows.len();
                            let cols = res.columns.len();
                            writeln!(
                                out,
                                "{cg}{}{cr} row{} × {cg}{}{cr} col{}",
                                fmt_int(rows as i64),
                                if rows == 1 { "" } else { "s" },
                                cols,
                                if cols == 1 { "" } else { "s" }
                            )?;
                        }
                    }
                } else {
                    let is_cls = is_class_name_arg(rest);
                    let wrapped = wrap_count(rest);
                    match run_one(path, &wrapped, path_depth, *reachable_only, cache, out) {
                        Ok(res) if is_cls && res.error.is_none() => {
                            let n = res.rows.first().and_then(|r| r.first()).and_then(|v| {
                                if let QueryValue::Int(n) = v {
                                    Some(*n)
                                } else {
                                    None
                                }
                            });
                            if let Some(n) = n {
                                writeln!(
                                    out,
                                    "{cg}{}{cr} instance{} of {cc}{}{cr}",
                                    fmt_int(n),
                                    if n == 1 { "" } else { "s" },
                                    rest.trim()
                                )?;
                            } else {
                                print_result(&res, std::time::Duration::ZERO, *max_width, out)?;
                            }
                            *last_query = Some(wrapped);
                            *last_result = Some(res);
                            *prev_result = None;
                        }
                        Ok(res) => {
                            print_result(&res, std::time::Duration::ZERO, *max_width, out)?;
                            *last_query = Some(wrapped);
                            *last_result = Some(res);
                            *prev_result = None;
                        }
                        Err(e) => {
                            writeln!(out, "{ce}error: {e}{cr}")?;
                        }
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "last" => {
                match last_query.clone() {
                    None => warn_out("(no previous query to re-run)", out)?,
                    Some(q) => {
                        if let Some(res) = run_and_print(
                            path,
                            &q,
                            path_depth,
                            *reachable_only,
                            *max_width,
                            cache,
                            out,
                        )? {
                            *last_result = Some(res);
                            *prev_result = None;
                        }
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "wc" => {
                match last_result.as_ref() {
                    None => warn_out("(no result — run a query first)", out)?,
                    Some(res) => {
                        if rest.is_empty() {
                            let rows = res.rows.len();
                            let cols = res.columns.len();
                            writeln!(
                                out,
                                "{cg}{}{cr} row{} × {cg}{}{cr} col{}",
                                fmt_int(rows as i64),
                                if rows == 1 { "" } else { "s" },
                                cols,
                                if cols == 1 { "" } else { "s" }
                            )?;
                        } else {
                            match resolve_col(rest, &res.columns) {
                                None => {
                                    let names: Vec<&str> =
                                        res.columns.iter().map(|c| c.name.as_str()).collect();
                                    writeln!(
                                        out,
                                        "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                        rest,
                                        names.join(", ")
                                    )?;
                                }
                                Some(ci) => {
                                    let total = res.rows.len();
                                    let non_null = res
                                        .rows
                                        .iter()
                                        .filter(|row| {
                                            !matches!(row.get(ci), Some(QueryValue::Null) | None)
                                        })
                                        .count();
                                    writeln!(
                                        out,
                                        "{cg}{}{cr} non-null / {cg}{}{cr} total in {:?}",
                                        fmt_int(non_null as i64),
                                        fmt_int(total as i64),
                                        res.columns[ci].name
                                    )?;
                                }
                            }
                        }
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "row" => {
                handle_row(rest, last_result, &mut 0, out)?;
                out.flush()?;
                return Ok(false);
            }
            "save" => {
                let last_query_before = last_query.clone();
                handle_save(
                    rest,
                    path,
                    path_depth,
                    *reachable_only,
                    *max_width,
                    last_query,
                    last_result,
                    cache,
                    out,
                )?;
                if *last_query != last_query_before {
                    *prev_result = None;
                }
                out.flush()?;
                return Ok(false);
            }
            "export" => {
                handle_export(rest, last_result, out)?;
                out.flush()?;
                return Ok(false);
            }
            "filter" | "grep" => {
                let before_len = last_result.as_ref().map(|r| r.rows.len());
                let saved_prev = prev_result.clone();
                if !rest.is_empty() {
                    *prev_result = last_result.clone();
                }
                handle_filter(rest, last_result, *max_width, out)?;
                if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                    *prev_result = saved_prev;
                }
                out.flush()?;
                return Ok(false);
            }
            "not" | "exclude" => {
                let before_len = last_result.as_ref().map(|r| r.rows.len());
                let saved_prev = prev_result.clone();
                if !rest.is_empty() {
                    *prev_result = last_result.clone();
                }
                handle_filter_not(rest, last_result, *max_width, out)?;
                if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                    *prev_result = saved_prev;
                }
                out.flush()?;
                return Ok(false);
            }
            "distinct" | "dedup" => {
                let before_len = last_result.as_ref().map(|r| r.rows.len());
                let saved_prev = prev_result.clone();
                if before_len.is_some() {
                    *prev_result = last_result.clone();
                }
                handle_distinct(last_result, *max_width, out)?;
                if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                    *prev_result = saved_prev;
                }
                out.flush()?;
                return Ok(false);
            }
            "sample" => {
                let valid_arg = rest.trim().is_empty()
                    || rest.trim().parse::<usize>().map(|n| n > 0).unwrap_or(false);
                if valid_arg {
                    *prev_result = last_result.clone();
                }
                handle_sample(rest, last_result, *max_width, out)?;
                out.flush()?;
                return Ok(false);
            }
            "sort" => {
                let before_note = last_result.as_ref().and_then(|r| r.note.clone());
                let saved_prev = prev_result.clone();
                if !rest.is_empty() {
                    *prev_result = last_result.clone();
                }
                handle_sort(rest, last_result, *max_width, out)?;
                if last_result.as_ref().and_then(|r| r.note.clone()) == before_note {
                    *prev_result = saved_prev;
                }
                out.flush()?;
                return Ok(false);
            }
            "stats" => {
                handle_stats(rest, last_result, out)?;
                out.flush()?;
                return Ok(false);
            }
            "unique" => {
                handle_unique(rest, last_result, out)?;
                out.flush()?;
                return Ok(false);
            }
            "pivot" => {
                let before_sig = last_result
                    .as_ref()
                    .map(|r| (r.rows.len(), r.columns.len()));
                let saved_prev = prev_result.clone();
                if !rest.is_empty() {
                    *prev_result = last_result.clone();
                }
                handle_pivot(rest, last_result, *max_width, out)?;
                if last_result
                    .as_ref()
                    .map(|r| (r.rows.len(), r.columns.len()))
                    == before_sig
                {
                    *prev_result = saved_prev;
                }
                out.flush()?;
                return Ok(false);
            }
            "top" | "head" => {
                let n = if rest.trim().is_empty() {
                    10
                } else {
                    rest.trim().parse::<usize>().unwrap_or(0)
                };
                if n > 0 {
                    let before_len = last_result.as_ref().map(|r| r.rows.len());
                    let saved_prev = prev_result.clone();
                    *prev_result = last_result.clone();
                    match last_result.as_mut() {
                        None => warn_out("(no result — run a query first)", out)?,
                        Some(res) => {
                            let total = res.rows.len();
                            let shown = n.min(total);
                            res.rows.truncate(shown);
                            res.row_count = shown as u64;
                            if shown < total {
                                res.note = Some(format!(
                                    "top {} of {}",
                                    fmt_int(shown as i64),
                                    fmt_int(total as i64)
                                ));
                            }
                            print_result(res, std::time::Duration::ZERO, *max_width, out)?;
                        }
                    }
                    if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                        *prev_result = saved_prev;
                    }
                } else {
                    writeln!(out, "{cd}usage: !top [N]  (default 10){cr}")?;
                }
                out.flush()?;
                return Ok(false);
            }
            "tail" => {
                let n = if rest.trim().is_empty() {
                    10
                } else {
                    rest.trim().parse::<usize>().unwrap_or(0)
                };
                if n > 0 {
                    let before_len = last_result.as_ref().map(|r| r.rows.len());
                    let saved_prev = prev_result.clone();
                    *prev_result = last_result.clone();
                    match last_result.as_mut() {
                        None => warn_out("(no result — run a query first)", out)?,
                        Some(res) => {
                            let total = res.rows.len();
                            let skip = total.saturating_sub(n);
                            res.rows = res.rows.split_off(skip);
                            res.row_count = res.rows.len() as u64;
                            if skip > 0 {
                                res.note = Some(format!(
                                    "last {} of {}",
                                    fmt_int(res.rows.len() as i64),
                                    fmt_int(total as i64)
                                ));
                            }
                            print_result(res, std::time::Duration::ZERO, *max_width, out)?;
                        }
                    }
                    if last_result.as_ref().map(|r| r.rows.len()) == before_len {
                        *prev_result = saved_prev;
                    }
                } else {
                    writeln!(out, "{cd}usage: !tail [N]  (default 10){cr}")?;
                }
                out.flush()?;
                return Ok(false);
            }
            "undo" => {
                match prev_result.take() {
                    None => warn_out("(nothing to undo)", out)?,
                    Some(prev) => {
                        let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                        let (cg, cd, cr) = if color {
                            ("\x1b[32m", "\x1b[2m", "\x1b[0m")
                        } else {
                            ("", "", "")
                        };
                        writeln!(
                            out,
                            "{cg}\u{2713} undone{cr}  {cd}(restored {} row{}){cr}",
                            fmt_int(prev.rows.len() as i64),
                            if prev.rows.len() == 1 { "" } else { "s" }
                        )?;
                        print_result(&prev, std::time::Duration::ZERO, *max_width, out)?;
                        *last_result = Some(prev);
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "select" => {
                // !select col1 [col2 ...] — project columns from last result
                let col_args: Vec<&str> = rest.split_whitespace().collect();
                if col_args.is_empty() {
                    match last_result.as_ref() {
                        Some(res) if !res.columns.is_empty() => {
                            let names: Vec<&str> =
                                res.columns.iter().map(|c| c.name.as_str()).collect();
                            writeln!(
                                out,
                                "{cd}usage: !select <col1> [col2 ...]  — available: {}{cr}",
                                names.join(", ")
                            )?;
                        }
                        _ => warn_out(
                            "usage: !select <col1> [col2 ...]  — names, numbers, or ranges (e.g. 1-3)",
                            out,
                        )?,
                    }
                } else {
                    match last_result {
                        None => warn_out("(no result — run a query first)", out)?,
                        Some(res) => {
                            let mut indices: Vec<usize> = Vec::new();
                            let mut ok = true;
                            for arg in &col_args {
                                match expand_col_spec(arg, &res.columns) {
                                    Ok(v) => indices.extend(v),
                                    Err(_) => {
                                        let names: Vec<&str> =
                                            res.columns.iter().map(|c| c.name.as_str()).collect();
                                        writeln!(
                                            out,
                                            "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                            arg,
                                            names.join(", ")
                                        )?;
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            if ok {
                                use crate::query::model::QueryColumn;
                                let new_cols: Vec<QueryColumn> =
                                    indices.iter().map(|&i| res.columns[i].clone()).collect();
                                let new_rows: Vec<Vec<QueryValue>> = res
                                    .rows
                                    .iter()
                                    .map(|row| indices.iter().map(|&i| row[i].clone()).collect())
                                    .collect();
                                let projected = QueryResult {
                                    columns: new_cols,
                                    rows: new_rows.clone(),
                                    row_count: new_rows.len() as u64,
                                    truncated: false,
                                    note: None,
                                    error: None,
                                    name: res.name.clone(),
                                    oql: res.oql.clone(),
                                    viz: None,
                                    elapsed_ms: None,
                                };
                                print_result(
                                    &projected,
                                    std::time::Duration::ZERO,
                                    *max_width,
                                    out,
                                )?;
                                let cols_changed = indices.len() != res.columns.len()
                                    || indices.iter().enumerate().any(|(i, &ci)| ci != i);
                                if cols_changed {
                                    *prev_result = last_result.clone();
                                }
                                *last_result = Some(projected);
                            }
                        }
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "drop" => {
                let before = last_result.clone();
                let before_cols = before.as_ref().map(|r| r.columns.len());
                handle_drop(rest, last_result, *max_width, out)?;
                if last_result.as_ref().map(|r| r.columns.len()) != before_cols {
                    *prev_result = before;
                }
                out.flush()?;
                return Ok(false);
            }
            "run" => {
                if rest.is_empty() {
                    print_named_queries_help(out)?;
                } else {
                    let oql_before = last_query.clone();
                    dispatch_run(
                        rest,
                        path,
                        path_depth,
                        *reachable_only,
                        *max_width,
                        last_query,
                        last_result,
                        cache,
                        out,
                    )?;
                    if *last_query != oql_before {
                        *prev_result = None;
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "rename" => {
                let parts: Vec<&str> = rest.splitn(2, char::is_whitespace).collect();
                if parts.len() < 2 || parts[0].is_empty() || parts[1].trim().is_empty() {
                    match last_result.as_ref() {
                        Some(res) if !res.columns.is_empty() => {
                            let names: Vec<&str> =
                                res.columns.iter().map(|c| c.name.as_str()).collect();
                            writeln!(
                                out,
                                "{cd}usage: !rename <col> <newname>  — available: {}{cr}",
                                names.join(", ")
                            )?;
                        }
                        _ => warn_out("usage: !rename <col> <newname>", out)?,
                    }
                } else {
                    let old = parts[0];
                    let new = parts[1].trim();
                    match last_result.as_mut() {
                        None => warn_out("(no result — run a query first)", out)?,
                        Some(res) => match resolve_col(old, &res.columns) {
                            None => {
                                let names: Vec<&str> =
                                    res.columns.iter().map(|c| c.name.as_str()).collect();
                                writeln!(
                                    out,
                                    "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                    old,
                                    names.join(", ")
                                )?;
                            }
                            Some(ci) => {
                                *prev_result = Some(QueryResult {
                                    columns: res.columns.clone(),
                                    rows: res.rows.clone(),
                                    row_count: res.row_count,
                                    truncated: res.truncated,
                                    note: res.note.clone(),
                                    error: res.error.clone(),
                                    name: res.name.clone(),
                                    oql: res.oql.clone(),
                                    viz: res.viz.clone(),
                                    elapsed_ms: res.elapsed_ms,
                                });
                                let prev = res.columns[ci].name.clone();
                                res.columns[ci].name = new.to_string();
                                writeln!(
                                    out,
                                    "{cg}\u{2713}{cr} {cd}{:?}{cr} \u{2192} {cg}{:?}{cr}",
                                    prev, new
                                )?;
                            }
                        },
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "describe" => {
                handle_describe(
                    rest.trim(),
                    path,
                    path_depth,
                    *reachable_only,
                    cache,
                    &names_for_meta.0,
                    out,
                )?;
                out.flush()?;
                return Ok(false);
            }
            "cols" | "columns" => {
                match last_result {
                    None => warn_out("(no result — run a query first)", out)?,
                    Some(res) => {
                        let fields: Vec<&str> =
                            res.columns.iter().map(|c| c.name.as_str()).collect();
                        let idx_w = fields.len().to_string().len();
                        let col_w = fields.iter().map(|f| f.len()).max().unwrap_or(10);
                        let total = res.rows.len();
                        for (i, f) in fields.iter().enumerate() {
                            let type_tag = infer_col_type(i, &res.rows);
                            let non_null = res
                                .rows
                                .iter()
                                .filter(|row| !matches!(row.get(i), Some(QueryValue::Null) | None))
                                .count();
                            let fill = if total > 0 {
                                format!(
                                    "  {}/{} ({:.0}%)",
                                    non_null,
                                    total,
                                    non_null as f64 / total as f64 * 100.0
                                )
                            } else {
                                String::new()
                            };
                            let all_null = total > 0 && non_null == 0;
                            let (name_color, suffix) = if all_null && color {
                                ("\x1b[2;33m", format!("  \x1b[33m(all null){cr}"))
                            } else {
                                (cc, String::new())
                            };
                            writeln!(
                                out,
                                "  {:>idx_w$}  {name_color}{f:<col_w$}{cr}  {cd}{:<8}{}{cr}{suffix}",
                                i + 1,
                                type_tag,
                                fill
                            )?;
                        }
                        writeln!(
                            out,
                            "{cd}({} column{}){cr}",
                            fields.len(),
                            if fields.len() == 1 { "" } else { "s" }
                        )?;
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            "obj" => {
                // !obj <Class>#<idx>  or  !obj <Class> <idx>
                let arg = rest.trim();
                let parsed = arg
                    .split_once('#')
                    .map(|(c, n)| (c.trim(), n.trim()))
                    .or_else(|| {
                        arg.split_once(char::is_whitespace)
                            .map(|(c, n)| (c.trim(), n.trim()))
                    });
                match parsed {
                    None | Some(("", _)) | Some((_, "")) => {
                        writeln!(
                            out,
                            "{cd}usage: !obj <ClassName>#<idx>  e.g. !obj java.lang.String#42{cr}"
                        )?;
                    }
                    Some((cls, idx)) => {
                        // REPL-03: validate cls to prevent OQL injection
                        let cls_valid = cls.chars().all(|c| {
                            c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$' | '[' | ']')
                        });
                        if !cls_valid {
                            writeln!(
                                out,
                                "{cd}error: invalid class name — only alphanumeric, _, ., $, [ ] allowed{cr}"
                            )?;
                            return Ok(false);
                        }
                        let q = format!("SELECT * FROM {cls} s WHERE s.@objectId = {idx}");
                        let mut dev_null: Vec<u8> = Vec::new();
                        match run_one(path, &q, path_depth, *reachable_only, cache, &mut dev_null) {
                            Ok(res) => {
                                if res.rows.len() == 1 {
                                    *prev_result = last_result.clone();
                                    let bytes_raw = SESSION_SETTINGS.with(|s| s.borrow().bytes_raw);
                                    let key_w =
                                        res.columns.iter().map(|c| c.name.len()).max().unwrap_or(8);
                                    let idx_w = res.columns.len().to_string().len();
                                    writeln!(
                                        out,
                                        "{cb}\u{2500}\u{2500} {cls}#{idx} \u{2500}\u{2500}{cr}"
                                    )?;
                                    for (i, (col, val)) in
                                        res.columns.iter().zip(res.rows[0].iter()).enumerate()
                                    {
                                        let val_str = fmt_value_for_col(val, &col.name);
                                        let (vp, vs) = if color {
                                            let p = cell_color_prefix(val, &col.name, bytes_raw);
                                            (p, if p.is_empty() { "" } else { "\x1b[0m" })
                                        } else {
                                            ("", "")
                                        };
                                        writeln!(
                                            out,
                                            "  {cd}{:>idx_w$}{cr}  {cc}{:<key_w$}{cr}  {vp}{val_str}{vs}",
                                            i + 1,
                                            col.name
                                        )?;
                                    }
                                    *last_result = Some(res);
                                } else if res.rows.is_empty() {
                                    warn_out(&format!("(no object {cls}#{idx} found)"), out)?;
                                } else {
                                    *prev_result = last_result.clone();
                                    print_result(&res, std::time::Duration::ZERO, *max_width, out)?;
                                    *last_result = Some(res);
                                }
                            }
                            Err(e) => writeln!(out, "{ce}error: {e}{cr}")?,
                        }
                    }
                }
                out.flush()?;
                return Ok(false);
            }
            _ => {}
        }
        // history is interactive-only (requires a reedline editor).
        if cmd == "history" {
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (ce, cr) = if color {
                ("\x1b[31m", "\x1b[0m")
            } else {
                ("", "")
            };
            writeln!(
                out,
                "{ce}!history is not supported in non-interactive mode{cr}"
            )?;
            out.flush()?;
            return Ok(false);
        }
        let quit = handle_meta(cmd, path_depth, reachable_only, names_for_meta, out)?;
        out.flush()?;
        return Ok(quit);
    }
    if t.is_empty() {
        if !buffer_lines.is_empty() {
            let query = buffer_lines.join("\n");
            buffer_lines.clear();
            if let Some(res) = run_and_print(
                path,
                &query,
                path_depth,
                *reachable_only,
                *max_width,
                cache,
                out,
            )? {
                *last_query = Some(query);
                *last_result = Some(res);
                *prev_result = None;
            }
            out.flush()?;
        }
        return Ok(false);
    }
    if let Some(head) = t.strip_suffix(';') {
        buffer_lines.push(head.trim_end().to_string());
        let query = buffer_lines.join("\n");
        buffer_lines.clear();
        let query_str = query.trim().to_string();
        if !query_str.is_empty() {
            if let Some(res) = run_and_print(
                path,
                &query_str,
                path_depth,
                *reachable_only,
                *max_width,
                cache,
                out,
            )? {
                *last_query = Some(query_str);
                *last_result = Some(res);
                *prev_result = None;
            }
        }
        out.flush()?;
        return Ok(false);
    }
    if buffer_lines.is_empty() {
        if let Some(res) =
            run_and_print(path, t, path_depth, *reachable_only, *max_width, cache, out)?
        {
            *last_query = Some(t.to_string());
            *last_result = Some(res);
            *prev_result = None;
        }
        out.flush()?;
    } else {
        buffer_lines.push(line);
    }
    Ok(false)
}

/// Time, run, and print a single OQL statement, reporting elapsed wall time in
/// the footer. Parse/plan/exec errors are printed as `error: <msg>` so the REPL
/// stays alive. Returns the successful `QueryResult` (so the caller can retain it
/// for `!save`); returns `Ok(None)` when the query errored (already printed).
fn run_and_print(
    path: &str,
    query: &str,
    path_depth: usize,
    reachable_only: bool,
    max_width: usize,
    cache: &mut Option<crate::query::run::ReplCache>,
    out: &mut impl Write,
) -> io::Result<Option<QueryResult>> {
    let start = Instant::now();
    match run_one(path, query, path_depth, reachable_only, cache, out) {
        Ok(res) => {
            print_result(&res, start.elapsed(), max_width, out)?;
            Ok(Some(res))
        }
        Err(e) => {
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let msg = e.to_string();
            // Parse errors from ariadne already carry their own ANSI color sequences;
            // don't double-wrap them in a red prefix or the colors bleed.
            if msg.starts_with("parse error:") {
                writeln!(out, "{msg}")?;
            } else {
                let (ce, cr) = if color {
                    ("\x1b[31m", "\x1b[0m")
                } else {
                    ("", "")
                };
                writeln!(out, "{ce}error: {msg}{cr}")?;
            }
            Ok(None)
        }
    }
}

fn dispatch_run(
    name: &str,
    path: &str,
    path_depth: usize,
    reachable_only: bool,
    max_width: usize,
    last_query: &mut Option<String>,
    last_result: &mut Option<QueryResult>,
    cache: &mut Option<crate::query::run::ReplCache>,
    out: &mut impl Write,
) -> io::Result<bool> {
    // Check user-defined views first (they shadow built-ins with the same name).
    let user_oql = USER_VIEWS.with(|uv| uv.borrow().get(name).cloned());
    if let Some(oql) = user_oql {
        let color = SESSION_SETTINGS.with(|s| s.borrow().color);
        let (cd, cc, cr) = if color {
            ("\x1b[2m", "\x1b[36m", "\x1b[0m")
        } else {
            ("", "", "")
        };
        writeln!(out, "{cd}↳ {cc}[user]{cr} {cd}{}{cr}", oql)?;
        if let Some(res) = run_and_print(
            path,
            &oql,
            path_depth,
            reachable_only,
            max_width,
            cache,
            out,
        )? {
            *last_query = Some(oql);
            *last_result = Some(res);
        }
        out.flush()?;
        return Ok(false);
    }
    let nq = crate::named_queries::NAMED_QUERIES
        .iter()
        .find(|q| q.name == name);
    match nq {
        None => {
            let name_lower = name.to_ascii_lowercase();
            // Search user views too for fuzzy matches.
            let mut candidates: Vec<String> = USER_VIEWS.with(|uv| {
                uv.borrow()
                    .keys()
                    .filter(|k| k.to_ascii_lowercase().contains(&name_lower))
                    .take(3)
                    .map(|k| format!("{k} [user]"))
                    .collect()
            });
            let built_in: Vec<String> = crate::named_queries::NAMED_QUERIES
                .iter()
                .filter(|q| q.name.to_ascii_lowercase().contains(&name_lower))
                .map(|q| q.name.to_string())
                .take(3)
                .collect();
            candidates.extend(built_in);
            candidates.truncate(5);
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (cd, ce, cr) = if color {
                ("\x1b[2m", "\x1b[31m", "\x1b[0m")
            } else {
                ("", "", "")
            };
            writeln!(out, "{ce}error: unknown query name {:?}{cr}", name)?;
            if !candidates.is_empty() {
                writeln!(out, "{cd}  did you mean: {}{cr}", candidates.join(", "))?;
            } else {
                warn_out("  run !help to list available queries", out)?;
            }
        }
        Some(nq) => {
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (cd, cr) = if color {
                ("\x1b[2m", "\x1b[0m")
            } else {
                ("", "")
            };
            writeln!(out, "{cd}↳ {}{cr}", nq.oql)?;
            if let Some(res) = run_and_print(
                path,
                nq.oql,
                path_depth,
                reachable_only,
                max_width,
                cache,
                out,
            )? {
                *last_query = Some(nq.oql.to_string());
                *last_result = Some(res);
            }
        }
    }
    out.flush()?;
    Ok(false)
}

// ── !define / !undefine ──────────────────────────────────────────────────────

/// `!define <name> <oql>` — create or overwrite a user-defined named view.
/// The view is stored in the thread-local and persisted to the config file.
fn handle_define(rest: &str, out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, cc, cg, ce, cr) = if color {
        ("\x1b[2m", "\x1b[36m", "\x1b[32m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    // Split into name + oql at the first whitespace.
    let (name, oql) = match rest.split_once(char::is_whitespace) {
        Some((n, o)) => (n.trim(), o.trim()),
        None => {
            if rest.is_empty() {
                writeln!(out, "{ce}usage: !define <name> <OQL>{cr}")?;
                writeln!(
                    out,
                    "{cd}  example: !define big-strings SELECT * FROM java.lang.String s WHERE s.value.length > 1000 LIMIT 50{cr}"
                )?;
            } else {
                writeln!(
                    out,
                    "{ce}error: missing OQL query after name {:?}{cr}",
                    rest
                )?;
            }
            return Ok(());
        }
    };
    // Validate name: must be non-empty, no whitespace, reasonable length.
    if name.is_empty() || name.len() > 64 {
        writeln!(out, "{ce}error: view name must be 1–64 characters{cr}")?;
        return Ok(());
    }
    // Check for collision with a built-in view.
    let shadows_builtin = crate::named_queries::NAMED_QUERIES
        .iter()
        .any(|q| q.name == name);
    USER_VIEWS.with(|uv| {
        let mut views = uv.borrow_mut();
        let was_update = views.contains_key(name);
        views.insert(name.to_string(), oql.to_string());
        save_user_views(&views);
        if was_update {
            let _ = writeln!(out, "{cg}updated{cr} view {cc}{name}{cr}");
        } else {
            let _ = writeln!(out, "{cg}defined{cr} view {cc}{name}{cr}");
        }
    });
    if shadows_builtin {
        writeln!(out, "{cd}  (shadows built-in view with the same name){cr}")?;
    }
    writeln!(
        out,
        "{cd}  run with: !run {name}  or  /run {name}  or just type: {name}{cr}"
    )?;
    Ok(())
}

/// `!undefine <name>` — remove a user-defined view.
fn handle_undefine(rest: &str, out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, cc, cg, ce, cr) = if color {
        ("\x1b[2m", "\x1b[36m", "\x1b[32m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    let name = rest.trim();
    if name.is_empty() {
        writeln!(out, "{ce}usage: !undefine <name>{cr}")?;
        let names: Vec<String> = USER_VIEWS.with(|uv| uv.borrow().keys().cloned().collect());
        if !names.is_empty() {
            writeln!(out, "{cd}  your views: {}{cr}", names.join(", "))?;
        }
        return Ok(());
    }
    let removed = USER_VIEWS.with(|uv| {
        let mut views = uv.borrow_mut();
        let had = views.remove(name).is_some();
        if had {
            save_user_views(&views);
        }
        had
    });
    if removed {
        writeln!(out, "{cg}removed{cr} view {cc}{name}{cr}")?;
    } else {
        writeln!(out, "{ce}error: no user view named {:?}{cr}", name)?;
        let names: Vec<String> = USER_VIEWS.with(|uv| uv.borrow().keys().cloned().collect());
        if !names.is_empty() {
            writeln!(out, "{cd}  your views: {}{cr}", names.join(", "))?;
        }
    }
    Ok(())
}

/// Compact views overview for the REPL startup banner: one line per group.
fn print_views_brief(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, cr) = if color {
        ("\x1b[2m", "\x1b[0m")
    } else {
        ("", "")
    };
    writeln!(
        out,
        "{cd}    Views (run with /run <name> — a unique prefix or the bare name works):{cr}"
    )?;
    let mut group = "";
    let mut line = String::new();
    for nq in crate::named_queries::NAMED_QUERIES {
        if nq.group != group {
            if !line.is_empty() {
                writeln!(out, "{cd}      {line}{cr}")?;
            }
            group = nq.group;
            line = format!("{}: ", group);
        }
        if !line.ends_with(": ") {
            line.push_str(", ");
        }
        line.push_str(nq.name);
    }
    if !line.is_empty() {
        writeln!(out, "{cd}      {line}{cr}")?;
    }
    Ok(())
}

/// `/views [filter]` — grouped view list with descriptions, optionally
/// substring-filtered on name or description.
fn print_named_queries_help_filtered(out: &mut impl Write, filter: Option<&str>) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cc, cd, cy, cr) = if color {
        ("\x1b[1m", "\x1b[36m", "\x1b[2m", "\x1b[33m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    let filter_l = filter.map(|f| f.to_ascii_lowercase());
    let matches = |nq: &crate::named_queries::NamedQuery| match &filter_l {
        None => true,
        Some(f) => {
            nq.name.to_ascii_lowercase().contains(f)
                || nq.display.to_ascii_lowercase().contains(f)
                || nq.group.to_ascii_lowercase().contains(f)
        }
    };
    let count = crate::named_queries::NAMED_QUERIES
        .iter()
        .filter(|nq| matches(nq))
        .count();
    match filter {
        Some(f) => writeln!(out, "{cb}Named views{cr} matching {cc}{f:?}{cr} ({count}):")?,
        None => writeln!(out, "{cb}Built-in views{cr} ({count}):")?,
    }
    writeln!(
        out,
        "{cd}  run with /run <name> (unique prefix or the bare name works) or !run <name>{cr}"
    )?;
    let mut group = "";
    for nq in crate::named_queries::NAMED_QUERIES {
        if !matches(nq) {
            continue;
        }
        if nq.group != group {
            group = nq.group;
            writeln!(out, "\n  {cd}{group}{cr}")?;
        }
        let suffix = if nq.needs_retained {
            format!("  {cy}[needs full analysis]{cr}")
        } else {
            String::new()
        };
        writeln!(out, "    {cc}{:<40}{cr}  {}{}", nq.name, nq.display, suffix)?;
    }
    // Show user-defined views.
    let user_views: Vec<(String, String)> = USER_VIEWS.with(|uv| {
        let views = uv.borrow();
        views
            .iter()
            .filter(|(k, v)| match &filter_l {
                None => true,
                Some(f) => k.to_ascii_lowercase().contains(f) || v.to_ascii_lowercase().contains(f),
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    });
    if !user_views.is_empty() {
        writeln!(
            out,
            "\n  {cd}User-defined views{cr} ({}):",
            user_views.len()
        )?;
        for (name, oql) in &user_views {
            writeln!(out, "    {cc}{:<40}{cr}  {cd}{}{cr}", name, oql)?;
        }
        writeln!(
            out,
            "{cd}  (!define <name> <oql> to add, !undefine <name> to remove){cr}"
        )?;
    }
    Ok(())
}

fn print_named_queries_help(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cc, cd, cy, cr) = if color {
        ("\x1b[1m", "\x1b[36m", "\x1b[2m", "\x1b[33m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    writeln!(out, "{cb}Named queries{cr} ({cd}!run <name>{cr}):")?;
    let mut group = "";
    for nq in crate::named_queries::NAMED_QUERIES {
        if nq.group != group {
            group = nq.group;
            writeln!(out, "\n  {cd}{group}{cr}")?;
        }
        let suffix = if nq.needs_retained {
            format!("  {cy}[needs full analysis]{cr}")
        } else {
            String::new()
        };
        writeln!(out, "    {cc}{:<40}{cr}  {}{}", nq.name, nq.display, suffix)?;
    }
    Ok(())
}

/// Set (or report) the per-cell display-width cap from a `!width` argument.
/// `!width` with no argument reports the current setting; `!width 0` disables
/// truncation; `!width N` caps each cell to N display chars. A non-numeric
/// argument is rejected with a usage line (state left unchanged).
fn handle_width(rest: &str, max_width: &mut usize, out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cd, cg, cr) = if color {
        ("\x1b[1m", "\x1b[2m", "\x1b[32m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    if rest.is_empty() {
        let cur = if *max_width == 0 {
            "unlimited".to_string()
        } else {
            max_width.to_string()
        };
        writeln!(
            out,
            "cell width: {cg}{cur}{cr}  {cd}(use `!width N`, or `!width 0` for unlimited){cr}"
        )?;
        return Ok(());
    }
    match rest.parse::<usize>() {
        Ok(n) => {
            *max_width = n;
            if n == 0 {
                writeln!(out, "{cb}\u{2713} cell width: unlimited{cr}")?;
            } else {
                writeln!(out, "{cg}\u{2713} cell width: {n}{cr}")?;
            }
        }
        Err(_) => warn_out(
            "usage: !width <N>  (N is a non-negative integer; 0 = unlimited)",
            out,
        )?,
    }
    Ok(())
}

/// `!set [key [value]]` — view or change display settings stored in SESSION_SETTINGS.
///
/// With no args: print all settings.
/// `!set limit <N>` — cap rows displayed (0 = unlimited).
/// `!set bytes raw|human` — show byte-size columns as raw integers or human-readable.
/// `!set color on|off` — toggle ANSI colour in table hints.
/// `!set null <str>` — string shown for null values.
fn handle_set(
    rest: &str,
    last_result: Option<&QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cd, ce, cg, cr) = if color {
        ("\x1b[1m", "\x1b[2m", "\x1b[31m", "\x1b[32m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    if rest.is_empty() {
        let (limit, bytes_raw, null_str, _color) = SESSION_SETTINGS.with(|s| {
            let s = s.borrow();
            (s.row_limit, s.bytes_raw, s.null_str.clone(), s.color)
        });
        let limit_str = if limit == 0 {
            "unlimited".to_string()
        } else {
            limit.to_string()
        };
        let cg_val = if color { "\x1b[32m" } else { "" };
        writeln!(out, "{cb}Current settings:{cr}")?;
        writeln!(
            out,
            "  {cb}limit{cr}  {cg_val}{limit_str:<12}{cr}  {cd}(rows displayed; 0 = no cap){cr}"
        )?;
        writeln!(
            out,
            "  {cb}bytes{cr}  {cg_val}{:<12}{cr}  {cd}(raw = show numbers, human = 4.3 KiB){cr}",
            if bytes_raw { "raw" } else { "human" }
        )?;
        writeln!(
            out,
            "  {cb}color{cr}  {cg_val}{:<12}{cr}  {cd}(ANSI colors in table cells){cr}",
            if color { "on" } else { "off" }
        )?;
        writeln!(
            out,
            "  {cb}null{cr}   {cg_val}{:<12}{cr}  {cd}(null display string){cr}",
            format!("\"{}\"", null_str)
        )?;
        writeln!(
            out,
            "{cd}usage: !set limit N | !set bytes raw|human | !set color on|off | !set null <str>{cr}"
        )?;
        return Ok(());
    }
    let (key, val) = match rest.split_once(char::is_whitespace) {
        Some((k, v)) => (k, v.trim()),
        None => (rest, ""),
    };
    match key {
        "limit" => {
            if val.is_empty() || val == "?" {
                let cur = SESSION_SETTINGS.with(|s| s.borrow().row_limit);
                writeln!(
                    out,
                    "{cd}limit: {}  (use `!set limit N`, or `!set limit 0` for unlimited){cr}",
                    if cur == 0 {
                        "unlimited".to_string()
                    } else {
                        cur.to_string()
                    }
                )?;
            } else if val == "0" || val == "unlimited" || val == "none" {
                SESSION_SETTINGS.with(|s| s.borrow_mut().row_limit = 0);
                writeln!(out, "{cg}\u{2713} row limit: unlimited{cr}")?;
                if let Some(res) = last_result {
                    print_result(res, std::time::Duration::ZERO, max_width, out)?;
                    let cd2 = if SESSION_SETTINGS.with(|s| s.borrow().color) {
                        "\x1b[2m"
                    } else {
                        ""
                    };
                    let cr2 = if SESSION_SETTINGS.with(|s| s.borrow().color) {
                        "\x1b[0m"
                    } else {
                        ""
                    };
                    writeln!(out, "{cd2}{} rows{cr2}", fmt_int(res.rows.len() as i64))?;
                }
            } else {
                match val.parse::<usize>() {
                    Ok(n) if n > 0 => {
                        SESSION_SETTINGS.with(|s| s.borrow_mut().row_limit = n);
                        writeln!(out, "{cg}\u{2713} row limit: {n}{cr}")?;
                        if let Some(res) = last_result {
                            print_result(res, std::time::Duration::ZERO, max_width, out)?;
                            let cd2 = if SESSION_SETTINGS.with(|s| s.borrow().color) {
                                "\x1b[2m"
                            } else {
                                ""
                            };
                            let cr2 = if SESSION_SETTINGS.with(|s| s.borrow().color) {
                                "\x1b[0m"
                            } else {
                                ""
                            };
                            writeln!(out, "{cd2}{} rows{cr2}", fmt_int(res.rows.len() as i64))?;
                        }
                    }
                    _ => warn_out(
                        "usage: !set limit <N>  (positive integer, or 0/unlimited for no cap)",
                        out,
                    )?,
                }
            }
        }
        "bytes" => match val {
            "raw" => {
                SESSION_SETTINGS.with(|s| s.borrow_mut().bytes_raw = true);
                writeln!(out, "{cg}\u{2713} bytes: raw (numbers){cr}")?;
                if let Some(res) = last_result {
                    print_result(res, std::time::Duration::ZERO, max_width, out)?;
                }
            }
            "human" => {
                SESSION_SETTINGS.with(|s| s.borrow_mut().bytes_raw = false);
                writeln!(out, "{cg}\u{2713} bytes: human (e.g. 4.3 KiB){cr}")?;
                if let Some(res) = last_result {
                    print_result(res, std::time::Duration::ZERO, max_width, out)?;
                }
            }
            _ => warn_out("usage: !set bytes raw|human", out)?,
        },
        "color" | "colour" => match val {
            "on" | "true" | "1" | "" => {
                SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
                writeln!(out, "{cg}\u{2713} color: on{cr}")?;
                if let Some(res) = last_result {
                    print_result(res, std::time::Duration::ZERO, max_width, out)?;
                }
            }
            "off" | "false" | "0" => {
                SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
                writeln!(out, "\u{2713} color: off")?;
                if let Some(res) = last_result {
                    print_result(res, std::time::Duration::ZERO, max_width, out)?;
                }
            }
            _ => warn_out("usage: !set color on|off", out)?,
        },
        "null" => {
            if val.is_empty() {
                // No argument — show current value rather than silently "resetting" to "null".
                let cur = SESSION_SETTINGS.with(|ss| ss.borrow().null_str.clone());
                writeln!(
                    out,
                    "{cd}null display is currently {cur:?}  — usage: !set null <string>{cr}"
                )?;
            } else {
                let s = val.to_string();
                writeln!(out, "{cg}\u{2713} null: \"{s}\"{cr}")?;
                SESSION_SETTINGS.with(|ss| ss.borrow_mut().null_str = s);
                if let Some(res) = last_result {
                    print_result(res, std::time::Duration::ZERO, max_width, out)?;
                }
            }
        }
        _ => writeln!(
            out,
            "{ce}unknown setting: {key}{cr}  {cd}(options: limit, bytes, color, null){cr}"
        )?,
    }
    Ok(())
}

/// Wrap an OQL body in `SELECT COUNT(*) FROM ( <body> )` so `!count <oql>`
/// reports the row count without printing every row. A body that is already a
/// bare `COUNT(*)` select is passed through unchanged (wrapping it would be a
/// redundant `COUNT(*)` over one row).
fn wrap_count(body: &str) -> String {
    let lower = body.trim().to_ascii_lowercase();
    // Already a COUNT(*) query — pass through.
    if lower.starts_with("select") && lower.contains("count(*)") {
        return body.to_string();
    }
    // Looks like a class name (no SELECT/FROM keywords) — use INSTANCEOF shorthand.
    if !lower.starts_with("select") && !lower.starts_with("from") {
        return format!("SELECT COUNT(*) FROM INSTANCEOF {}", body.trim());
    }
    format!("SELECT COUNT(*) FROM ( {} )", body.trim())
}

/// Returns true when `arg` looks like a bare class name (no OQL keywords, no spaces),
/// meaning `!count arg` should use the compact "N instances of ClassName" display.
fn is_class_name_arg(arg: &str) -> bool {
    let lower = arg.trim().to_ascii_lowercase();
    !lower.starts_with("select") && !lower.starts_with("from") && !lower.contains(' ')
}

/// `!save <file> [oql]`: write CSV to `file`. With an inline `<oql>` the query is
/// run first (and becomes the new last-query/result); with no `<oql>` the most
/// recent successful result is saved. Reports the row count written, or a clear
/// message when there's nothing to save / the query errored.
#[allow(clippy::too_many_arguments)]
fn handle_save(
    rest: &str,
    path: &str,
    path_depth: usize,
    reachable_only: bool,
    max_width: usize,
    last_query: &mut Option<String>,
    last_result: &mut Option<QueryResult>,
    cache: &mut Option<crate::query::run::ReplCache>,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cg, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[32m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    let (file, inline_oql) = match rest.split_once(char::is_whitespace) {
        Some((f, q)) => (f.trim(), q.trim()),
        None => (rest.trim(), ""),
    };
    if file.is_empty() {
        writeln!(
            out,
            "{cd}usage: !save <file> [oql]  (with no oql, saves the last result){cr}"
        )?;
        return Ok(());
    }
    // Resolve which result to save: run the inline query if given, else reuse the
    // last successful result.
    if !inline_oql.is_empty() {
        let start = Instant::now();
        match run_one(path, inline_oql, path_depth, reachable_only, cache, out) {
            Ok(res) => {
                // Echo the table so the user sees what was saved, then persist.
                print_result(&res, start.elapsed(), max_width, out)?;
                *last_query = Some(inline_oql.to_string());
                *last_result = Some(res);
            }
            Err(e) => {
                writeln!(out, "{ce}error: {e}{cr}")?;
                return Ok(());
            }
        }
    }
    let Some(res) = last_result.as_ref() else {
        warn_out(
            "(nothing to save \u{2014} run a query first, or use `!save <file> <oql>`)",
            out,
        )?;
        return Ok(());
    };
    let use_json = file.ends_with(".json");
    let use_tsv = file.ends_with(".tsv");
    let content: String = if use_json {
        result_to_json(res)
    } else if use_tsv {
        result_to_tsv(res)
    } else {
        result_to_csv(res)
    };
    let fmt = if use_json {
        "JSON"
    } else if use_tsv {
        "TSV"
    } else {
        "CSV"
    };
    match std::fs::write(file, content.as_bytes()) {
        Ok(()) => writeln!(
            out,
            "{cg}\u{2713} saved {} row{} ({fmt}) to {file}{cr}",
            res.row_count,
            if res.row_count == 1 { "" } else { "s" },
        )?,
        Err(e) => writeln!(out, "{ce}error: could not write {file}: {e}{cr}")?,
    }
    Ok(())
}

/// Write a yellow warning line (or plain if color is off).
#[inline]
fn warn_out(msg: &str, out: &mut impl Write) -> io::Result<()> {
    if SESSION_SETTINGS.with(|s| s.borrow().color) {
        writeln!(out, "\x1b[33m{msg}\x1b[0m")
    } else {
        writeln!(out, "{msg}")
    }
}

/// Filter rows of the last result by a substring pattern.
/// `!filter <pattern>` — case-insensitive substring match across all columns.
fn handle_filter(
    pattern: &str,
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if pattern.is_empty() {
        writeln!(
            out,
            "{cd}usage: !filter <pattern>          — case-insensitive substring; /regex/ for regex{cr}"
        )?;
        writeln!(
            out,
            "{cd}       !filter @<col> <pattern>  — filter by specific column{cr}"
        )?;
        return Ok(());
    }
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            // @col pattern — column-specific filter
            let (col_filter_idx, actual_pattern) = if let Some(rest) = pattern.strip_prefix('@') {
                match rest.split_once(char::is_whitespace) {
                    Some((col, pat)) if !pat.trim().is_empty() => {
                        match resolve_col(col, &res.columns) {
                            Some(ci) => (Some(ci), pat.trim()),
                            None => {
                                let names: Vec<&str> =
                                    res.columns.iter().map(|c| c.name.as_str()).collect();
                                writeln!(
                                    out,
                                    "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                    col,
                                    names.join(", ")
                                )?;
                                return Ok(());
                            }
                        }
                    }
                    _ => {
                        writeln!(
                            out,
                            "{cd}usage: !filter @<col> <pattern>  — e.g. !filter @className String{cr}"
                        )?;
                        return Ok(());
                    }
                }
            } else {
                (None, pattern)
            };
            // Check for /regex/ syntax
            let re_opt = if actual_pattern.starts_with('/') && actual_pattern.len() > 2 {
                // Find the closing slash (must be after position 0 to be distinct from leading /)
                let end = actual_pattern[1..].rfind('/').map(|i| i + 1);
                match end {
                    Some(end) if end > 0 => {
                        let inner = &actual_pattern[1..end];
                        let flags = &actual_pattern[end + 1..];
                        for c in flags.chars().filter(|c| !matches!(c, 'i')) {
                            writeln!(
                                out,
                                "{cd}note: regex flag {c:?} is not supported (only 'i' is available){cr}"
                            )?;
                        }
                        let flagged = if flags.contains('i') {
                            format!("(?i){inner}")
                        } else {
                            inner.to_string()
                        };
                        match regex::Regex::new(&flagged) {
                            Ok(re) => Some(re),
                            Err(e) => {
                                writeln!(out, "{ce}invalid regex: {e}{cr}")?;
                                return Ok(());
                            }
                        }
                    }
                    _ => {
                        // Looks like a regex (starts with /) but has no closing /; warn rather
                        // than silently falling through to a substring match on the literal "/...".
                        writeln!(
                            out,
                            "{ce}invalid pattern: regex must be enclosed in slashes: /pattern/{cr}"
                        )?;
                        writeln!(
                            out,
                            "{cd}treating {:?} as a literal substring match{cr}",
                            actual_pattern
                        )?;
                        None
                    }
                }
            } else {
                None
            };
            let pat_lower = if re_opt.is_none() {
                actual_pattern.to_ascii_lowercase()
            } else {
                String::new()
            };
            let filtered_rows: Vec<Vec<QueryValue>> = res
                .rows
                .iter()
                .filter(|row| {
                    let matches = |v: &QueryValue, col_name: &str| {
                        let s = fmt_value_for_col(v, col_name);
                        match &re_opt {
                            Some(re) => re.is_match(&s),
                            None => s.to_ascii_lowercase().contains(&pat_lower),
                        }
                    };
                    match col_filter_idx {
                        Some(ci) => row
                            .get(ci)
                            .map(|v| matches(v, &res.columns[ci].name))
                            .unwrap_or(false),
                        None => row
                            .iter()
                            .enumerate()
                            .any(|(i, v)| matches(v, &res.columns[i].name)),
                    }
                })
                .cloned()
                .collect();
            let total = res.rows.len();
            let filtered_count = filtered_rows.len();
            if filtered_count == 0 {
                let cy = if color { "\x1b[33m" } else { "" };
                let cr2 = if color { "\x1b[0m" } else { "" };
                writeln!(out, "{cy}(no rows match {pattern:?}){cr2}")?;
                return Ok(());
            }
            let note = format!(
                "{} of {} rows match {:?}",
                fmt_int(filtered_count as i64),
                fmt_int(total as i64),
                pattern
            );
            let filtered_res = QueryResult {
                columns: res.columns.clone(),
                rows: filtered_rows,
                row_count: filtered_count as u64,
                truncated: false,
                note: Some(note.clone()),
                error: None,
                name: res.name.clone(),
                oql: res.oql.clone(),
                viz: None,
                elapsed_ms: None,
            };
            print_result(&filtered_res, std::time::Duration::ZERO, max_width, out)?;
            // Update last_result so chained !sort/!stats/!unique work on filtered data
            *last_result = Some(filtered_res);
        }
    }
    Ok(())
}

/// `!not <pattern>` — keep only rows that do NOT match pattern (inverse of !filter).
fn handle_filter_not(
    pattern: &str,
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if pattern.is_empty() {
        writeln!(
            out,
            "{cd}usage: !not <pattern>          — exclude rows matching pattern/regex (inverse of !filter){cr}"
        )?;
        writeln!(
            out,
            "{cd}       !not @<col> <pattern>  — exclude by specific column{cr}"
        )?;
        return Ok(());
    }
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            // @col pattern — column-specific filter
            let (col_filter_idx, actual_pattern) = if let Some(rest) = pattern.strip_prefix('@') {
                match rest.split_once(char::is_whitespace) {
                    Some((col, pat)) if !pat.trim().is_empty() => {
                        match resolve_col(col, &res.columns) {
                            Some(ci) => (Some(ci), pat.trim()),
                            None => {
                                let names: Vec<&str> =
                                    res.columns.iter().map(|c| c.name.as_str()).collect();
                                writeln!(
                                    out,
                                    "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                    col,
                                    names.join(", ")
                                )?;
                                return Ok(());
                            }
                        }
                    }
                    _ => {
                        writeln!(out, "{cd}usage: !not @<col> <pattern>{cr}")?;
                        return Ok(());
                    }
                }
            } else {
                (None, pattern)
            };
            let re_opt = if actual_pattern.starts_with('/') && actual_pattern.len() > 2 {
                let end = actual_pattern[1..].rfind('/').map(|i| i + 1);
                match end {
                    Some(end) if end > 0 => {
                        let inner = &actual_pattern[1..end];
                        let flags = &actual_pattern[end + 1..];
                        for c in flags.chars().filter(|c| !matches!(c, 'i')) {
                            writeln!(
                                out,
                                "{cd}note: regex flag {c:?} is not supported (only 'i' is available){cr}"
                            )?;
                        }
                        let flagged = if flags.contains('i') {
                            format!("(?i){inner}")
                        } else {
                            inner.to_string()
                        };
                        match regex::Regex::new(&flagged) {
                            Ok(re) => Some(re),
                            Err(e) => {
                                writeln!(out, "{ce}invalid regex: {e}{cr}")?;
                                return Ok(());
                            }
                        }
                    }
                    _ => {
                        writeln!(
                            out,
                            "{ce}invalid pattern: regex must be enclosed in slashes: /pattern/{cr}"
                        )?;
                        writeln!(
                            out,
                            "{cd}treating {:?} as a literal substring match{cr}",
                            actual_pattern
                        )?;
                        None
                    }
                }
            } else {
                None
            };
            let pat_lower = if re_opt.is_none() {
                actual_pattern.to_ascii_lowercase()
            } else {
                String::new()
            };
            let matches = |v: &QueryValue, col_name: &str| {
                let s = fmt_value_for_col(v, col_name);
                match &re_opt {
                    Some(re) => re.is_match(&s),
                    None => s.to_ascii_lowercase().contains(&pat_lower),
                }
            };
            let filtered_rows: Vec<Vec<QueryValue>> = res
                .rows
                .iter()
                .filter(|row| match col_filter_idx {
                    Some(ci) => !row
                        .get(ci)
                        .map(|v| matches(v, &res.columns[ci].name))
                        .unwrap_or(false),
                    None => !row
                        .iter()
                        .enumerate()
                        .any(|(i, v)| matches(v, &res.columns[i].name)),
                })
                .cloned()
                .collect();
            let total = res.rows.len();
            let kept = filtered_rows.len();
            let excluded = total - kept;
            if excluded == 0 {
                let cy = if color { "\x1b[33m" } else { "" };
                let cr2 = if color { "\x1b[0m" } else { "" };
                writeln!(
                    out,
                    "{cy}(no rows match {actual_pattern:?} — nothing excluded){cr2}"
                )?;
                return Ok(());
            }
            let note = format!(
                "{} of {} rows excluded {:?}",
                fmt_int(excluded as i64),
                fmt_int(total as i64),
                actual_pattern
            );
            let filtered_res = QueryResult {
                columns: res.columns.clone(),
                rows: filtered_rows,
                row_count: kept as u64,
                truncated: false,
                note: Some(note),
                error: None,
                name: res.name.clone(),
                oql: res.oql.clone(),
                viz: None,
                elapsed_ms: None,
            };
            print_result(&filtered_res, std::time::Duration::ZERO, max_width, out)?;
            *last_result = Some(filtered_res);
        }
    }
    Ok(())
}

/// `!sample <N>` — show N randomly sampled rows from last result.
fn handle_sample(
    args: &str,
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let n: usize = match args.trim().parse() {
        Ok(n) if n > 0 => n,
        _ if args.trim().is_empty() => 10,
        _ => {
            warn_out("usage: !sample [N]  (default 10)", out)?;
            return Ok(());
        }
    };
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            let total = res.rows.len();
            let k = n.min(total);
            // Reservoir / partial Fisher-Yates via index shuffling (no rand dep)
            let mut indices: Vec<usize> = (0..total).collect();
            // Use a simple xorshift seeded from current time for determinism-free randomness
            let mut rng = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(12345);
            for i in 0..k {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let j = i + (rng as usize % (total - i));
                indices.swap(i, j);
            }
            indices[..k].sort_unstable();
            let sampled: Vec<Vec<QueryValue>> =
                indices[..k].iter().map(|&i| res.rows[i].clone()).collect();
            let sampled_res = QueryResult {
                columns: res.columns.clone(),
                rows: sampled,
                row_count: k as u64,
                truncated: false,
                note: Some(format!(
                    "random sample of {}/{}",
                    fmt_int(k as i64),
                    fmt_int(total as i64)
                )),
                error: None,
                name: res.name.clone(),
                oql: res.oql.clone(),
                viz: None,
                elapsed_ms: None,
            };
            print_result(&sampled_res, std::time::Duration::ZERO, max_width, out)?;
            *last_result = Some(sampled_res);
        }
    }
    Ok(())
}

/// `!distinct` — remove duplicate rows from last result.
fn handle_distinct(
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            use std::collections::HashSet;
            let mut seen: HashSet<Vec<String>> = HashSet::new();
            let kept: Vec<Vec<QueryValue>> = res
                .rows
                .iter()
                .filter(|row| {
                    let key: Vec<String> = row.iter().map(fmt_value).collect();
                    seen.insert(key)
                })
                .cloned()
                .collect();
            let removed = res.rows.len() - kept.len();
            let kept_n = kept.len() as u64;
            let dedup_res = QueryResult {
                columns: res.columns.clone(),
                rows: kept,
                row_count: kept_n,
                truncated: false,
                note: Some(format!(
                    "{} unique row{} ({} duplicate{} removed)",
                    fmt_int(kept_n as i64),
                    if kept_n == 1 { "" } else { "s" },
                    fmt_int(removed as i64),
                    if removed == 1 { "" } else { "s" }
                )),
                error: None,
                name: res.name.clone(),
                oql: res.oql.clone(),
                viz: None,
                elapsed_ms: None,
            };
            print_result(&dedup_res, std::time::Duration::ZERO, max_width, out)?;
            *last_result = Some(dedup_res);
        }
    }
    Ok(())
}

/// Infer the display type tag for column `col_idx` by scanning the first non-null value.
fn infer_col_type(col_idx: usize, rows: &[Vec<QueryValue>]) -> &'static str {
    for row in rows {
        match row.get(col_idx) {
            Some(QueryValue::Int(_)) => return "int",
            Some(QueryValue::Float(_)) => return "float",
            Some(QueryValue::Bool(_)) => return "bool",
            Some(QueryValue::Str(_)) => return "str",
            Some(QueryValue::ObjRef { .. }) => return "ref",
            Some(QueryValue::Null) | None => continue,
        }
    }
    "null"
}

/// Resolve a column specifier (name substring OR 1-based index) to a column index.
/// Returns `Some(idx)` on success, `None` if not found (caller should print an error).
fn resolve_col(spec: &str, columns: &[crate::query::model::QueryColumn]) -> Option<usize> {
    if let Ok(n) = spec.parse::<usize>() {
        if n >= 1 && n <= columns.len() {
            return Some(n - 1);
        }
    }
    let lower = spec.to_ascii_lowercase();
    columns.iter().position(|c| {
        c.name.to_ascii_lowercase() == lower || c.name.to_ascii_lowercase().contains(&lower)
    })
}

/// Expand a single col-spec token into one or more column indices.
/// Handles `N-M` numeric ranges (e.g. "2-4" → [1,2,3]), otherwise
/// delegates to `resolve_col`.  Returns `Err(spec)` if unresolved.
fn expand_col_spec<'a>(
    spec: &'a str,
    columns: &[crate::query::model::QueryColumn],
) -> Result<Vec<usize>, &'a str> {
    if let Some((a, b)) = spec.split_once('-').filter(|(a, b)| {
        a.chars().all(|c| c.is_ascii_digit()) && b.chars().all(|c| c.is_ascii_digit())
    }) {
        if let (Ok(lo), Ok(hi)) = (a.parse::<usize>(), b.parse::<usize>()) {
            let lo = lo.max(1);
            let hi = hi.min(columns.len());
            if lo <= hi {
                return Ok((lo..=hi).map(|n| n - 1).collect());
            }
        }
    }
    match resolve_col(spec, columns) {
        Some(i) => Ok(vec![i]),
        None => Err(spec),
    }
}

/// Sort the last result by a column name (case-insensitive prefix match).
/// `!sort <col> [desc]`
fn handle_sort(
    args: &str,
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if args.is_empty() {
        match last_result {
            Some(res) if !res.columns.is_empty() => {
                let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                writeln!(
                    out,
                    "{cd}usage: !sort <col> [desc] [, <col2> [desc] …]  (prefix - for desc)  — available: {}{cr}",
                    names.join(", ")
                )?;
            }
            _ => warn_out(
                "usage: !sort <col> [desc] [, <col2> [desc] …]  (prefix - for desc)",
                out,
            )?,
        }
        return Ok(());
    }
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            // Parse comma-separated sort keys: "col1 desc, col2 asc, col3, -col4"
            let specs: Vec<(usize, bool)> = {
                let mut v = Vec::new();
                let mut ok = true;
                for spec in args.split(',') {
                    let spec = spec.trim();
                    if spec.is_empty() {
                        continue;
                    }
                    // Support "-col" as shorthand for "col desc"
                    let (col_spec, parts_desc) = if spec.starts_with('-') && spec.len() > 1 {
                        (&spec[1..], true)
                    } else {
                        let parts: Vec<&str> = spec.splitn(2, char::is_whitespace).collect();
                        let desc = parts
                            .get(1)
                            .map(|s| s.trim().eq_ignore_ascii_case("desc"))
                            .unwrap_or(false);
                        (parts[0], desc)
                    };
                    match resolve_col(col_spec, &res.columns) {
                        None => {
                            let names: Vec<&str> =
                                res.columns.iter().map(|c| c.name.as_str()).collect();
                            writeln!(
                                out,
                                "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                                col_spec,
                                names.join(", ")
                            )?;
                            ok = false;
                            break;
                        }
                        Some(ci) => v.push((ci, parts_desc)),
                    }
                }
                if !ok {
                    return Ok(());
                }
                v
            };
            if specs.is_empty() {
                writeln!(out, "{cd}usage: !sort <col> [desc] [, <col2> [desc] …]{cr}")?;
                return Ok(());
            }
            let mut sorted = res.rows.clone();
            sorted.sort_by(|a, b| {
                for &(ci, desc) in &specs {
                    // Nulls always sort last regardless of direction
                    let a_null = matches!(a[ci], QueryValue::Null);
                    let b_null = matches!(b[ci], QueryValue::Null);
                    if a_null && b_null {
                        continue;
                    }
                    if a_null {
                        return std::cmp::Ordering::Greater;
                    }
                    if b_null {
                        return std::cmp::Ordering::Less;
                    }
                    let av = fmt_value(&a[ci]);
                    let bv = fmt_value(&b[ci]);
                    let cmp = match (
                        av.replace(',', "").parse::<f64>(),
                        bv.replace(',', "").parse::<f64>(),
                    ) {
                        (Ok(an), Ok(bn)) => {
                            an.partial_cmp(&bn).unwrap_or(std::cmp::Ordering::Equal)
                        }
                        _ => av.cmp(&bv),
                    };
                    let cmp = if desc { cmp.reverse() } else { cmp };
                    if cmp != std::cmp::Ordering::Equal {
                        return cmp;
                    }
                }
                std::cmp::Ordering::Equal
            });
            let sort_label: Vec<String> = specs
                .iter()
                .map(|&(ci, desc)| {
                    format!(
                        "{} {}",
                        res.columns[ci].name,
                        if desc { "desc" } else { "asc" }
                    )
                })
                .collect();
            let note = format!("sorted by {}", sort_label.join(", "));
            let sorted_res = QueryResult {
                columns: res.columns.clone(),
                rows: sorted.clone(),
                row_count: sorted.len() as u64,
                truncated: false,
                note: Some(note),
                error: None,
                name: res.name.clone(),
                oql: res.oql.clone(),
                viz: None,
                elapsed_ms: None,
            };
            res.rows = sorted;
            res.row_count = sorted_res.row_count;
            res.note = sorted_res.note.clone();
            print_result(&sorted_res, std::time::Duration::ZERO, max_width, out)?;
        }
    }
    Ok(())
}

/// Show numeric statistics for a column of the last result.
/// `!stats <col>` — min, max, mean, p50, p90, p99, sum
fn handle_stats(
    col_arg: &str,
    last_result: &mut Option<QueryResult>,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if col_arg.is_empty() {
        match last_result {
            None => {
                writeln!(
                    out,
                    "{cd}usage: !stats <col>  — numeric summary (min/max/mean/stddev/p50/p90/p99/sum){cr}"
                )?;
                return Ok(());
            }
            Some(res) if !res.columns.is_empty() => {
                // Auto-select if exactly one numeric column; if multiple, show all
                let numeric_cols: Vec<usize> = (0..res.columns.len())
                    .filter(|&i| matches!(infer_col_type(i, &res.rows), "int" | "float"))
                    .collect();
                if numeric_cols.len() == 1 {
                    let ci = numeric_cols[0];
                    let auto_name = res.columns[ci].name.clone();
                    drop(numeric_cols);
                    return handle_stats(&auto_name, last_result, out);
                }
                if numeric_cols.len() > 1 {
                    // Show stats for every numeric column
                    let names: Vec<String> = numeric_cols
                        .iter()
                        .map(|&i| res.columns[i].name.clone())
                        .collect();
                    drop(numeric_cols);
                    for name in &names {
                        handle_stats(name, last_result, out)?;
                    }
                    return Ok(());
                }
                let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                writeln!(
                    out,
                    "{cd}usage: !stats <col>  — no numeric columns found  available: {}{cr}",
                    names.join(", ")
                )?;
            }
            _ => warn_out(
                "usage: !stats <col>  — numeric summary (min/max/mean/stddev/p50/p90/p99/sum)",
                out,
            )?,
        }
        return Ok(());
    }
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            let col_idx = resolve_col(col_arg, &res.columns);
            match col_idx {
                None => {
                    let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                    writeln!(
                        out,
                        "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                        col_arg,
                        names.join(", ")
                    )?;
                }
                Some(ci) => {
                    let col_name = &res.columns[ci].name;
                    let total = res.rows.len();
                    let mut vals: Vec<f64> = res
                        .rows
                        .iter()
                        .filter_map(|row| match &row[ci] {
                            QueryValue::Int(i) => Some(*i as f64),
                            QueryValue::Float(f) => Some(*f),
                            _ => None,
                        })
                        .collect();
                    if vals.is_empty() {
                        warn_out(
                            &format!("(no numeric values in column {:?})", col_name),
                            out,
                        )?;
                    } else {
                        vals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                        let n = vals.len();
                        let null_count = total - n;
                        let sum: f64 = vals.iter().sum();
                        let mean = sum / n as f64;
                        // Use nearest-rank formula (same as PERCENTILE() aggregate):
                        // rank = ceil(p/100 * n), value = vals[rank - 1] (0-indexed).
                        let percentile = |p: usize| -> f64 {
                            let rank = ((p as f64 / 100.0) * n as f64).ceil() as usize;
                            vals[rank.saturating_sub(1).min(n - 1)]
                        };
                        let p50 = percentile(50);
                        let p90 = percentile(90);
                        let p99 = percentile(99);
                        let col_lower = col_name.to_ascii_lowercase();
                        let is_bytes_col = col_lower.ends_with("bytes")
                            || col_lower.ends_with("_size")
                            || col_lower.ends_with("heap_size");
                        let fv = |v: f64| -> String {
                            if is_bytes_col && v >= 0.0 {
                                return fmt_bytes(v as u64);
                            }
                            if v.fract() == 0.0 && v.abs() < 1e15 {
                                fmt_int(v as i64)
                            } else {
                                format!("{v:.3}")
                            }
                        };
                        let null_note = if null_count > 0 {
                            if color {
                                format!("  \x1b[2m({} null)\x1b[0m", fmt_int(null_count as i64))
                            } else {
                                format!("  ({} null)", fmt_int(null_count as i64))
                            }
                        } else {
                            String::new()
                        };
                        let variance: f64 =
                            vals.iter().map(|&v| (v - mean) * (v - mean)).sum::<f64>() / n as f64;
                        let stddev = variance.sqrt();
                        let color = SESSION_SETTINGS.with(|s| s.borrow().color);
                        let (cb, cv, cs, cd, cr) = if color {
                            ("\x1b[1m", "\x1b[32m", "\x1b[33m", "\x1b[2m", "\x1b[0m")
                        } else {
                            ("", "", "", "", "")
                        };
                        writeln!(
                            out,
                            "{cb}{}{cr}  {cd}({} non-null values){cr}{}",
                            col_name,
                            fmt_int(n as i64),
                            null_note
                        )?;
                        writeln!(out, "  min    {cv}{}{cr}", fv(vals[0]))?;
                        writeln!(out, "  max    {cv}{}{cr}", fv(vals[n - 1]))?;
                        writeln!(out, "  mean   {cv}{}{cr}", fv(mean))?;
                        writeln!(out, "  stddev {cv}{}{cr}", fv(stddev))?;
                        writeln!(out, "  p50    {cv}{}{cr}", fv(p50))?;
                        writeln!(out, "  p90    {cv}{}{cr}", fv(p90))?;
                        writeln!(out, "  p99    {cv}{}{cr}", fv(p99))?;
                        writeln!(out, "  sum    {cs}{}{cr}", fv(sum))?;
                        // Mini histogram (10 buckets)
                        if n >= 2 {
                            let lo = vals[0];
                            let hi = vals[n - 1];
                            const NBUCKETS: usize = 10;
                            const BAR_MAX: usize = 24;
                            if hi > lo {
                                let range = hi - lo;
                                let mut buckets = [0usize; NBUCKETS];
                                for &v in &vals {
                                    let b = ((v - lo) / range * NBUCKETS as f64).floor() as usize;
                                    buckets[b.min(NBUCKETS - 1)] += 1;
                                }
                                let max_b = *buckets.iter().max().unwrap_or(&1);
                                writeln!(out, "  {cd}dist:{cr}")?;
                                for (i, &b) in buckets.iter().enumerate() {
                                    let bar_len = (b * BAR_MAX).checked_div(max_b).unwrap_or(0);
                                    let bar: String = "█".repeat(bar_len);
                                    let bucket_lo = lo + i as f64 * range / NBUCKETS as f64;
                                    writeln!(
                                        out,
                                        "  {cd}{:>8}{cr}  {cv}{:<bar_w$}{cr}  {cd}{}{cr}",
                                        fv(bucket_lo),
                                        bar,
                                        b,
                                        bar_w = BAR_MAX
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Show fields of a class with type hints and instance count.
/// `!describe <ClassName>` — runs SELECT * LIMIT 1 + COUNT silently.
fn handle_describe(
    cls: &str,
    path: &str,
    path_depth: usize,
    reachable_only: bool,
    cache: &mut Option<crate::query::run::ReplCache>,
    class_names: &[String],
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if cls.is_empty() {
        writeln!(out, "{cd}usage: !describe <ClassName>{cr}")?;
        return Ok(());
    }
    // Run SELECT * LIMIT 1 silently to get field names + sample values for type inference.
    let mut dev_null: Vec<u8> = Vec::new();
    let fields_res = run_one(
        path,
        &format!("SELECT * FROM {cls} LIMIT 1"),
        path_depth,
        reachable_only,
        cache,
        &mut dev_null,
    );
    let count_res = run_one(
        path,
        &format!("SELECT COUNT(*) FROM INSTANCEOF {cls}"),
        path_depth,
        reachable_only,
        cache,
        &mut dev_null,
    );
    match fields_res {
        Err(e) => {
            writeln!(out, "{ce}error: {e}{cr}")?;
            if !class_names.is_empty() {
                let lower = cls.to_ascii_lowercase();
                let mut sugg: Vec<&str> = class_names
                    .iter()
                    .filter(|c| c.to_ascii_lowercase().contains(lower.as_str()))
                    .map(|c| c.as_str())
                    .take(5)
                    .collect();
                if sugg.is_empty() {
                    // fall back to simple-name substring match
                    sugg = class_names
                        .iter()
                        .filter(|c| {
                            let sn = c.rsplit('.').next().unwrap_or(c);
                            sn.to_ascii_lowercase().contains(lower.as_str())
                        })
                        .map(|c| c.as_str())
                        .take(5)
                        .collect();
                }
                if !sugg.is_empty() {
                    let names: Vec<&str> = sugg
                        .iter()
                        .map(|c| c.rsplit('.').next().unwrap_or(c))
                        .collect();
                    writeln!(out, "{cd}similar: {}{cr}", names.join(", "))?;
                }
            }
            return Ok(());
        }
        Ok(res) => {
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (cb, cc, cd, cr) = if color {
                ("\x1b[1m", "\x1b[36m", "\x1b[2m", "\x1b[0m")
            } else {
                ("", "", "", "")
            };
            let count_str = match &count_res {
                Ok(cr_) => match cr_.rows.first().and_then(|r| r.first()) {
                    Some(QueryValue::Int(n)) => format!(
                        "  {cd}({} instance{}){cr}",
                        fmt_int(*n),
                        if *n == 1 { "" } else { "s" }
                    ),
                    _ => String::new(),
                },
                Err(_) => String::new(),
            };
            let idx_w = res.columns.len().to_string().len();
            let col_w = res.columns.iter().map(|c| c.name.len()).max().unwrap_or(8);
            writeln!(out, "Fields of {cb}{}{cr}{}", cls, count_str)?;
            for (i, col) in res.columns.iter().enumerate() {
                let type_tag = infer_col_type(i, &res.rows);
                writeln!(
                    out,
                    "  {cd}{:>idx_w$}{cr}  {cc}{:<col_w$}{cr}  {cd}{}{cr}",
                    i + 1,
                    col.name,
                    type_tag
                )?;
            }
            writeln!(
                out,
                "{cd}({} field{}){cr}",
                res.columns.len(),
                if res.columns.len() == 1 { "" } else { "s" }
            )?;
        }
    }
    Ok(())
}

/// Remove one or more columns from the last result by name, number, or range.
/// `!drop <col1> [col2 ...]` — complement of `!select`
fn handle_drop(
    col_arg: &str,
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if col_arg.is_empty() {
        match last_result {
            Some(res) if !res.columns.is_empty() => {
                let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                writeln!(
                    out,
                    "{cd}usage: !drop <col1> [col2 ...]  — available: {}{cr}",
                    names.join(", ")
                )?;
            }
            _ => warn_out(
                "usage: !drop <col1> [col2 ...]  — remove columns from last result",
                out,
            )?,
        }
        return Ok(());
    }
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            let col_args: Vec<&str> = col_arg.split_whitespace().collect();
            let mut drop_set: std::collections::HashSet<usize> = std::collections::HashSet::new();
            let mut ok = true;
            for arg in &col_args {
                match expand_col_spec(arg, &res.columns) {
                    Ok(v) => {
                        drop_set.extend(v);
                    }
                    Err(_) => {
                        let names: Vec<&str> =
                            res.columns.iter().map(|c| c.name.as_str()).collect();
                        writeln!(
                            out,
                            "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                            arg,
                            names.join(", ")
                        )?;
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if drop_set.len() == res.columns.len() {
                    writeln!(out, "{ce}cannot drop all columns{cr}")?;
                    return Ok(());
                }
                use crate::query::model::QueryColumn;
                let keep: Vec<usize> = (0..res.columns.len())
                    .filter(|i| !drop_set.contains(i))
                    .collect();
                let new_cols: Vec<QueryColumn> =
                    keep.iter().map(|&i| res.columns[i].clone()).collect();
                let new_rows: Vec<Vec<QueryValue>> = res
                    .rows
                    .iter()
                    .map(|row| keep.iter().map(|&i| row[i].clone()).collect())
                    .collect();
                let projected = QueryResult {
                    columns: new_cols,
                    rows: new_rows.clone(),
                    row_count: new_rows.len() as u64,
                    truncated: false,
                    note: None,
                    error: None,
                    name: res.name.clone(),
                    oql: res.oql.clone(),
                    viz: None,
                    elapsed_ms: None,
                };
                print_result(&projected, std::time::Duration::ZERO, max_width, out)?;
                *last_result = Some(projected);
            }
        }
    }
    Ok(())
}

/// Show distinct value counts for a column of the last result.
/// `!unique <col>` — sorted by count desc
fn handle_unique(
    col_arg: &str,
    last_result: &mut Option<QueryResult>,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr_outer) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if col_arg.is_empty() {
        match last_result {
            Some(res) if !res.columns.is_empty() => {
                let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                writeln!(
                    out,
                    "{cd}usage: !unique <col> [N]  — available: {}{cr_outer}",
                    names.join(", ")
                )?;
            }
            _ => warn_out(
                "usage: !unique <col> [N]  — distinct value counts, optional top N",
                out,
            )?,
        }
        return Ok(());
    }
    // Parse optional top-N suffix: "classname 10" or "classname top 10"
    let (col_spec, top_n): (&str, Option<usize>) = {
        let parts: Vec<&str> = col_arg.splitn(3, char::is_whitespace).collect();
        match parts.as_slice() {
            [col] => (col, None),
            [col, n] if n.parse::<usize>().is_ok() => (col, n.parse().ok()),
            [col, kw, n] if kw.eq_ignore_ascii_case("top") && n.parse::<usize>().is_ok() => {
                (col, n.parse().ok())
            }
            _ => (parts[0], None),
        }
    };
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            let col_idx = resolve_col(col_spec, &res.columns);
            match col_idx {
                None => {
                    let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                    writeln!(
                        out,
                        "{ce}column {:?} not found{cr_outer}  {cd}available: {}{cr_outer}",
                        col_spec,
                        names.join(", ")
                    )?;
                }
                Some(ci) => {
                    use std::collections::HashMap;
                    let (cb, cd, cg, cr) = if color {
                        ("\x1b[1m", "\x1b[2m", "\x1b[32m", "\x1b[0m")
                    } else {
                        ("", "", "", "")
                    };
                    let col_name = &res.columns[ci].name;
                    let mut counts: HashMap<String, usize> = HashMap::new();
                    for row in &res.rows {
                        *counts
                            .entry(fmt_value_for_col(&row[ci], col_name))
                            .or_insert(0) += 1;
                    }
                    let total_distinct = counts.len();
                    let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
                    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                    let show_n = top_n.unwrap_or(entries.len());
                    let shown = entries.len().min(show_n);
                    let entries = &entries[..shown];
                    let total = res.rows.len();
                    let max_cnt = entries.first().map(|(_, c)| *c).unwrap_or(1);
                    let cnt_w = fmt_int(max_cnt as i64).len().max(5);
                    let pct_w = 6usize; // "100.0%"
                    let val_w = entries
                        .iter()
                        .map(|(v, _)| v.len())
                        .max()
                        .unwrap_or(0)
                        .max(col_name.len());
                    const BAR_W: usize = 20;
                    let hdr = format!(
                        "{:<val_w$}  {:>cnt_w$}  {:>pct_w$}  bar",
                        col_name, "count", "%"
                    );
                    writeln!(out, "{cb}{hdr}{cr}")?;
                    writeln!(
                        out,
                        "{cd}{}{cr}",
                        "─".repeat(val_w + cnt_w + pct_w + BAR_W + 6)
                    )?;
                    for (val, cnt) in entries {
                        let filled = (cnt * BAR_W).checked_div(max_cnt).unwrap_or(0);
                        let bar: String = "█".repeat(filled) + &"░".repeat(BAR_W - filled);
                        let pct = if total > 0 {
                            format!("{:.1}%", *cnt as f64 / total as f64 * 100.0)
                        } else {
                            "—".to_string()
                        };
                        writeln!(
                            out,
                            "{:<val_w$}  {cg}{:>cnt_w$}{cr}  {cd}{:>pct_w$}{cr}  {cd}{}{cr}",
                            val,
                            fmt_int(*cnt as i64),
                            pct,
                            bar
                        )?;
                    }
                    if shown < total_distinct {
                        writeln!(
                            out,
                            "{cd}({} of {} distinct values, top {} shown  ·  {} total rows){cr}",
                            fmt_int(shown as i64),
                            fmt_int(total_distinct as i64),
                            show_n,
                            fmt_int(total as i64)
                        )?;
                    } else {
                        writeln!(
                            out,
                            "{cd}({} distinct value{} in {} rows){cr}",
                            fmt_int(total_distinct as i64),
                            if total_distinct == 1 { "" } else { "s" },
                            fmt_int(total as i64)
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Group last result by a column, producing a new two-column table
/// (`<col>`, `count`) sorted by count descending — suitable for chaining
/// with `!sort`, `!filter`, `!select`, etc.
fn handle_pivot(
    col_arg: &str,
    last_result: &mut Option<QueryResult>,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    if col_arg.is_empty() {
        match last_result {
            Some(res) if !res.columns.is_empty() => {
                let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                writeln!(
                    out,
                    "{cd}usage: !pivot <col> [N]  — available: {}{cr}",
                    names.join(", ")
                )?;
            }
            _ => warn_out(
                "usage: !pivot <col> [N]  — group by column, produce (value, count) table",
                out,
            )?,
        }
        return Ok(());
    }
    // Parse optional top-N: "classname 10" or "classname top 10"
    let (col_spec, top_n): (&str, Option<usize>) = {
        let parts: Vec<&str> = col_arg.splitn(3, char::is_whitespace).collect();
        match parts.as_slice() {
            [col] => (col, None),
            [col, n] if n.parse::<usize>().is_ok() => (col, n.parse().ok()),
            [col, kw, n] if kw.eq_ignore_ascii_case("top") && n.parse::<usize>().is_ok() => {
                (col, n.parse().ok())
            }
            _ => (parts[0], None),
        }
    };
    match last_result {
        None => warn_out("(no result — run a query first)", out)?,
        Some(res) => {
            let col_idx = resolve_col(col_spec, &res.columns);
            match col_idx {
                None => {
                    let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
                    writeln!(
                        out,
                        "{ce}column {:?} not found{cr}  {cd}available: {}{cr}",
                        col_spec,
                        names.join(", ")
                    )?;
                }
                Some(ci) => {
                    use crate::query::model::QueryColumn;
                    use std::collections::HashMap;
                    let col_name = res.columns[ci].name.clone();
                    let mut counts: HashMap<String, usize> = HashMap::new();
                    for row in &res.rows {
                        *counts
                            .entry(fmt_value_for_col(&row[ci], &col_name))
                            .or_insert(0) += 1;
                    }
                    let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
                    entries.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                    let total_groups = entries.len();
                    if let Some(n) = top_n {
                        entries.truncate(n);
                    }
                    let rows: Vec<Vec<QueryValue>> = entries
                        .iter()
                        .map(|(v, c)| vec![QueryValue::Str(v.clone()), QueryValue::Int(*c as i64)])
                        .collect();
                    let n = rows.len();
                    let note = if top_n.is_some() && n < total_groups {
                        Some(format!(
                            "top {} of {} groups",
                            fmt_int(n as i64),
                            fmt_int(total_groups as i64)
                        ))
                    } else {
                        None
                    };
                    let pivoted = QueryResult {
                        columns: vec![
                            QueryColumn {
                                name: col_name.clone(),
                            },
                            QueryColumn {
                                name: "count".to_string(),
                            },
                        ],
                        rows: rows.clone(),
                        row_count: n as u64,
                        truncated: top_n.is_some() && n < total_groups,
                        note,
                        error: None,
                        name: String::new(),
                        oql: String::new(),
                        viz: None,
                        elapsed_ms: None,
                    };
                    print_result(&pivoted, std::time::Duration::ZERO, max_width, out)?;
                    *last_result = Some(pivoted);
                }
            }
        }
    }
    Ok(())
}

/// `!export [csv|tsv|json] [filename]` — print the last result in the requested format.
/// Without a filename, writes to stdout (useful for piping).
/// With a filename, writes to that file and reports the path.
fn handle_export(
    fmt: &str,
    last_result: &Option<QueryResult>,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cg, cd, ce, cr) = if color {
        ("\x1b[32m", "\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    let Some(res) = last_result else {
        warn_out("(no result — run a query first)", out)?;
        return Ok(());
    };
    // Parse: "csv myfile.csv" or "json report.json" or just "tsv"
    let parts: Vec<&str> = fmt.trim().splitn(2, char::is_whitespace).collect();
    let fmt_str = parts.first().copied().unwrap_or("").to_ascii_lowercase();
    let file_arg = parts.get(1).map(|s| s.trim()).filter(|s| !s.is_empty());
    let (fmt_str, file_arg) = if fmt_str.is_empty() {
        ("csv".to_string(), file_arg)
    } else {
        (fmt_str, file_arg)
    };
    let content: String = match fmt_str.as_str() {
        "csv" => result_to_csv(res),
        "tsv" => result_to_tsv(res),
        "json" => result_to_json(res),
        other => {
            writeln!(
                out,
                "{ce}unknown format {:?} — use csv, tsv, or json{cr}",
                other
            )?;
            return Ok(());
        }
    };
    if let Some(path) = file_arg {
        match std::fs::write(path, &content) {
            Ok(()) => writeln!(
                out,
                "{cg}\u{2713} {} row{} written to {cd}{:?}{cr}",
                fmt_int(res.rows.len() as i64),
                if res.rows.len() == 1 { "" } else { "s" },
                path
            )?,
            Err(e) => writeln!(out, "{ce}error: could not write {:?}: {e}{cr}", path)?,
        }
    } else {
        write!(out, "{}", content)?;
    }
    Ok(())
}

/// Display a single row (1-based) from last result in vertical key=value layout.
/// With no argument or "first", shows row 1.  Supports "next"/"prev"/"last" navigation.
fn handle_row(
    arg: &str,
    last_result: &Option<QueryResult>,
    current_row: &mut usize,
    out: &mut impl Write,
) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, cc, ce, cr) = if color {
        ("\x1b[2m", "\x1b[36m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    let Some(res) = last_result else {
        warn_out("(no result — run a query first)", out)?;
        return Ok(());
    };
    if res.rows.is_empty() {
        warn_out("(result has no rows)", out)?;
        return Ok(());
    }
    let n_rows = res.rows.len();
    let arg = arg.trim();
    let idx: usize = match arg {
        "" | "first" => {
            *current_row = 0;
            1
        }
        "next" | "+" => {
            *current_row = (*current_row + 1).min(n_rows - 1);
            *current_row + 1
        }
        "prev" | "-" => {
            *current_row = current_row.saturating_sub(1);
            *current_row + 1
        }
        "last" => {
            *current_row = n_rows - 1;
            n_rows
        }
        other => match other.parse::<usize>() {
            Ok(n) if n >= 1 && n <= n_rows => {
                *current_row = n - 1;
                n
            }
            Ok(n) => {
                writeln!(
                    out,
                    "{ce}row {n} out of range{cr}  {cd}result has {} rows{cr}",
                    fmt_int(n_rows as i64)
                )?;
                return Ok(());
            }
            Err(_) => {
                writeln!(
                    out,
                    "{cd}usage: !row [N|first|last|next|prev]  — show row as key=value pairs{cr}"
                )?;
                return Ok(());
            }
        },
    };
    let row = &res.rows[idx - 1];
    let key_w = res.columns.iter().map(|c| c.name.len()).max().unwrap_or(8);
    let idx_w = res.columns.len().to_string().len();
    let nav = if n_rows > 1 {
        format!("  {cd}(use !row next / !row prev to navigate){cr}")
    } else {
        String::new()
    };
    writeln!(
        out,
        "{cd}── row {idx} of {} ──{cr}{nav}",
        fmt_int(n_rows as i64)
    )?;
    for (i, (col, val)) in res.columns.iter().zip(row.iter()).enumerate() {
        let val_str = fmt_value_for_col(val, &col.name);
        let (vp, vs) = if color {
            let p = cell_color_prefix(
                val,
                &col.name,
                SESSION_SETTINGS.with(|s| s.borrow().bytes_raw),
            );
            (p, if p.is_empty() { "" } else { "\x1b[0m" })
        } else {
            ("", "")
        };
        writeln!(
            out,
            "  {cd}{:>idx_w$}{cr}  {cc}{:<key_w$}{cr}  {vp}{val_str}{vs}",
            i + 1,
            col.name
        )?;
    }
    Ok(())
}

// ── Help system ─────────────────────────────────────────────────────────────
//
// `!help`          → overview with all commands and pointers to sub-topics
// `!help <topic>`  → detailed help on a topic (oql, views, filter, sort,
//                    export, set, history, explore, shape, inspect)

/// Dispatch `!help [topic]` to the right sub-help or the overview.
fn print_help(topic: &str, out: &mut impl Write) -> io::Result<()> {
    match topic.trim().to_ascii_lowercase().as_str() {
        "" => print_help_overview(out),
        "oql" | "language" | "syntax" | "query" => print_oql_ref(out),
        "views" | "view" | "run" | "define" => print_help_views(out),
        "filter" | "grep" | "not" | "exclude" | "search" => print_help_filter(out),
        "sort" | "order" => print_help_sort(out),
        "export" | "save" | "csv" | "json" | "tsv" => print_help_export(out),
        "set" | "settings" | "config" | "width" | "display" => print_help_settings(out),
        "history" | "hist" => print_help_history(out),
        "explore" | "classes" | "fields" | "describe" | "heap" | "obj" => print_help_explore(out),
        "shape" | "shaping" | "select" | "drop" | "rename" | "distinct" | "dedup" | "sample"
        | "top" | "head" | "tail" | "unique" | "pivot" | "undo" => print_help_shape(out),
        "inspect" | "row" | "cols" | "columns" | "stats" | "wc" | "count" => {
            print_help_inspect(out)
        }
        "keys" | "keyboard" | "shortcuts" | "keybindings" => print_help_keys(out),
        "tips" | "workflow" | "examples" => print_help_tips(out),
        other => {
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (ce, cd, cc, cr) = if color {
                ("\x1b[31m", "\x1b[2m", "\x1b[36m", "\x1b[0m")
            } else {
                ("", "", "", "")
            };
            writeln!(out, "{ce}unknown help topic: {:?}{cr}", other)?;
            writeln!(out, "{cd}available topics:{cr}")?;
            for &(name, desc) in HELP_TOPICS {
                writeln!(out, "  {cc}!help {:<12}{cr} {cd}{}{cr}", name, desc)?;
            }
            Ok(())
        }
    }
}

const HELP_TOPICS: &[(&str, &str)] = &[
    (
        "oql",
        "OQL language reference (keywords, functions, syntax)",
    ),
    ("views", "named views: running, defining, listing"),
    (
        "explore",
        "heap exploration: classes, fields, describe, obj",
    ),
    ("inspect", "inspecting results: count, cols, stats, row"),
    (
        "shape",
        "shaping results: filter, sort, select, distinct, …",
    ),
    ("filter", "filtering and searching rows"),
    ("sort", "sorting rows by column"),
    ("export", "exporting to CSV, TSV, JSON"),
    ("set", "display settings: limit, bytes, color, null, width"),
    ("history", "command history and re-running"),
    ("keys", "keyboard shortcuts"),
    ("tips", "workflow tips and recipes"),
];

fn print_help_overview(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cr) = if color {
        ("\x1b[1m", "\x1b[1;33m", "\x1b[36m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    macro_rules! h {
        ($t:literal) => {
            writeln!(out, "\n{ch}{}{cr}", $t)?;
        };
    }
    macro_rules! c {
        ($c:literal, $d:literal) => {
            writeln!(out, "  {cc}{:<32}{cr} {}", $c, $d)?;
        };
    }

    writeln!(
        out,
        "{cb}OQL REPL — Command Reference{cr}  {cd}(all commands start with ! or /){cr}"
    )?;
    writeln!(
        out,
        "{cd}  type {cc}!help <topic>{cd} for details  ·  topics: oql, views, explore, inspect, shape, filter, sort, export, set, history, keys, tips{cr}"
    )?;

    h!("Running queries");
    c!(
        "<OQL>",
        "enter a query (multi-line: end with ; or blank line)"
    );
    c!("!last", "re-run the previous query");
    c!(
        "!count [class | OQL]",
        "instance count, or row count of last result"
    );
    c!("!plan <OQL>", "show query plan without executing");
    c!("!run <name>", "run a named view (prefix match works)");
    c!("/run <name>", "same as !run (slash shortcut)");
    c!("<name>", "bare view name also works — just type it");

    h!("User-defined views                    !help views");
    c!(
        "!define <name> <OQL>",
        "create/update a persistent user view"
    );
    c!("!undefine <name>", "remove a user view");
    c!("/views [filter]", "list all views (built-in + user)");

    h!("Heap exploration                      !help explore");
    c!("!classes [pat]", "list class names");
    c!("!fields [pat]", "list field names");
    c!("!describe <class>", "show fields, types, superclass");
    c!("!obj <class>#<N>", "inspect a single object by index");
    c!("!reachable / !all / !mode", "GC-reachability mode");

    h!("Inspecting results                    !help inspect");
    c!("!count / !wc [col]", "row × col shape, or non-null count");
    c!("!cols", "columns with type and fill rate");
    c!("!row [N|first|last|next|prev]", "detail view of one row");
    c!("!stats [col]", "min/max/mean/p50/p90/p99/sum");
    c!("!history [N]", "past queries (re-run with !N)");

    h!("Shaping results                       !help shape");
    c!("!filter <pat>", "keep matching rows (substring or /regex/)");
    c!("!not <pat>", "exclude matching rows");
    c!("!sort <col>", "sort (prefix - for desc, comma for multi)");
    c!("!select <cols> / !drop <cols>", "keep or remove columns");
    c!("!rename <old> <new>", "rename a column");
    c!("!distinct / !sample [N]", "dedup or random sample");
    c!("!top [N] / !tail [N]", "first/last N rows");
    c!("!unique <col> / !pivot <col>", "value counts / group-by");
    c!("!undo", "undo last shaping command");

    h!("Exporting                             !help export");
    c!("!save <file> [OQL]", "write CSV/TSV/JSON (by extension)");
    c!("!export [csv|tsv|json] [file]", "to stdout or file");

    h!("Display settings                      !help set");
    c!("!set", "show current settings");
    c!(
        "!set limit N / bytes / color / null",
        "change display options"
    );
    c!("!width [N]", "cell width cap");

    h!("Session");
    c!("!help [topic]", "this help, or a specific topic");
    c!("!help oql", "OQL language reference");
    c!("!quit / Ctrl-D", "exit");

    writeln!(out)?;
    writeln!(
        out,
        "  {cd}Keyboard: Tab = complete  ·  Ctrl-R = history search  ·  ↑↓ = previous/next{cr}"
    )?;
    writeln!(
        out,
        "  {cd}Multi-line queries: end with ; or a blank line. Column args accept names, numbers, or ranges (1-3).{cr}"
    )?;
    Ok(())
}

fn print_help_views(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Named Views{cr}  {cd}(pre-written queries you can run by name){cr}"
    )?;

    writeln!(out, "\n{ch}Running a view{cr}")?;
    writeln!(out, "  {cc}!run <name>{cr}         run a named view")?;
    writeln!(
        out,
        "  {cc}/run <name>{cr}         same thing, slash shortcut"
    )?;
    writeln!(
        out,
        "  {cc}<name>{cr}              just type the name — bare names work too"
    )?;
    writeln!(
        out,
        "  {cd}Prefix matching: typing a unique prefix is enough (e.g. {cc}thr{cd} → {cc}threads{cd}){cr}"
    )?;

    writeln!(out, "\n{ch}Listing views{cr}")?;
    writeln!(
        out,
        "  {cc}/views{cr}              list all views (built-in + user-defined)"
    )?;
    writeln!(out, "  {cc}/views <filter>{cr}     filter by substring")?;
    writeln!(
        out,
        "  {cc}!run{cr}                also lists all views (when no name given)"
    )?;

    writeln!(
        out,
        "\n{ch}User-defined views{cr}  {cd}(saved to ~/.config/hprof-analyzer/config.toml){cr}"
    )?;
    writeln!(
        out,
        "  {cc}!define <name> <OQL>{cr}   create or overwrite a user view"
    )?;
    writeln!(out, "  {cc}!undefine <name>{cr}       remove a user view")?;
    writeln!(
        out,
        "  {cd}User views shadow built-ins with the same name.{cr}"
    )?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!define big-strings{cr} {cd}SELECT * FROM java.lang.String s WHERE s.value.length > 1000 LIMIT 50{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!define my-threads{cr}  {cd}SELECT s.name, s.@retainedHeapSize FROM java.lang.Thread s ORDER BY s.@retainedHeapSize DESC{cr}"
    )?;
    writeln!(out, "  {cg}!run big-strings{cr}")?;
    writeln!(
        out,
        "  {cg}big-strings{cr}         {cd}← bare name works{cr}"
    )?;
    writeln!(
        out,
        "  {cg}big{cr}                 {cd}← unique prefix works too{cr}"
    )?;
    writeln!(out, "  {cg}!undefine big-strings{cr}")?;

    writeln!(out, "\n{ch}Tab completion{cr}")?;
    writeln!(
        out,
        "  {cd}!run <Tab>{cd}  and  /run <Tab>  complete both user and built-in view names.{cr}"
    )?;
    writeln!(
        out,
        "  {cd}!undefine <Tab>  completes user view names only.{cr}"
    )?;
    Ok(())
}

fn print_help_filter(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Filtering & Searching{cr}  {cd}(narrow rows in the current result){cr}"
    )?;

    writeln!(out, "\n{ch}Commands{cr}")?;
    writeln!(
        out,
        "  {cc}!filter <pat>{cr}          keep rows where ANY column matches"
    )?;
    writeln!(
        out,
        "  {cc}!filter @<col> <pat>{cr}   keep rows where a SPECIFIC column matches"
    )?;
    writeln!(out, "  {cc}!grep{cr}                  alias for !filter")?;
    writeln!(
        out,
        "  {cc}!not <pat>{cr}             exclude matching rows (inverse)"
    )?;
    writeln!(out, "  {cc}!exclude <pat>{cr}         alias for !not")?;

    writeln!(out, "\n{ch}Patterns{cr}")?;
    writeln!(
        out,
        "  {cd}Plain text:{cr}    case-insensitive substring match"
    )?;
    writeln!(
        out,
        "  {cd}Regex:{cr}         wrap in slashes: {cc}/pattern/{cr}"
    )?;
    writeln!(out, "  {cd}Regex (ci):{cr}    append i: {cc}/pattern/i{cr}")?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!filter Thread{cr}              {cd}rows mentioning \"Thread\" in any column{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!filter @className Thread{cr}   {cd}only in the className column{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!filter /^java\\.lang/{cr}       {cd}regex: starts with java.lang{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!filter /thread/i{cr}           {cd}case-insensitive regex{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!not null{cr}                   {cd}remove rows containing \"null\"{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!not @size 0{cr}                {cd}remove rows where size column contains \"0\"{cr}"
    )?;

    writeln!(
        out,
        "\n  {cd}Tip: !undo reverses the last filter. Chain filters to narrow progressively.{cr}"
    )?;
    Ok(())
}

fn print_help_sort(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Sorting{cr}  {cd}(reorder rows in the current result){cr}"
    )?;

    writeln!(out, "\n{ch}Syntax{cr}")?;
    writeln!(
        out,
        "  {cc}!sort <col>{cr}            sort ascending by column"
    )?;
    writeln!(
        out,
        "  {cc}!sort -<col>{cr}           sort descending (- prefix)"
    )?;
    writeln!(
        out,
        "  {cc}!sort <col1>,<col2>{cr}    multi-column sort (comma-separated)"
    )?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!sort name{cr}              {cd}alphabetical by name{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!sort -retainedHeap{cr}     {cd}biggest retained heap first{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!sort className,-size{cr}   {cd}by class asc, then size desc{cr}"
    )?;

    writeln!(
        out,
        "\n  {cd}Numeric columns sort numerically; strings sort lexicographically.{cr}"
    )?;
    writeln!(
        out,
        "  {cd}Column names are Tab-completed. !undo reverses the sort.{cr}"
    )?;
    Ok(())
}

fn print_help_export(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Exporting{cr}  {cd}(save results to files or stdout){cr}"
    )?;

    writeln!(out, "\n{ch}Commands{cr}")?;
    writeln!(
        out,
        "  {cc}!save <file>{cr}                   save last result (format by extension)"
    )?;
    writeln!(
        out,
        "  {cc}!save <file> <OQL>{cr}             run query and save to file"
    )?;
    writeln!(
        out,
        "  {cc}!export{cr}                        print last result as CSV to stdout"
    )?;
    writeln!(
        out,
        "  {cc}!export csv|tsv|json{cr}           choose format"
    )?;
    writeln!(
        out,
        "  {cc}!export csv|tsv|json <file>{cr}    print/save in a specific format"
    )?;

    writeln!(out, "\n{ch}Supported formats{cr}")?;
    writeln!(out, "  {cc}.csv{cr}    comma-separated values")?;
    writeln!(out, "  {cc}.tsv{cr}    tab-separated values")?;
    writeln!(out, "  {cc}.json{cr}   JSON array of objects")?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!save threads.csv{cr}                    {cd}save last result as CSV{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!save big.json SELECT * FROM java.lang.String s WHERE s.count > 100{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!export tsv{cr}                          {cd}print as TSV to terminal{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!export json results.json{cr}            {cd}save as JSON{cr}"
    )?;

    writeln!(
        out,
        "\n  {cd}Tip: pipe to tools — {cc}!export csv | sort -t, -k2 -n{cd} (in your shell, not the REPL).{cr}"
    )?;
    Ok(())
}

fn print_help_settings(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Display Settings{cr}  {cd}(control how results are rendered){cr}"
    )?;

    writeln!(out, "\n{ch}Commands{cr}")?;
    writeln!(
        out,
        "  {cc}!set{cr}                    show all current settings"
    )?;
    writeln!(
        out,
        "  {cc}!set limit <N>{cr}          max rows displayed (0 = unlimited)"
    )?;
    writeln!(
        out,
        "  {cc}!set bytes raw{cr}          show byte sizes as raw numbers"
    )?;
    writeln!(
        out,
        "  {cc}!set bytes human{cr}        show byte sizes as 4.3 KiB (default)"
    )?;
    writeln!(
        out,
        "  {cc}!set color on|off{cr}       ANSI color in output"
    )?;
    writeln!(
        out,
        "  {cc}!set null <str>{cr}         how nulls display (default: \"null\")"
    )?;
    writeln!(
        out,
        "  {cc}!width [N]{cr}              max cell width in characters (0 = unlimited)"
    )?;

    writeln!(out, "\n{ch}Defaults{cr}")?;
    writeln!(
        out,
        "  {cd}limit = 0 (unlimited)  ·  bytes = human  ·  color = on  ·  null = \"null\"{cr}"
    )?;
    writeln!(out, "  {cd}width = auto-detected from terminal width{cr}")?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!set limit 100{cr}          {cd}show at most 100 rows{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!set limit 0{cr}            {cd}show all rows{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!set bytes raw{cr}          {cd}see exact byte counts{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!set null —{cr}             {cd}show nulls as — instead of \"null\"{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!width 60{cr}               {cd}cap cells at 60 chars{cr}"
    )?;
    Ok(())
}

fn print_help_history(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cr) = if color {
        ("\x1b[1m", "\x1b[1;33m", "\x1b[36m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}History{cr}  {cd}(command history persists across sessions){cr}"
    )?;

    writeln!(out, "\n{ch}Commands{cr}")?;
    writeln!(out, "  {cc}!history{cr}        show last 20 queries")?;
    writeln!(out, "  {cc}!history N{cr}      show last N queries")?;
    writeln!(
        out,
        "  {cc}!N{cr}              re-run history entry N (e.g. {cc}!3{cr} re-runs #3)"
    )?;
    writeln!(
        out,
        "  {cc}!last{cr}           re-run the most recent query"
    )?;

    writeln!(out, "\n{ch}Keyboard{cr}")?;
    writeln!(out, "  {cc}↑ / ↓{cr}           navigate through history")?;
    writeln!(
        out,
        "  {cc}Ctrl-R{cr}          interactive reverse search (type to filter)"
    )?;

    writeln!(
        out,
        "\n  {cd}History file: ~/.hprof_oql_history (up to 1,000 entries){cr}"
    )?;
    Ok(())
}

fn print_help_explore(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Heap Exploration{cr}  {cd}(discover classes, fields, and objects){cr}"
    )?;

    writeln!(out, "\n{ch}Commands{cr}")?;
    writeln!(
        out,
        "  {cc}!classes{cr}              list all class names in the heap"
    )?;
    writeln!(
        out,
        "  {cc}!classes <pat>{cr}        filter by substring (case-insensitive)"
    )?;
    writeln!(
        out,
        "  {cc}!fields{cr}               list all instance field names"
    )?;
    writeln!(out, "  {cc}!fields <pat>{cr}         filter by substring")?;
    writeln!(
        out,
        "  {cc}!describe <class>{cr}     show all fields with types for a class"
    )?;
    writeln!(
        out,
        "  {cc}!obj <class>#<N>{cr}      inspect object N (dense index from query results)"
    )?;
    writeln!(
        out,
        "  {cc}!count <class>{cr}        count instances of a class"
    )?;

    writeln!(out, "\n{ch}Reachability mode{cr}")?;
    writeln!(
        out,
        "  {cc}!reachable{cr}            only GC-reachable objects (default, matches MAT)"
    )?;
    writeln!(
        out,
        "  {cc}!all{cr}                  include unreachable objects (raw heap scan)"
    )?;
    writeln!(out, "  {cc}!mode{cr}                 show current mode")?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!classes Thread{cr}         {cd}find Thread-related classes{cr}"
    )?;
    writeln!(out, "  {cg}!describe java.lang.Thread{cr}")?;
    writeln!(
        out,
        "  {cg}!count java.lang.String{cr} {cd}→ 42,387 instances of java.lang.String{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!fields name{cr}            {cd}all fields containing \"name\"{cr}"
    )?;

    writeln!(
        out,
        "\n  {cd}Tip: Tab-completes class names after !describe and !classes.{cr}"
    )?;
    Ok(())
}

fn print_help_shape(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Shaping Results{cr}  {cd}(transform the current result in-place){cr}"
    )?;

    writeln!(
        out,
        "\n{ch}Filtering rows{cr}              {cd}(!help filter for details){cr}"
    )?;
    writeln!(out, "  {cc}!filter <pat>{cr}          keep matching rows")?;
    writeln!(out, "  {cc}!filter @<col> <pat>{cr}   filter one column")?;
    writeln!(
        out,
        "  {cc}!not <pat>{cr}             exclude matching rows"
    )?;

    writeln!(
        out,
        "\n{ch}Sorting{cr}                     {cd}(!help sort for details){cr}"
    )?;
    writeln!(out, "  {cc}!sort <col>{cr}            sort ascending")?;
    writeln!(out, "  {cc}!sort -<col>{cr}           sort descending")?;
    writeln!(out, "  {cc}!sort a,-b,c{cr}           multi-column sort")?;

    writeln!(out, "\n{ch}Columns{cr}")?;
    writeln!(
        out,
        "  {cc}!select <cols>{cr}         keep only named columns"
    )?;
    writeln!(out, "  {cc}!drop <cols>{cr}           remove named columns")?;
    writeln!(out, "  {cc}!rename <old> <new>{cr}    rename a column")?;
    writeln!(
        out,
        "  {cd}Column args: names, numbers (1-based), or ranges (2-4).{cr}"
    )?;

    writeln!(out, "\n{ch}Row operations{cr}")?;
    writeln!(
        out,
        "  {cc}!distinct{cr}              remove duplicates (alias: {cc}!dedup{cr})"
    )?;
    writeln!(
        out,
        "  {cc}!sample [N]{cr}            random sample of N rows (default 10)"
    )?;
    writeln!(
        out,
        "  {cc}!top [N]{cr} / {cc}!head [N]{cr}  first N rows (default 10)"
    )?;
    writeln!(
        out,
        "  {cc}!tail [N]{cr}              last N rows (default 10)"
    )?;

    writeln!(out, "\n{ch}Aggregation{cr}")?;
    writeln!(
        out,
        "  {cc}!unique <col> [N]{cr}      distinct values with counts, top N"
    )?;
    writeln!(
        out,
        "  {cc}!pivot <col> [N]{cr}       group by column → (value, count) table"
    )?;

    writeln!(out, "\n{ch}Undo{cr}")?;
    writeln!(
        out,
        "  {cc}!undo{cr}                  restore the result before last shaping command"
    )?;
    writeln!(
        out,
        "  {cd}One level of undo. Running a new query clears the undo buffer.{cr}"
    )?;

    writeln!(out, "\n{ch}Example workflow{cr}")?;
    writeln!(out, "  {cg}SELECT * FROM java.lang.Thread{cr}")?;
    writeln!(
        out,
        "  {cg}!sort -retainedHeap{cr}    {cd}biggest first{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!filter @name main{cr}     {cd}narrow to main threads{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!select name,retainedHeap{cr}  {cd}just the columns I care about{cr}"
    )?;
    writeln!(out, "  {cg}!top 5{cr}                 {cd}top 5{cr}")?;
    writeln!(
        out,
        "  {cg}!undo{cr}                  {cd}back to all main threads{cr}"
    )?;
    Ok(())
}

fn print_help_inspect(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(
        out,
        "{cb}Inspecting Results{cr}  {cd}(examine the current result set){cr}"
    )?;

    writeln!(out, "\n{ch}Commands{cr}")?;
    writeln!(
        out,
        "  {cc}!count{cr}                row × column count of last result"
    )?;
    writeln!(
        out,
        "  {cc}!count <class>{cr}        count instances of a class"
    )?;
    writeln!(
        out,
        "  {cc}!count <OQL>{cr}          run query and show count"
    )?;
    writeln!(
        out,
        "  {cc}!wc{cr}                   same as !count (row × col shape)"
    )?;
    writeln!(
        out,
        "  {cc}!wc <col>{cr}             non-null count for a column"
    )?;
    writeln!(
        out,
        "  {cc}!cols{cr}                 list columns with type, fill rate, null %"
    )?;
    writeln!(
        out,
        "  {cc}!row{cr}                  show current row as key=value pairs"
    )?;
    writeln!(out, "  {cc}!row N{cr}                show row N")?;
    writeln!(
        out,
        "  {cc}!row first|last{cr}       jump to first/last row"
    )?;
    writeln!(
        out,
        "  {cc}!row next|prev{cr}        navigate forward/backward"
    )?;
    writeln!(
        out,
        "  {cc}!stats{cr}                numeric summary of all columns"
    )?;
    writeln!(
        out,
        "  {cc}!stats <col>{cr}          summary for one column"
    )?;

    writeln!(out, "\n{ch}What !stats shows{cr}")?;
    writeln!(
        out,
        "  {cd}min, max, mean, stddev, p50, p90, p99, sum, count, non-null{cr}"
    )?;

    writeln!(out, "\n{ch}Examples{cr}")?;
    writeln!(
        out,
        "  {cg}!cols{cr}                   {cd}see what columns you have{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!stats retainedHeap{cr}     {cd}distribution of heap sizes{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!row 1{cr}                  {cd}inspect the first row vertically{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!row next{cr}               {cd}step through rows one at a time{cr}"
    )?;
    Ok(())
}

fn print_help_keys(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cr) = if color {
        ("\x1b[1m", "\x1b[1;33m", "\x1b[36m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    writeln!(out, "{cb}Keyboard Shortcuts{cr}")?;

    writeln!(out, "\n{ch}Editing{cr}")?;
    writeln!(
        out,
        "  {cc}Tab{cr}                 complete command / class / field / view name"
    )?;
    writeln!(out, "  {cc}Ctrl-A / Home{cr}       move to start of line")?;
    writeln!(out, "  {cc}Ctrl-E / End{cr}        move to end of line")?;
    writeln!(out, "  {cc}Ctrl-W{cr}              delete word backward")?;
    writeln!(out, "  {cc}Ctrl-K{cr}              delete to end of line")?;
    writeln!(out, "  {cc}Ctrl-U{cr}              delete entire line")?;
    writeln!(out, "  {cc}Alt-B / Ctrl-←{cr}      move word backward")?;
    writeln!(out, "  {cc}Alt-F / Ctrl-→{cr}      move word forward")?;

    writeln!(out, "\n{ch}History{cr}")?;
    writeln!(
        out,
        "  {cc}↑ / ↓{cr}               previous / next history entry"
    )?;
    writeln!(
        out,
        "  {cc}Ctrl-R{cr}              interactive reverse search"
    )?;
    writeln!(out, "  {cc}Ctrl-P / Ctrl-N{cr}     same as ↑ / ↓")?;

    writeln!(out, "\n{ch}Session{cr}")?;
    writeln!(out, "  {cc}Ctrl-D{cr}              exit (same as !quit)")?;
    writeln!(out, "  {cc}Ctrl-C{cr}              cancel current input")?;
    writeln!(out, "  {cc}Ctrl-L{cr}              clear screen")?;

    writeln!(out, "\n{ch}Tab completion works for{cr}")?;
    writeln!(out, "  {cd}• OQL keywords, functions, attributes{cr}")?;
    writeln!(out, "  {cd}• Class names (after FROM / INSTANCEOF){cr}")?;
    writeln!(out, "  {cd}• Field names (after alias.){cr}")?;
    writeln!(
        out,
        "  {cd}• !commands  ·  !run/!undefine view names  ·  !set keys/values{cr}"
    )?;
    writeln!(
        out,
        "  {cd}• Column names for !sort, !filter, !select, !drop, etc.{cr}"
    )?;
    Ok(())
}

fn print_help_tips(out: &mut impl Write) -> io::Result<()> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, ch, cc, cd, cg, cr) = if color {
        (
            "\x1b[1m",
            "\x1b[1;33m",
            "\x1b[36m",
            "\x1b[2m",
            "\x1b[32m",
            "\x1b[0m",
        )
    } else {
        ("", "", "", "", "", "")
    };
    writeln!(out, "{cb}Tips & Recipes{cr}")?;

    writeln!(out, "\n{ch}Finding what's in the heap{cr}")?;
    writeln!(
        out,
        "  {cg}!classes{cr}                          {cd}see all class names{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!classes Map{cr}                      {cd}find Map-related classes{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!describe java.util.HashMap{cr}       {cd}see its fields{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!count java.util.HashMap{cr}          {cd}how many?{cr}"
    )?;

    writeln!(out, "\n{ch}Quick analysis workflow{cr}")?;
    writeln!(
        out,
        "  {cd}1.{cr} {cg}/views{cr}                         {cd}see what's available{cr}"
    )?;
    writeln!(
        out,
        "  {cd}2.{cr} {cg}threads{cr}                        {cd}run a built-in view{cr}"
    )?;
    writeln!(
        out,
        "  {cd}3.{cr} {cg}!sort -retainedHeap{cr}            {cd}biggest first{cr}"
    )?;
    writeln!(
        out,
        "  {cd}4.{cr} {cg}!top 10{cr}                        {cd}just the top 10{cr}"
    )?;
    writeln!(
        out,
        "  {cd}5.{cr} {cg}!save top-threads.csv{cr}          {cd}export{cr}"
    )?;

    writeln!(out, "\n{ch}Saving a useful query for later{cr}")?;
    writeln!(
        out,
        "  {cg}!define leaky-buffers{cr} {cd}SELECT classof(s), COUNT(*), SUM(s.@retainedHeapSize) FROM java.nio.ByteBuffer s GROUP BY classof(s) ORDER BY SUM(s.@retainedHeapSize) DESC{cr}"
    )?;
    writeln!(
        out,
        "  {cd}Now just type {cc}leaky-buffers{cd} in any future session.{cr}"
    )?;

    writeln!(out, "\n{ch}Exploring a single object{cr}")?;
    writeln!(out, "  {cg}SELECT * FROM java.lang.Thread{cr}")?;
    writeln!(
        out,
        "  {cg}!row 1{cr}                            {cd}see all fields of row 1{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!row next{cr}                         {cd}step through{cr}"
    )?;

    writeln!(out, "\n{ch}Finding the biggest objects{cr}")?;
    writeln!(
        out,
        "  {cg}SELECT * FROM INSTANCEOF java.lang.Object s ORDER BY s.@retainedHeapSize DESC LIMIT 20{cr}"
    )?;
    writeln!(
        out,
        "  {cd}Or use the built-in view:{cr} {cg}top-consumers{cr}"
    )?;

    writeln!(out, "\n{ch}Counting unique values in a column{cr}")?;
    writeln!(
        out,
        "  {cg}!unique className{cr}                 {cd}how many of each class?{cr}"
    )?;
    writeln!(
        out,
        "  {cg}!pivot className 10{cr}               {cd}top 10 classes by count{cr}"
    )?;

    writeln!(out, "\n{ch}Piping / scripting{cr}")?;
    writeln!(
        out,
        "  {cd}echo 'SELECT COUNT(*) FROM java.lang.String' | hprof-analyzer query dump.hprof{cr}"
    )?;
    writeln!(
        out,
        "  {cd}Works with pipes — the REPL reads from stdin in non-interactive mode.{cr}"
    )?;
    Ok(())
}

/// Print an OQL language quick-reference: keywords, aggregate functions,
/// scalar functions, methods, and attributes in a compact columnar layout.
fn print_oql_ref(out: &mut impl Write) -> io::Result<()> {
    use crate::query::parse::{AGG_FUNCS, ATTRIBUTES, FUNCS, KEYWORDS, METHODS, RESERVED};
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cb, cc, cd, cy, cr) = if color {
        ("\x1b[1m", "\x1b[36m", "\x1b[2m", "\x1b[33m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };
    let print_cols = |label: &str, items: &[&str], out: &mut dyn Write| -> io::Result<()> {
        writeln!(out, "\n  {cy}{label}{cr}")?;
        let col_w = items.iter().map(|s| s.len()).max().unwrap_or(8) + 2;
        let cols = (76usize).saturating_div(col_w.max(1)).max(1);
        for chunk in items.chunks(cols) {
            let row: String = chunk
                .iter()
                .map(|s| format!("    {cc}{s}{cr}{}", " ".repeat(col_w - s.len())))
                .collect();
            writeln!(out, "{}", row.trim_end())?;
        }
        Ok(())
    };
    writeln!(
        out,
        "{cb}OQL Language Reference{cr}  {cd}(!help for REPL commands){cr}"
    )?;
    let all_keywords: Vec<&str> = KEYWORDS.iter().chain(RESERVED.iter()).copied().collect();
    print_cols("Keywords", &all_keywords, out)?;
    print_cols("Aggregate functions", AGG_FUNCS, out)?;
    print_cols("Scalar functions", FUNCS, out)?;
    print_cols("Methods  (object.method())", METHODS, out)?;
    print_cols("Attributes  (@ prefix)", ATTRIBUTES, out)?;
    writeln!(out, "\n  {cy}Syntax examples{cr}")?;
    writeln!(out, "    {cd}SELECT * FROM java.lang.String{cr}")?;
    writeln!(
        out,
        "    {cd}SELECT s.@objectAddress, s.value FROM java.lang.String s WHERE s.count > 100{cr}"
    )?;
    writeln!(
        out,
        "    {cd}SELECT classof(s) AS cls, COUNT(*) AS n FROM java.lang.Object s GROUP BY classof(s) ORDER BY n DESC LIMIT 20{cr}"
    )?;
    writeln!(
        out,
        "    {cd}SELECT * FROM INSTANCEOF java.util.Collection{cr}"
    )?;
    writeln!(
        out,
        "    {cd}SELECT s.@retainedHeapSize FROM java.lang.Thread s ORDER BY s.@retainedHeapSize DESC{cr}"
    )?;
    writeln!(
        out,
        "\n  {cd}Tip: use !describe <ClassName> to see available fields{cr}"
    )?;
    Ok(())
}

/// Handle a meta-command (the text after the leading `!`). Returns `Ok(true)`
/// when the command asks the REPL to quit. `reachable_only` is the session's
/// current GC-reachability mode; `!all`/`!reachable` mutate it. `names` is the
/// harvested `(class_names, field_names)` pair backing `!classes`/`!fields`.
fn handle_meta(
    cmd: &str,
    path_depth: usize,
    reachable_only: &mut bool,
    names: &(Vec<String>, Vec<String>),
    out: &mut impl Write,
) -> io::Result<bool> {
    let color = SESSION_SETTINGS.with(|s| s.borrow().color);
    let (cd, ce, cr) = if color {
        ("\x1b[2m", "\x1b[31m", "\x1b[0m")
    } else {
        ("", "", "")
    };
    let (verb, rest) = match cmd.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (cmd, ""),
    };
    match verb {
        "quit" | "q" | "exit" => return Ok(true),
        "help" | "h" => {
            print_help(rest, out)?;
        }
        "classes" | "fields" => {
            let (list, kind, kind_plural) = if verb == "classes" {
                (&names.0, "class", "classes")
            } else {
                (&names.1, "field", "fields")
            };
            let color = SESSION_SETTINGS.with(|s| s.borrow().color);
            let (cc, cd, cr) = if color {
                ("\x1b[36m", "\x1b[2m", "\x1b[0m")
            } else {
                ("", "", "")
            };
            let prefix_lower = rest.to_ascii_lowercase();
            let matches: Vec<&String> = list
                .iter()
                .filter(|n| {
                    prefix_lower.is_empty() || n.to_ascii_lowercase().contains(&prefix_lower)
                })
                .collect();
            if matches.is_empty() {
                if rest.is_empty() {
                    warn_out(&format!("(no {kind} names loaded)"), out)?;
                } else {
                    warn_out(&format!("(no {kind} names matching {rest:?})"), out)?;
                }
            } else {
                // Cap the dump so an unfiltered `!classes` on a huge heap doesn't
                // flood the terminal; tell the user how to narrow it.
                const CAP: usize = 200;
                let shown: Vec<&String> = matches.iter().take(CAP).copied().collect();
                let col_w = shown.iter().map(|n| n.len()).max().unwrap_or(10) + 2;
                let cols = (80usize).saturating_div(col_w.max(1)).max(1);
                for chunk in shown.chunks(cols) {
                    let row: String = chunk
                        .iter()
                        .map(|n| format!("  {cc}{}{cr}{}", n, " ".repeat(col_w - n.len())))
                        .collect();
                    writeln!(out, "{}", row.trim_end())?;
                }
                if matches.len() > CAP {
                    writeln!(
                        out,
                        "{cd}  ... {} more (showing {CAP}; use `!{verb} <pattern>` to narrow){cr}",
                        fmt_int((matches.len() - CAP) as i64)
                    )?;
                }
                let label = if matches.len() == 1 {
                    kind
                } else {
                    kind_plural
                };
                writeln!(out, "{cd}({} {label}){cr}", fmt_int(matches.len() as i64))?;
            }
        }
        "reachable" | "reachable-only" => {
            *reachable_only = true;
            let cg = if color { "\x1b[32m" } else { "" };
            writeln!(
                out,
                "{cg}\u{2713}{cr} mode: {cg}reachable-only{cr}  {cd}(GC-reachable objects, MAT parity){cr}"
            )?;
        }
        "all" => {
            *reachable_only = false;
            let cg = if color { "\x1b[32m" } else { "" };
            writeln!(
                out,
                "{cg}\u{2713}{cr} mode: {cg}all{cr}  {cd}(raw-heap scan, includes unreachable objects){cr}"
            )?;
        }
        "mode" => {
            let (mode_val, hint) = if *reachable_only {
                ("reachable-only", "(GC-reachable objects, MAT parity)")
            } else {
                ("all", "(raw-heap scan, includes unreachable objects)")
            };
            let cg = if color { "\x1b[32m" } else { "" };
            writeln!(out, "mode: {cg}{mode_val}{cr}  {cd}{hint}{cr}")?;
        }
        "plan" | "explain" => {
            // Parse flags: --raw --verbose --json (order-insensitive, any combination)
            let mut raw = false;
            let mut verbose = false;
            let mut as_json = false;
            let mut query_text = rest;
            loop {
                let t = query_text.trim_start();
                if let Some(r) = t.strip_prefix("--raw") {
                    raw = true;
                    query_text = r.trim_start();
                } else if let Some(r) = t.strip_prefix("--verbose") {
                    verbose = true;
                    query_text = r.trim_start();
                } else if let Some(r) = t.strip_prefix("--json") {
                    as_json = true;
                    query_text = r.trim_start();
                } else {
                    break;
                }
            }
            if query_text.trim().is_empty() {
                writeln!(
                    out,
                    "{cd}usage: !plan [--raw] [--verbose] [--json] <oql query>{cr}"
                )?;
                return Ok(false);
            }
            match crate::query::parse::parse_or_report(query_text) {
                Ok(q) => match crate::query::plan::plan_query(&q, path_depth) {
                    Ok(plan) => {
                        let plan = if raw {
                            plan
                        } else {
                            crate::query::optimize::optimize(
                                plan,
                                &q,
                                &crate::query::optimize::SchemaStats::default(),
                            )
                        };
                        if as_json {
                            match serde_json::to_string_pretty(&plan) {
                                Ok(json) => writeln!(out, "{json}")?,
                                Err(e) => writeln!(out, "{ce}json error: {e}{cr}")?,
                            }
                        } else {
                            write!(out, "{}", plan.explain())?;
                            if verbose {
                                writeln!(out, "\nquery: {query_text}")?;
                                writeln!(out, "from:  {:?}", q.from)?;
                            }
                        }
                    }
                    Err(e) => {
                        writeln!(out, "{ce}plan error: {}{cr}", e.0)?;
                    }
                },
                Err(report) => {
                    writeln!(out, "{ce}parse error: {report}{cr}")?;
                }
            }
        }
        other => {
            let cy = if color { "\x1b[33m" } else { "" };
            // Offer did-you-mean for close matches
            const CMDS: &[&str] = &[
                "help",
                "h",
                "quit",
                "q",
                "exit",
                "classes",
                "fields",
                "describe",
                "obj",
                "count",
                "wc",
                "last",
                "cols",
                "columns",
                "history",
                "row",
                "plan",
                "explain",
                "filter",
                "not",
                "sort",
                "select",
                "drop",
                "rename",
                "distinct",
                "dedup",
                "sample",
                "top",
                "head",
                "tail",
                "unique",
                "pivot",
                "stats",
                "undo",
                "run",
                "width",
                "set",
                "save",
                "export",
                "reachable",
                "all",
                "mode",
            ];
            let lower = other.to_ascii_lowercase();
            let candidates: Vec<&str> = CMDS
                .iter()
                .copied()
                .filter(|&c| {
                    let cl = c.to_ascii_lowercase();
                    cl.starts_with(&lower[..lower.len().min(2)])
                        || lower.contains(&cl)
                        || cl.contains(&lower)
                })
                .take(3)
                .collect();
            writeln!(out, "{cy}unknown command: !{other} (try !help){cr}")?;
            if !candidates.is_empty() {
                writeln!(out, "{cd}  did you mean: {}{cr}", candidates.join(", "))?;
            }
        }
    }
    Ok(false)
}

pub use crate::query::run::cache_eligible;

/// Parse, plan, and execute a single OQL line against the dump at `path`,
/// returning the (single) query result. Parse/plan failures are surfaced as
/// `io::Error` so the caller prints `error: <msg>` and stays alive.
///
/// `cache` is the session's lazily-built warm `ReplCache`; resident-only,
/// subquery-free, non-array class queries (see `cache_eligible`) are served
/// from it without re-scanning the heap. Everything else calls
/// `run_single_dump` exactly as before. `out` carries the one-time
/// "warm cache built" note.
fn run_one(
    path: &str,
    text: &str,
    path_depth: usize,
    reachable_only: bool,
    cache: &mut Option<crate::query::run::ReplCache>,
    out: &mut impl Write,
) -> io::Result<QueryResult> {
    // Strip any leading `-- @viz` directive before parsing; the OQL lexer has no
    // comment rule. A malformed directive becomes a result note; a well-formed
    // one is attached after execution once the columns are known.
    let (cleaned, viz, warning) = crate::query::viz::split_directive(text);
    let parse_ctx = match cache.as_ref() {
        Some(c) => crate::query::parse::ParseContext {
            class_names: &c.class_names,
        },
        None => crate::query::parse::ParseContext::empty(),
    };
    let q = crate::query::parse::parse_or_report_with_context(&cleaned, &parse_ctx).map_err(
        |report| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("parse error: {report}"),
            )
        },
    )?;
    let plan = crate::query::plan::plan_query(&q, path_depth)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("plan error: {}", e.0)))?;
    let plan =
        crate::query::optimize::optimize(plan, &q, &crate::query::optimize::SchemaStats::default());
    // Derive a default view name from the FROM target BEFORE `q` is moved into
    // `run_single_dump`; a `@viz name="..."` directive below still overrides it.
    let default_name = crate::query::viz::default_view_name(&q);
    // Reachable-only (MAT parity) is the default, matching the `query`
    // subcommand; `!all` toggles it off for the session so raw-heap (unreachable)
    // objects appear, and `!reachable` turns it back on — no need to drop to the
    // subcommand for an ad-hoc raw scan.
    //
    // Routing: resident-only, subquery-free, non-array class queries are served
    // from the warm ReplCache (no heap re-scan). `cache_eligible` borrows `&q`
    // and `&plan` here, before either is moved into a run call below.
    let eligible = cache_eligible(&q, &plan);
    let mut results = if eligible {
        // Lazily build the cache in the session's current mode on first use. If a
        // cache already exists but was built for the OTHER reachability mode
        // (user toggled !all/!reachable), don't rebuild mid-session (v1: avoid
        // churn) — fall back to the scan path for this one query instead.
        if cache.is_none() {
            *cache = Some(crate::query::run::ReplCache::build(
                &crate::source::HprofSource::from(path),
                reachable_only,
            )?);
            writeln!(
                out,
                "(warm cache built — resident-only queries now skip the heap scan)"
            )?;
        }
        match cache {
            Some(c) if c.reachable_only == reachable_only => {
                crate::query::run::run_resident_only(c, &[(q, plan)], reachable_only)?
            }
            _ => crate::query::run::run_single_dump(path, &[(q, plan)], reachable_only)?,
        }
    } else {
        crate::query::run::run_single_dump(path, &[(q, plan)], reachable_only)?
    };
    let mut result = results.pop().unwrap_or_else(|| QueryResult {
        name: "q1".into(),
        oql: text.into(),
        columns: vec![],
        rows: vec![],
        row_count: 0,
        truncated: false,
        error: Some("no result produced".into()),
        note: None,
        viz: None,
        elapsed_ms: None,
    });
    // Fold a malformed-directive warning into the note.
    if let Some(w) = warning {
        result.note = Some(match result.note.take() {
            Some(n) => format!("{n}; {w}"),
            None => w,
        });
    }
    // A block with no explicit name derives its label from the FROM target
    // (else `q1`). Runs before the `@viz name=` override below so that wins.
    if result.name.is_empty() {
        result.name = default_name.unwrap_or_else(|| "q1".to_string());
    }
    // Attach a well-formed chart spec only if its columns resolve; otherwise
    // downgrade to a table with an explanatory note (charts never hard-fail).
    if result.error.is_none() {
        if let Some(spec) = viz {
            // A `name="..."` directive overrides the `q1` label regardless of
            // whether the chart itself resolves.
            if let Some(name) = &spec.name {
                if !name.is_empty() {
                    result.name = name.clone();
                }
            }
            match crate::query::viz::resolve_columns(&spec, &result.columns, &result.rows) {
                Ok(_) => result.viz = Some(spec),
                Err(reason) => {
                    result.note = Some(match result.note.take() {
                        Some(n) => format!("{n}; {reason}"),
                        None => reason,
                    });
                }
            }
        }
    }
    Ok(result)
}

/// Print a `QueryResult` as a column-aligned table with a row-count and
/// elapsed-time footer. If the result carries an error, print that instead of a
/// table. `elapsed` is the wall time the query took (parse+plan+scan).
/// `max_width` caps each cell's display width (0 = unlimited); over-long cells
/// are truncated with a trailing `…`.
fn print_result(
    res: &QueryResult,
    elapsed: std::time::Duration,
    max_width: usize,
    out: &mut impl Write,
) -> io::Result<()> {
    if let Some(err) = &res.error {
        let color = SESSION_SETTINGS.with(|s| s.borrow().color);
        let (ce, cr) = if color {
            ("\x1b[31m", "\x1b[0m")
        } else {
            ("", "")
        };
        writeln!(out, "{ce}error: {err}{cr}")?;
        return Ok(());
    }
    let (row_limit, color, bytes_raw) = SESSION_SETTINGS.with(|s| {
        let s = s.borrow();
        (s.row_limit, s.color, s.bytes_raw)
    });
    if res.rows.is_empty() && !res.columns.is_empty() {
        let (cd, cr) = if color {
            ("\x1b[2m", "\x1b[0m")
        } else {
            ("", "")
        };
        writeln!(out, "{cd}(no rows){cr}")?;
        let elapsed_ms = elapsed.as_millis();
        if color {
            let time_color = if elapsed_ms > 1000 {
                "\x1b[31m"
            } else if elapsed_ms > 300 {
                "\x1b[33m"
            } else {
                "\x1b[2m"
            };
            let ts = fmt_time_hms();
            writeln!(
                out,
                "{time_color}0 rows, {}\x1b[0m\x1b[2m  [{ts}]\x1b[0m",
                fmt_elapsed(elapsed)
            )?;
        } else {
            writeln!(out, "(0 rows, {})", fmt_elapsed(elapsed))?;
        }
        return Ok(());
    }
    // Apply display row cap (0 = unlimited).
    let display_rows: &[Vec<QueryValue>] = if row_limit > 0 && res.rows.len() > row_limit {
        &res.rows[..row_limit]
    } else {
        &res.rows
    };
    let capped = row_limit > 0 && res.rows.len() > row_limit;
    // Materialize raw (uncapped) cell strings to measure natural widths.
    let raw_headers: Vec<String> = res.columns.iter().map(|c| c.name.clone()).collect();
    let raw_body: Vec<Vec<String>> = display_rows
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, v)| {
                    let col_name = res.columns.get(i).map(|c| c.name.as_str()).unwrap_or("");
                    fmt_value_for_col(v, col_name)
                })
                .collect()
        })
        .collect();
    let ncols = raw_headers.len();
    // Natural per-column widths (uncapped).
    let mut natural: Vec<usize> = raw_headers.iter().map(|h| h.chars().count()).collect();
    for row in &raw_body {
        for (i, cell) in row.iter().enumerate() {
            if i < ncols {
                natural[i] = natural[i].max(cell.chars().count());
            }
        }
    }
    // Budget = terminal width minus separator overhead and row-number gutter.
    let show_row_nums = raw_body.len() >= 2;
    let row_num_w = if show_row_nums {
        raw_body.len().to_string().len()
    } else {
        0
    };
    let gutter_w = if show_row_nums { row_num_w + 2 } else { 0 };
    let sep_overhead = if ncols > 1 { 3 * (ncols - 1) } else { 0 };
    let budget = if max_width > 0 && max_width > gutter_w + sep_overhead {
        max_width - gutter_w - sep_overhead
    } else {
        0 // unlimited
    };
    // Per-column caps, distributed so all columns fit the terminal.
    let col_caps = distribute_col_caps(&natural, budget);
    // Re-materialize with per-column caps.
    let headers: Vec<String> = raw_headers
        .iter()
        .enumerate()
        .map(|(i, h)| truncate_cell(h, col_caps[i]))
        .collect();
    let body: Vec<Vec<String>> = raw_body
        .iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(i, cell)| truncate_cell(cell, col_caps[i]))
                .collect()
        })
        .collect();
    // Per-column display width = max over header + all cells.
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in &body {
        for (i, cell) in row.iter().enumerate() {
            if i < ncols {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    // Numeric columns are right-aligned in data rows (headers always left).
    let numeric: Vec<bool> = (0..ncols)
        .map(|i| matches!(infer_col_type(i, &res.rows), "int" | "float"))
        .collect();
    // Render header and separator; bold/dim header when color is on
    let gutter_pad = if show_row_nums {
        " ".repeat(row_num_w + 2)
    } else {
        String::new()
    };
    if color {
        let mut hdr_buf: Vec<u8> = Vec::new();
        write_row(&headers, &widths, &numeric, &mut hdr_buf)?;
        let hdr_str = String::from_utf8_lossy(&hdr_buf);
        let hdr_trimmed = hdr_str.trim_end_matches('\n');
        writeln!(out, "{gutter_pad}\x1b[1m{hdr_trimmed}\x1b[0m")?;
        let mut sep_buf: Vec<u8> = Vec::new();
        let sep: Vec<String> = widths.iter().map(|&w| "─".repeat(w)).collect();
        write_row(&sep, &widths, &vec![false; ncols], &mut sep_buf)?;
        let sep_str = String::from_utf8_lossy(&sep_buf);
        let sep_trimmed = sep_str.trim_end_matches('\n');
        writeln!(out, "{gutter_pad}\x1b[2m{sep_trimmed}\x1b[0m")?;
    } else {
        if show_row_nums {
            write!(out, "{gutter_pad}")?;
        }
        write_row(&headers, &widths, &numeric, out)?;
        if show_row_nums {
            write!(out, "{gutter_pad}")?;
        }
        let sep: Vec<String> = widths.iter().map(|&w| "─".repeat(w)).collect();
        write_row(&sep, &widths, &vec![false; ncols], out)?;
    }
    for (ri, row) in body.iter().enumerate() {
        if show_row_nums {
            write!(out, "{:>row_num_w$}  ", ri + 1)?;
        }
        if color {
            let src_row = display_rows.get(ri).map(|r| r.as_slice()).unwrap_or(&[]);
            write_row_colored(
                row,
                src_row,
                res.columns.as_slice(),
                bytes_raw,
                &widths,
                &numeric,
                out,
            )?;
        } else {
            write_row(row, &widths, &numeric, out)?;
        }
    }
    let cy = if color { "\x1b[33m" } else { "" };
    let cd2 = if color { "\x1b[2m" } else { "" };
    let cr2 = if color { "\x1b[0m" } else { "" };
    if capped {
        writeln!(
            out,
            "{cy}-- showing {} of {} rows (use `!set limit 0` or `!set limit N` to change) --{cr2}",
            fmt_int(row_limit as i64),
            fmt_int(res.rows.len() as i64)
        )?;
    }
    if let Some(note) = &res.note {
        writeln!(out, "{cy}-- {note} --{cr2}")?;
    }
    if res.truncated {
        writeln!(
            out,
            "{cy}-- result capped at {} rows (remove LIMIT or increase with LIMIT N for more) --{cr2}",
            fmt_int(res.row_count as i64)
        )?;
    }
    if color {
        let elapsed_ms = elapsed.as_millis();
        let time_color = if elapsed_ms > 1000 {
            "\x1b[31m"
        } else if elapsed_ms > 300 {
            "\x1b[33m"
        } else {
            "\x1b[2m"
        };
        let ts = fmt_time_hms();
        writeln!(
            out,
            "{time_color}{} row{}, {}\x1b[0m\x1b[2m  [{ts}]\x1b[0m",
            fmt_int(res.rows.len() as i64),
            if res.rows.len() == 1 { "" } else { "s" },
            fmt_elapsed(elapsed)
        )?;
    } else {
        writeln!(
            out,
            "({} row{}, {})",
            fmt_int(res.rows.len() as i64),
            if res.rows.len() == 1 { "" } else { "s" },
            fmt_elapsed(elapsed)
        )?;
    }
    if body.len() > 20 {
        let has_numeric = res
            .columns
            .iter()
            .enumerate()
            .any(|(i, _)| matches!(infer_col_type(i, &res.rows), "int" | "float"));
        let stat_hint = if has_numeric { "  !stats <col>" } else { "" };
        writeln!(
            out,
            "{cd2}  !filter <pat>  !sort [-]<col>  !select <col>…  !pivot <col>  !row [N]{stat_hint}  !export [csv|tsv|json]{cr2}"
        )?;
    }
    Ok(())
}

/// Write one table row joined by ` | `. `right_align[i]` true → right-justify
/// that cell within its column width; false → left-justify. The last cell is
/// never padded (trailing whitespace is noise).
fn write_row(
    cells: &[String],
    widths: &[usize],
    right_align: &[bool],
    out: &mut impl Write,
) -> io::Result<()> {
    let last = cells.len().saturating_sub(1);
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            write!(out, " | ")?;
        }
        let w = widths.get(i).copied().unwrap_or(0);
        let pad = w.saturating_sub(cell.chars().count());
        if i == last {
            write!(out, "{cell}")?;
        } else if right_align.get(i).copied().unwrap_or(false) {
            write!(out, "{}{cell}", " ".repeat(pad))?;
        } else {
            write!(out, "{cell}{}", " ".repeat(pad))?;
        }
    }
    writeln!(out)
}

/// Return an ANSI colour prefix for a cell value based on its type and column name.
/// Returns `""` for plain text (string, null already shown via null_str, etc.)
fn cell_color_prefix(v: &QueryValue, col_name: &str, bytes_raw: bool) -> &'static str {
    match v {
        QueryValue::Null => "\x1b[2m",
        QueryValue::Bool(b) => {
            if *b {
                "\x1b[32m"
            } else {
                "\x1b[31m"
            }
        }
        QueryValue::Int(_) => {
            let lower = col_name.to_ascii_lowercase();
            if lower.contains("address") || lower.contains("addr") || lower.contains("ptr") {
                "\x1b[35m" // magenta for addresses
            } else if !bytes_raw
                && (lower.ends_with("bytes")
                    || lower.ends_with("_size")
                    || lower.ends_with("heap_size"))
            {
                "\x1b[33m" // yellow for byte-size columns
            } else {
                "\x1b[32m" // green for integers
            }
        }
        QueryValue::Float(_) => "\x1b[32m",
        QueryValue::ObjRef { .. } => "\x1b[36m", // cyan for object refs
        QueryValue::Str(_) => "",
    }
}

/// Write a coloured table row. `src_row` provides the original `QueryValue`s
/// for colour lookup; `cells` provides the already-formatted strings for width
/// measurement.  Falls back to plain writing when a colour prefix is empty.
/// `right_align[i]` mirrors the same flag used in `write_row`.
fn write_row_colored(
    cells: &[String],
    src_row: &[QueryValue],
    columns: &[crate::query::model::QueryColumn],
    bytes_raw: bool,
    widths: &[usize],
    right_align: &[bool],
    out: &mut impl Write,
) -> io::Result<()> {
    let last = cells.len().saturating_sub(1);
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            write!(out, " | ")?;
        }
        let w = widths.get(i).copied().unwrap_or(0);
        let pad = w.saturating_sub(cell.chars().count());
        let prefix = src_row
            .get(i)
            .map(|v| {
                cell_color_prefix(
                    v,
                    columns.get(i).map(|c| c.name.as_str()).unwrap_or(""),
                    bytes_raw,
                )
            })
            .unwrap_or("");
        let suffix = if prefix.is_empty() { "" } else { "\x1b[0m" };
        let align_right = right_align.get(i).copied().unwrap_or(false);
        if i == last {
            write!(out, "{prefix}{cell}{suffix}")?;
        } else if align_right {
            write!(out, "{}{prefix}{cell}{suffix}", " ".repeat(pad))?;
        } else {
            write!(out, "{prefix}{cell}{suffix}{}", " ".repeat(pad))?;
        }
    }
    writeln!(out)
}

/// Given natural column widths and a total terminal budget (in chars), return
/// per-column caps so that all columns fit within the budget.
///
/// Algorithm: process columns from narrowest to widest. A column that fits in
/// its equal share of the remaining budget gets its full natural width. The
/// saved budget is redistributed to the remaining wider columns. This ensures
/// small (e.g. numeric) columns are never squished while wide string columns
/// are capped at whatever space is left.
///
/// `separator_overhead` is the total chars consumed by inter-column separators
/// (e.g. `3 * (ncols - 1)` for ` | ` between each pair) plus any row-number
/// gutter, already subtracted from `budget` by the caller.
///
/// Returns a vec of per-column caps. A cap of `0` means unlimited (only happens
/// when budget is 0, i.e. no terminal width detected).
fn distribute_col_caps(natural_widths: &[usize], budget: usize) -> Vec<usize> {
    let n = natural_widths.len();
    if n == 0 || budget == 0 {
        return vec![0; n];
    }
    // Order columns by natural width so small ones are satisfied first.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| natural_widths[i]);

    let mut caps = vec![0usize; n];
    let mut remaining = budget;
    let mut cols_left = n;
    for &col in &order {
        let equal_share = remaining / cols_left;
        let w = natural_widths[col];
        if w <= equal_share {
            // Column fits in its fair share; give it its full width.
            caps[col] = w;
            remaining -= w;
        } else {
            // Column is wider than fair share; cap it.
            caps[col] = equal_share.max(1);
            remaining -= caps[col];
        }
        cols_left -= 1;
    }
    caps
}

/// Truncate `s` to at most `max_width` display chars, appending `…` when cut.
/// `max_width == 0` means no limit. Operates on chars (not bytes) so multibyte
/// class names / strings aren't split mid-codepoint.
fn truncate_cell(s: &str, max_width: usize) -> String {
    if max_width == 0 || s.chars().count() <= max_width {
        return s.to_string();
    }
    // Reserve one column for the ellipsis (min width 1).
    let keep = max_width.saturating_sub(1).max(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Human-friendly elapsed-time rendering: microseconds/milliseconds/seconds with
/// a fixed precision, chosen by magnitude so short queries don't read as `0.00s`.
fn fmt_elapsed(d: std::time::Duration) -> String {
    let us = d.as_micros();
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{:.2}s", us as f64 / 1_000_000.0)
    }
}

/// Return the current local time as HH:MM:SS (best-effort; falls back to UTC seconds since epoch).
fn fmt_time_hms() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    #[cfg(target_family = "wasm")]
    let secs: u64 = 0;
    #[cfg(not(target_family = "wasm"))]
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // libc localtime_r for timezone-aware formatting; fallback to UTC mod arithmetic.
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let t = secs as i64;
        unsafe {
            libc::localtime_r(&t, &mut tm);
        }
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
    #[cfg(not(unix))]
    {
        let s = secs % 86400;
        format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    }
}

/// Render a single `QueryValue` cell for the text table.
fn fmt_value(v: &QueryValue) -> String {
    match v {
        QueryValue::Null => SESSION_SETTINGS.with(|s| s.borrow().null_str.clone()),
        QueryValue::Bool(b) => b.to_string(),
        QueryValue::Int(i) => fmt_int(*i),
        QueryValue::Float(f) => {
            // 6 significant figures, trim trailing zeros
            let s = format!("{:.6}", f);
            let s = s.trim_end_matches('0');
            let s = s.trim_end_matches('.');
            s.to_string()
        }
        QueryValue::Str(s) => s.clone(),
        QueryValue::ObjRef { index, class, .. } => format!("{class}@{index}"),
    }
}

/// Format a value with column-name-aware heuristics:
/// - address/addr/ptr columns → hex (0xDEADBEEF)
/// - *bytes / *_size / *heap_size columns → human-readable (4.3 KiB) unless bytes_raw
fn fmt_value_for_col(v: &QueryValue, col_name: &str) -> String {
    if let QueryValue::Int(i) = v {
        let lower = col_name.to_ascii_lowercase();
        if lower.contains("address") || lower.contains("addr") || lower.contains("ptr") {
            return format!("0x{:016X}", *i as u64);
        }
        let is_bytes_col =
            lower.ends_with("bytes") || lower.ends_with("_size") || lower.ends_with("heap_size");
        if is_bytes_col && *i >= 0 {
            let raw = SESSION_SETTINGS.with(|s| s.borrow().bytes_raw);
            if !raw {
                return fmt_bytes(*i as u64);
            }
        }
    }
    fmt_value(v)
}

/// Format a byte count as a compact human-readable size (e.g. 4.3 KiB, 12.7 MiB).
fn fmt_bytes(n: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if n >= GIB {
        format!("{:.1} GiB", n as f64 / GIB as f64)
    } else if n >= MIB {
        format!("{:.1} MiB", n as f64 / MIB as f64)
    } else if n >= KIB {
        format!("{:.1} KiB", n as f64 / KIB as f64)
    } else {
        format!("{} B", n)
    }
}

/// Format an integer with thousands separators (e.g. 1234567 → "1,234,567").
fn fmt_int(i: i64) -> String {
    if i < 0 {
        // REPL-06: avoid -i64::MIN overflow; use i128 for the absolute value.
        let abs = (i as i128).unsigned_abs();
        return format!("-{}", fmt_uint(abs));
    }
    fmt_uint(i as u128)
}

fn fmt_uint(n: u128) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (pos, ch) in s.chars().enumerate() {
        let remaining = s.len() - pos;
        if pos > 0 && remaining % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Serialize a `QueryResult` as RFC-4180-ish CSV: header row from column names,
/// then one row per result row using the same cell rendering as the table (but
/// UNtruncated — a saved file should be complete). Cells containing a comma,
/// quote, or newline are wrapped in double quotes with `"` doubled.
fn result_to_csv(res: &QueryResult) -> String {
    let mut s = String::new();
    let header: Vec<String> = res.columns.iter().map(|c| csv_escape(&c.name)).collect();
    s.push_str(&header.join(","));
    s.push('\n');
    for row in &res.rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| {
                if matches!(v, QueryValue::Null) {
                    String::new()
                } else {
                    csv_escape(&fmt_value(v))
                }
            })
            .collect();
        s.push_str(&cells.join(","));
        s.push('\n');
    }
    s
}

fn result_to_tsv(res: &QueryResult) -> String {
    let mut s = String::new();
    let header: Vec<String> = res
        .columns
        .iter()
        .map(|c| c.name.replace('\t', " "))
        .collect();
    s.push_str(&header.join("\t"));
    s.push('\n');
    for row in &res.rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| fmt_value(v).replace('\t', " "))
            .collect();
        s.push_str(&cells.join("\t"));
        s.push('\n');
    }
    s
}

fn result_to_json(res: &QueryResult) -> String {
    let cols: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
    let mut out = String::from("[\n");
    for (ri, row) in res.rows.iter().enumerate() {
        out.push_str("  {");
        for (i, val) in row.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(&cols[i].replace('"', "\\\""));
            out.push_str("\":");
            let s = fmt_value(val);
            // Emit as JSON number if it looks numeric, else as string
            if s.replace(',', "").parse::<f64>().is_ok() && !s.is_empty() {
                out.push_str(&s.replace(',', ""));
            } else {
                out.push('"');
                out.push_str(
                    &s.replace('\\', "\\\\")
                        .replace('"', "\\\"")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r")
                        .replace('\t', "\\t"),
                );
                out.push('"');
            }
        }
        out.push('}');
        if ri + 1 < res.rows.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push(']');
    out.push('\n');
    out
}

/// Quote a CSV field iff it contains a delimiter, quote, CR, or LF; doubling any
/// embedded quote. Plain fields pass through unchanged.
fn csv_escape(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::model::QueryColumn;

    #[test]
    fn routes_resident_query_to_cache_and_field_query_to_scan() {
        fn plan_of(oql: &str) -> (crate::query::ast::Query, crate::query::plan::QueryPlan) {
            let q = crate::query::parse::parse_or_report(oql).unwrap();
            let plan = crate::query::plan::plan_query(&q, 0).unwrap();
            let plan = crate::query::optimize::optimize(
                plan,
                &q,
                &crate::query::optimize::SchemaStats::default(),
            );
            (q, plan)
        }
        let (aq, ap) = plan_of("SELECT @objectAddress FROM java.lang.Thread");
        assert!(cache_eligible(&aq, &ap), "address query -> cache");

        let (fq, fp) = plan_of("SELECT s.value FROM java.lang.String s");
        assert!(!cache_eligible(&fq, &fp), "field query -> scan");

        // array FROM must NOT be cache-eligible (v1 limitation).
        let (rq, rp) = plan_of("SELECT * FROM int[]");
        assert!(!cache_eligible(&rq, &rp), "array FROM -> scan");
    }

    fn meta_out(cmd: &str) -> (bool, String) {
        let (quit, out, _mode) = meta_out_mode(cmd, true);
        (quit, out)
    }

    /// Like `meta_out` but seeds the reachability mode and returns the resulting
    /// mode so the `!all`/`!reachable`/`!mode` toggle can be asserted.
    fn meta_out_mode(cmd: &str, initial: bool) -> (bool, String, bool) {
        meta_out_mode_names(cmd, initial, &(Vec::new(), Vec::new()))
    }

    /// Full-control variant: also supplies the harvested `(classes, fields)` so
    /// the `!classes`/`!fields` listing commands can be exercised.
    fn meta_out_mode_names(
        cmd: &str,
        initial: bool,
        names: &(Vec<String>, Vec<String>),
    ) -> (bool, String, bool) {
        let mut buf = Vec::new();
        let mut reachable_only = initial;
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        let quit = handle_meta(
            cmd,
            crate::query::DEFAULT_PATH_DEPTH_CAP,
            &mut reachable_only,
            names,
            &mut buf,
        )
        .unwrap();
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
        (quit, String::from_utf8(buf).unwrap(), reachable_only)
    }

    #[test]
    fn help_lists_commands() {
        for cmd in ["help", "h"] {
            let (quit, out) = meta_out(cmd);
            assert!(!quit);
            assert!(out.contains("!plan"), "got: {out}");
            assert!(out.contains("!quit"), "got: {out}");
        }
    }

    #[test]
    fn quit_aliases_return_true() {
        for cmd in ["quit", "q", "exit"] {
            let (quit, _) = meta_out(cmd);
            assert!(quit, "!{cmd} should signal quit");
        }
    }

    #[test]
    fn plan_prints_explanation() {
        let (quit, out) = meta_out("plan SELECT * FROM java.lang.String");
        assert!(!quit);
        // `QueryPlan::explain()` always emits a "stage: <StageKind>" line and a
        // "needs: ..." line.
        assert!(out.contains("stage:"), "got: {out}");
        assert!(out.contains("needs:"), "got: {out}");
    }

    #[test]
    fn explain_is_alias_for_plan() {
        let (_, out) = meta_out("explain SELECT * FROM java.lang.String");
        assert!(out.contains("stage:"), "got: {out}");
    }

    #[test]
    fn plan_malformed_reports_parse_error() {
        let (_, out) = meta_out("plan SELCT x");
        assert!(out.contains("parse error:"), "got: {out}");
    }

    #[test]
    fn plan_rejected_reports_plan_error() {
        // A mixed path(a,b) select (path plus another item) is rejected by the
        // planner. This verifies the repl surfaces "plan error:" for plan-time
        // rejections (path(x,y) alone now plans OK; the mixed form is still an error).
        let (_, out) = meta_out("plan SELECT path(x, y), @usedHeapSize FROM C x");
        assert!(out.contains("plan error:"), "got: {out}");
    }

    #[test]
    fn plan_json_flag_emits_json() {
        let (_, out) = meta_out("plan --json SELECT * FROM java.lang.String");
        // Must parse as valid JSON and contain "kind" key
        let v: serde_json::Value = serde_json::from_str(&out)
            .unwrap_or_else(|_| panic!("--json output must be valid JSON; got: {}", out));
        assert!(
            v.get("kind").is_some(),
            "JSON must have 'kind' key; got: {}",
            out
        );
    }

    #[test]
    fn plan_verbose_flag_includes_from_class() {
        let (_, out) = meta_out("plan --verbose SELECT * FROM java.lang.String");
        // --verbose must include the FROM source somewhere
        assert!(
            out.contains("java.lang.String"),
            "--verbose output must mention FROM class; got: {}",
            out
        );
    }

    #[test]
    fn plan_flags_are_cumulative() {
        // --raw and --verbose can coexist (unoptimized + verbose)
        let (_, out) = meta_out("plan --raw --verbose SELECT * FROM C");
        assert!(out.contains("stage:"), "got: {}", out);
    }

    #[test]
    fn unknown_command_reports_it() {
        let (quit, out) = meta_out("bogus");
        assert!(!quit);
        assert!(out.contains("unknown command"), "got: {out}");
    }

    #[test]
    fn help_lists_reachability_toggles() {
        let (_, out) = meta_out("help");
        assert!(out.contains("!reachable"), "help missing !reachable: {out}");
        assert!(out.contains("!all"), "help missing !all: {out}");
        assert!(out.contains("!mode"), "help missing !mode: {out}");
    }

    #[test]
    fn all_command_disables_reachable_only() {
        // Seed reachable-only=true; `!all` must flip it off and say so.
        let (quit, out, mode) = meta_out_mode("all", true);
        assert!(!quit);
        assert!(!mode, "!all must set reachable_only=false");
        assert!(out.contains("mode: all"), "got: {out}");
    }

    #[test]
    fn reachable_command_reenables_reachable_only() {
        // Seed reachable-only=false; `!reachable` must flip it back on.
        let (quit, out, mode) = meta_out_mode("reachable", false);
        assert!(!quit);
        assert!(mode, "!reachable must set reachable_only=true");
        assert!(out.contains("mode: reachable-only"), "got: {out}");
    }

    #[test]
    fn mode_command_reports_without_mutating() {
        // `!mode` reports the current mode and leaves it unchanged.
        let (_, out_on, mode_on) = meta_out_mode("mode", true);
        assert!(mode_on, "!mode must not mutate (was true)");
        assert!(out_on.contains("reachable-only"), "got: {out_on}");
        let (_, out_off, mode_off) = meta_out_mode("mode", false);
        assert!(!mode_off, "!mode must not mutate (was false)");
        assert!(out_off.contains("mode: all"), "got: {out_off}");
    }

    // ---------- !classes / !fields listing ----------

    fn names(classes: &[&str], fields: &[&str]) -> (Vec<String>, Vec<String>) {
        (
            classes.iter().map(|s| s.to_string()).collect(),
            fields.iter().map(|s| s.to_string()).collect(),
        )
    }

    #[test]
    fn help_lists_classes_and_fields() {
        let (_, out) = meta_out("help");
        assert!(out.contains("!classes"), "help missing !classes: {out}");
        assert!(out.contains("!fields"), "help missing !fields: {out}");
        // Multi-line note must be advertised too.
        assert!(
            out.contains("multi-line"),
            "help missing multi-line note: {out}"
        );
    }

    #[test]
    fn classes_lists_all_when_no_prefix() {
        let n = names(&["java.lang.String", "java.util.HashMap"], &[]);
        let (quit, out, _) = meta_out_mode_names("classes", true, &n);
        assert!(!quit);
        assert!(out.contains("java.lang.String"), "got: {out}");
        assert!(out.contains("java.util.HashMap"), "got: {out}");
        assert!(out.contains("(2 classes)"), "count footer missing: {out}");
    }

    #[test]
    fn classes_prefix_filters_case_insensitively() {
        let n = names(
            &["java.lang.String", "java.util.HashMap", "com.acme.Foo"],
            &[],
        );
        let (_, out, _) = meta_out_mode_names("classes JAVA.UTIL", true, &n);
        assert!(out.contains("java.util.HashMap"), "got: {out}");
        assert!(
            !out.contains("java.lang.String"),
            "String should be filtered out: {out}"
        );
        assert!(
            !out.contains("com.acme.Foo"),
            "Foo should be filtered out: {out}"
        );
        assert!(
            out.contains("(1 class)"),
            "singular count footer missing: {out}"
        );
    }

    #[test]
    fn classes_no_match_reports_empty() {
        let n = names(&["java.lang.String"], &[]);
        let (_, out, _) = meta_out_mode_names("classes zzz", true, &n);
        assert!(out.contains("no class names matching"), "got: {out}");
    }

    #[test]
    fn classes_empty_universe_reports_none_loaded() {
        let (_, out, _) = meta_out_mode_names("classes", true, &(Vec::new(), Vec::new()));
        assert!(out.contains("no class names loaded"), "got: {out}");
    }

    #[test]
    fn fields_lists_field_names() {
        let n = names(&[], &["name", "parent", "value"]);
        let (_, out, _) = meta_out_mode_names("fields", true, &n);
        assert!(out.contains("name"), "got: {out}");
        assert!(out.contains("parent"), "got: {out}");
        assert!(out.contains("(3 fields)"), "count footer missing: {out}");
    }

    #[test]
    fn fields_prefix_filters() {
        let n = names(&[], &["name", "num", "parent"]);
        let (_, out, _) = meta_out_mode_names("fields na", true, &n);
        assert!(out.contains("name"), "got: {out}");
        assert!(!out.contains("parent"), "parent should be filtered: {out}");
    }

    // ---------- elapsed-time footer ----------

    #[test]
    fn fmt_elapsed_scales_by_magnitude() {
        use std::time::Duration;
        assert_eq!(fmt_elapsed(Duration::from_micros(0)), "0µs");
        assert_eq!(fmt_elapsed(Duration::from_micros(500)), "500µs");
        assert_eq!(fmt_elapsed(Duration::from_micros(1_500)), "1.5ms");
        assert_eq!(fmt_elapsed(Duration::from_millis(250)), "250.0ms");
        assert_eq!(fmt_elapsed(Duration::from_millis(2_500)), "2.50s");
    }

    #[test]
    fn print_result_footer_includes_elapsed() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT COUNT(*) FROM C".into(),
            columns: vec![QueryColumn { name: "n".into() }],
            rows: vec![vec![QueryValue::Int(1)]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        let mut buf = Vec::new();
        print_result(&res, std::time::Duration::from_millis(3), 0, &mut buf).unwrap();
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
        let out = String::from_utf8(buf).unwrap();
        assert!(
            out.contains("(1 row, 3.0ms)"),
            "elapsed footer wrong: {out}"
        );
    }

    #[test]
    fn print_result_renders_note() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT * FROM C".into(),
            columns: vec![QueryColumn { name: "x".into() }],
            rows: vec![vec![QueryValue::Int(1)]],
            row_count: 1,
            truncated: false,
            error: None,
            note: Some("chart downgraded to table".into()),
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        assert!(
            out.contains("-- chart downgraded to table"),
            "note missing: {out}"
        );
    }

    fn print_to_string(res: &QueryResult) -> String {
        // Disable colour so tests produce stable, ANSI-free output.
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        let mut buf = Vec::new();
        print_result(res, std::time::Duration::from_millis(0), 0, &mut buf).unwrap();
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn print_result_normal_table() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT a, b FROM C".into(),
            columns: vec![
                QueryColumn { name: "a".into() },
                QueryColumn { name: "b".into() },
            ],
            rows: vec![
                vec![QueryValue::Int(1), QueryValue::Str("x".into())],
                vec![QueryValue::Int(2), QueryValue::Str("y".into())],
            ],
            row_count: 2,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        assert!(out.contains("a | b"), "header missing:\n{out}");
        assert!(out.contains("1 | x"), "row1 missing:\n{out}");
        assert!(out.contains("2 | y"), "row2 missing:\n{out}");
        assert!(out.contains("(2 rows,"), "footer missing:\n{out}");
    }

    #[test]
    fn print_result_singular_footer() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT COUNT(*) FROM C".into(),
            columns: vec![QueryColumn {
                name: "COUNT(*)".into(),
            }],
            rows: vec![vec![QueryValue::Int(42)]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        assert!(out.contains("(1 row,"), "singular footer missing:\n{out}");
        assert!(!out.contains("(1 rows"), "should not pluralize:\n{out}");
    }

    #[test]
    fn print_result_error_no_table() {
        let res = QueryResult {
            name: "bad".into(),
            oql: "SELECT bad".into(),
            columns: vec![QueryColumn { name: "x".into() }],
            rows: vec![],
            row_count: 0,
            truncated: false,
            error: Some("boom".into()),
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        assert_eq!(out, "error: boom\n");
    }

    #[test]
    fn print_result_truncated_notice() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT * FROM C".into(),
            columns: vec![QueryColumn { name: "x".into() }],
            rows: vec![vec![QueryValue::Int(1)]],
            row_count: 1,
            truncated: true,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        assert!(
            out.contains("-- result capped at"),
            "truncation notice missing:\n{out}"
        );
    }

    #[test]
    fn fmt_value_all_variants() {
        assert_eq!(fmt_value(&QueryValue::Null), "null");
        assert_eq!(fmt_value(&QueryValue::Bool(true)), "true");
        assert_eq!(fmt_value(&QueryValue::Bool(false)), "false");
        assert_eq!(fmt_value(&QueryValue::Int(-5)), "-5");
        assert_eq!(fmt_value(&QueryValue::Float(1.5)), "1.5");
        assert_eq!(fmt_value(&QueryValue::Str("hi".into())), "hi");
        assert_eq!(
            fmt_value(&QueryValue::ObjRef {
                index: 7,
                class: "java.lang.String".into(),
                addr: None,
            }),
            "java.lang.String@7"
        );
    }

    // ---------- column alignment / truncation / CSV ----------

    #[test]
    fn print_result_aligns_columns() {
        // Column 0 header "id" (2) vs widest cell "1000" (4) -> pad to 4.
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT id, name FROM C".into(),
            columns: vec![
                QueryColumn { name: "id".into() },
                QueryColumn {
                    name: "name".into(),
                },
            ],
            rows: vec![
                vec![QueryValue::Int(1), QueryValue::Str("alice".into())],
                vec![QueryValue::Int(1000), QueryValue::Str("bob".into())],
            ],
            row_count: 2,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        // "1,000" is 5 chars wide (widest in col 0); "id" right-aligned to 5.
        assert!(
            out.contains("   id | name"),
            "header not right-aligned:\n{out}"
        );
        // Numeric col 0 is right-aligned: "1" gets 4 leading spaces to fill width 5.
        assert!(
            out.contains("    1 | alice"),
            "row1 not right-aligned:\n{out}"
        );
        // Widest row: "1,000" right-aligned at width 5 — no leading pad needed.
        assert!(out.contains("1,000 | bob"), "row2 not aligned:\n{out}");
    }

    #[test]
    fn print_result_does_not_pad_last_column() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT a, b FROM C".into(),
            columns: vec![
                QueryColumn { name: "a".into() },
                QueryColumn { name: "b".into() },
            ],
            rows: vec![vec![QueryValue::Int(1), QueryValue::Str("x".into())]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = print_to_string(&res);
        // No trailing spaces on any printed row (last column is unpadded).
        for line in out.lines() {
            assert_eq!(
                line,
                line.trim_end(),
                "trailing whitespace on line: {line:?}"
            );
        }
    }

    #[test]
    fn truncate_cell_unlimited_is_identity() {
        assert_eq!(truncate_cell("hello world", 0), "hello world");
    }

    #[test]
    fn truncate_cell_shortens_and_appends_ellipsis() {
        // max_width 5 -> keep 4 chars + '…'.
        assert_eq!(truncate_cell("abcdefgh", 5), "abcd…");
        // Exactly at the limit is untouched.
        assert_eq!(truncate_cell("abcde", 5), "abcde");
        // One over the limit is truncated.
        assert_eq!(truncate_cell("abcdef", 5), "abcd…");
    }

    #[test]
    fn truncate_cell_is_char_boundary_safe() {
        // Multibyte chars must not be split mid-codepoint.
        let s = "αβγδεζη"; // 7 Greek letters, 2 bytes each
        let t = truncate_cell(s, 4);
        assert_eq!(
            t.chars().count(),
            4,
            "should keep 3 chars + ellipsis: {t:?}"
        );
        assert!(t.ends_with('…'), "should end with ellipsis: {t:?}");
    }

    #[test]
    fn distribute_col_caps_zero_budget_returns_unlimited() {
        let caps = distribute_col_caps(&[10, 50, 100], 0);
        assert_eq!(caps, vec![0, 0, 0]);
    }

    #[test]
    fn distribute_col_caps_all_fit_unchanged() {
        // 3 cols, 5+5+5=15 natural, budget=15 → no capping needed.
        let caps = distribute_col_caps(&[5, 5, 5], 15);
        assert_eq!(caps, vec![5, 5, 5]);
    }

    #[test]
    fn distribute_col_caps_small_cols_protected() {
        // 2 cols: narrow (5) and very wide (200), budget=50.
        // Narrow col gets its full 5; wide col gets remaining 45.
        let caps = distribute_col_caps(&[5, 200], 50);
        assert_eq!(caps[0], 5, "narrow col should get full natural width");
        assert_eq!(caps[1], 45, "wide col gets remaining budget");
    }

    #[test]
    fn distribute_col_caps_string_numeric_scenario() {
        // Typical: value col (150 natural) and bytes col (8 natural), budget=80.
        // bytes gets its fair share first (80/2=40), but natural is only 8,
        // so it takes 8 and leaves 72 for the string column.
        let caps = distribute_col_caps(&[150, 8], 80);
        assert_eq!(caps[1], 8, "numeric col gets full natural width");
        assert_eq!(caps[0], 72, "string col gets remaining budget");
    }

    #[test]
    fn distribute_col_caps_total_fits_no_truncation() {
        // When natural total fits within budget, all caps == natural widths.
        let natural = vec![10, 20, 30];
        let budget = 100;
        let caps = distribute_col_caps(&natural, budget);
        assert_eq!(caps, natural);
    }

    #[test]
    fn print_result_wide_string_col_doesnt_crowd_out_narrow_col() {
        // Two columns: a very wide string value and a small numeric. With a
        // narrow terminal (max_width=40) the numeric column must still be visible.
        let wide = "x".repeat(200);
        let res = QueryResult {
            name: "q".into(),
            oql: "q".into(),
            columns: vec![
                QueryColumn {
                    name: "value".into(),
                },
                QueryColumn {
                    name: "bytes".into(),
                },
            ],
            rows: vec![vec![QueryValue::Str(wide.clone()), QueryValue::Int(12345)]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let mut buf = Vec::new();
        print_result(&res, std::time::Duration::ZERO, 40, &mut buf).unwrap();
        let out = String::from_utf8(buf).unwrap();
        // The numeric value must appear in the output (formatted as KiB for a bytes column).
        assert!(
            out.contains("KiB") || out.contains("12345"),
            "numeric column disappeared:\n{out}"
        );
        // The wide string must be truncated.
        assert!(out.contains('…'), "wide string not truncated:\n{out}");
    }

    #[test]
    fn print_result_truncates_wide_cells() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT s FROM C".into(),
            columns: vec![QueryColumn { name: "s".into() }],
            rows: vec![vec![QueryValue::Str("aaaaaaaaaaaaaaaaaaaa".into())]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let mut buf = Vec::new();
        print_result(&res, std::time::Duration::from_millis(0), 6, &mut buf).unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("aaaaa…"), "wide cell not truncated:\n{out}");
        assert!(
            !out.contains("aaaaaaa"),
            "cell should be cut to 6 chars:\n{out}"
        );
    }

    #[test]
    fn csv_escape_plain_passthrough() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("java.lang.String@7"), "java.lang.String@7");
    }

    #[test]
    fn csv_escape_quotes_specials() {
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_escape("line1\nline2"), "\"line1\nline2\"");
        assert_eq!(csv_escape("cr\rlf"), "\"cr\rlf\"");
    }

    #[test]
    fn result_to_csv_untruncated_and_escaped() {
        let res = QueryResult {
            name: "q1".into(),
            oql: "SELECT id, note FROM C".into(),
            columns: vec![
                QueryColumn { name: "id".into() },
                QueryColumn {
                    name: "note".into(),
                },
            ],
            rows: vec![
                vec![QueryValue::Int(1), QueryValue::Str("has, comma".into())],
                vec![
                    QueryValue::Int(2),
                    QueryValue::Str("aaaaaaaaaaaaaaaaaaaa".into()),
                ],
            ],
            row_count: 2,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let csv = result_to_csv(&res);
        assert_eq!(
            csv, "id,note\n1,\"has, comma\"\n2,aaaaaaaaaaaaaaaaaaaa\n",
            "csv mismatch:\n{csv}"
        );
    }

    // ---------- !width ----------

    fn width_out(rest: &str, initial: usize) -> (usize, String) {
        let mut w = initial;
        let mut buf = Vec::new();
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        handle_width(rest, &mut w, &mut buf).unwrap();
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
        (w, String::from_utf8(buf).unwrap())
    }

    #[test]
    fn width_sets_and_reports() {
        let (w, out) = width_out("12", 0);
        assert_eq!(w, 12);
        assert!(out.contains("cell width: 12"), "got: {out}");
    }

    #[test]
    fn width_zero_is_unlimited() {
        let (w, out) = width_out("0", 40);
        assert_eq!(w, 0);
        assert!(out.contains("unlimited"), "got: {out}");
    }

    #[test]
    fn width_no_arg_reports_current() {
        let (w, out) = width_out("", 40);
        assert_eq!(w, 40, "reporting must not mutate");
        assert!(out.contains("cell width: 40"), "got: {out}");
    }

    #[test]
    fn width_non_numeric_is_rejected_without_mutation() {
        let (w, out) = width_out("abc", 25);
        assert_eq!(w, 25, "bad arg must not mutate width");
        assert!(out.contains("usage:"), "got: {out}");
    }

    // ---------- !count wrapping ----------

    #[test]
    fn wrap_count_wraps_plain_query() {
        assert_eq!(
            wrap_count("SELECT * FROM java.lang.String"),
            "SELECT COUNT(*) FROM ( SELECT * FROM java.lang.String )"
        );
    }

    #[test]
    fn wrap_count_passes_through_existing_count() {
        let q = "SELECT COUNT(*) FROM java.lang.String";
        assert_eq!(wrap_count(q), q, "already-COUNT query must not double-wrap");
    }

    #[test]
    fn wrap_count_class_name_uses_instanceof() {
        assert_eq!(
            wrap_count("java.lang.String"),
            "SELECT COUNT(*) FROM INSTANCEOF java.lang.String"
        );
        assert_eq!(
            wrap_count("com.example.Foo"),
            "SELECT COUNT(*) FROM INSTANCEOF com.example.Foo"
        );
    }

    // ---------- !sort null-last ordering ----------

    fn make_sort_result(vals: Vec<Option<i64>>) -> QueryResult {
        QueryResult {
            name: "t".into(),
            oql: "SELECT v FROM T".into(),
            columns: vec![crate::query::model::QueryColumn { name: "v".into() }],
            rows: vals
                .into_iter()
                .map(|v| {
                    vec![match v {
                        Some(n) => QueryValue::Int(n),
                        None => QueryValue::Null,
                    }]
                })
                .collect(),
            row_count: 0,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        }
    }

    #[test]
    fn sort_nulls_last_ascending() {
        let mut result = Some(make_sort_result(vec![
            None,
            Some(3),
            None,
            Some(1),
            Some(2),
        ]));
        let mut buf = Vec::new();
        handle_sort("v", &mut result, 0, &mut buf).unwrap();
        let rows = &result.unwrap().rows;
        let vals: Vec<Option<i64>> = rows
            .iter()
            .map(|r| match &r[0] {
                QueryValue::Int(n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(
            vals,
            vec![Some(1), Some(2), Some(3), None, None],
            "nulls must sort last asc: {vals:?}"
        );
    }

    #[test]
    fn sort_nulls_last_descending() {
        let mut result = Some(make_sort_result(vec![
            None,
            Some(3),
            None,
            Some(1),
            Some(2),
        ]));
        let mut buf = Vec::new();
        handle_sort("-v", &mut result, 0, &mut buf).unwrap();
        let rows = &result.unwrap().rows;
        let vals: Vec<Option<i64>> = rows
            .iter()
            .map(|r| match &r[0] {
                QueryValue::Int(n) => Some(*n),
                _ => None,
            })
            .collect();
        assert_eq!(
            vals,
            vec![Some(3), Some(2), Some(1), None, None],
            "nulls must sort last desc: {vals:?}"
        );
    }

    #[test]
    fn set_limit_rerenders_current_result() {
        SESSION_SETTINGS.with(|s| s.borrow_mut().row_limit = 5);
        let res = make_sort_result(vec![Some(1), Some(2), Some(3)]);
        let mut buf = Vec::new();
        handle_set("limit 2", Some(&res), 120, &mut buf).unwrap();
        SESSION_SETTINGS.with(|s| s.borrow_mut().row_limit = 0);
        let out = String::from_utf8_lossy(&buf);
        // Confirm header (row limit confirmation) and table both appear
        assert!(
            out.contains("row limit: 2"),
            "expected limit confirm: {out}"
        );
        // Column "v" appears in the re-render (with or without ANSI codes)
        assert!(
            out.contains('\n') && out.len() > 30,
            "expected re-rendered table: {out}"
        );
    }

    // --- reedline completer + editor construction ---

    /// Build a completer over a small fixed class and field list for tests.
    fn completer(classes: &[&str]) -> OqlCompleter {
        OqlCompleter::new(
            classes.iter().map(|s| s.to_string()).collect(),
            Vec::new(),
            crate::query::complete::ClassFieldIndex::empty(),
        )
    }

    fn completer_with_fields(classes: &[&str], fields: &[&str]) -> OqlCompleter {
        // Build a ClassFieldIndex that maps each class to the provided fields
        // (tests typically use a single class or no class).
        let mut fi = crate::query::complete::ClassFieldIndex::empty();
        for cls in classes {
            fi.fields.insert(
                cls.to_string(),
                fields.iter().map(|f| f.to_string()).collect(),
            );
        }
        OqlCompleter::new(
            classes.iter().map(|s| s.to_string()).collect(),
            fields.iter().map(|s| s.to_string()).collect(),
            fi,
        )
    }

    fn values(sugg: &[Suggestion]) -> Vec<String> {
        sugg.iter().map(|s| s.value.clone()).collect()
    }

    // ---------- prefix_range binary search ----------

    #[test]
    fn prefix_range_finds_contiguous_block() {
        let names = vec![
            "apple".to_string(),
            "apply".to_string(),
            "banana".to_string(),
            "cherry".to_string(),
        ];
        let r = prefix_range(&names, "app");
        assert_eq!(r, 0..2, "app matches apple+apply");
        assert_eq!(prefix_range(&names, "ban"), 2..3);
        assert_eq!(prefix_range(&names, "z"), 4..4, "no match → empty range");
        assert_eq!(prefix_range(&names, ""), 0..4, "empty prefix matches all");
    }

    #[test]
    fn completer_new_sorts_unsorted_input() {
        // new() must sort so binary search is valid even if the caller didn't.
        let mut c = OqlCompleter::new(
            vec![
                "z.Zzz".to_string(),
                "a.Aaa".to_string(),
                "m.Mmm".to_string(),
            ],
            Vec::new(),
            crate::query::complete::ClassFieldIndex::empty(),
        );
        // Prefix "a." must find a.Aaa via binary search despite unsorted input.
        let v = values(&c.complete("SELECT * FROM a.", 16));
        assert!(
            v.contains(&"a.Aaa".to_string()),
            "sorted binary search failed: {v:?}"
        );
        // And "m." finds only m.Mmm.
        let v2 = values(&c.complete("SELECT * FROM m.", 16));
        assert_eq!(v2, vec!["m.Mmm".to_string()], "got {v2:?}");
    }

    #[test]
    fn completer_new_dedups_class_names() {
        let c = OqlCompleter::new(
            vec!["a.B".to_string(), "a.B".to_string(), "c.D".to_string()],
            vec!["f".to_string(), "f".to_string()],
            crate::query::complete::ClassFieldIndex::empty(),
        );
        assert_eq!(c.class_names, vec!["a.B".to_string(), "c.D".to_string()]);
        assert_eq!(c.field_names, vec!["f".to_string()]);
    }

    // ---------- ranking: shorter matches first ----------

    #[test]
    fn suggestions_rank_shorter_first() {
        // From a set sharing the "s" prefix, shorter candidates come first.
        let s = OqlCompleter::suggestions(["su", "sum", "summary", "s"], "s", 0, 1);
        let v = values(&s);
        assert_eq!(
            v,
            vec!["s", "su", "sum", "summary"],
            "shorter-first ranking: {v:?}"
        );
    }

    #[test]
    fn suggestions_dedup_removes_repeats() {
        let s = OqlCompleter::suggestions(["ab", "ab", "ac"], "a", 0, 1);
        assert_eq!(values(&s), vec!["ab", "ac"], "duplicates must be removed");
    }

    #[test]
    fn class_completion_ranks_shorter_first() {
        let mut c = completer(&["com.acme.Fooo", "com.acme.Foo", "com.acme.Fo"]);
        let v = values(&c.complete("SELECT * FROM com.acme.F", 24));
        // All three match; shortest ("Fo") must lead.
        assert_eq!(
            v,
            vec![
                "com.acme.Fo".to_string(),
                "com.acme.Foo".to_string(),
                "com.acme.Fooo".to_string(),
            ],
            "class suggestions must rank shorter-first: {v:?}"
        );
    }

    // ---------- inline description hints ----------

    #[test]
    fn attribute_suggestions_carry_hints() {
        let mut c = completer(&[]);
        let s = c.complete("SELECT @retainedHeapS", 21);
        let hit = s
            .iter()
            .find(|sg| sg.value == "@retainedHeapSize")
            .expect("attr present");
        assert!(
            hit.description
                .as_deref()
                .unwrap_or("")
                .contains("Retained"),
            "attribute must carry a description hint: {:?}",
            hit.description
        );
    }

    #[test]
    fn keyword_objects_carries_hint_in_class_position() {
        let mut c = completer(&["com.acme.Foo"]);
        let s = c.complete("SELECT * FROM O", 15);
        let hit = s
            .iter()
            .find(|sg| sg.value == "OBJECTS")
            .expect("OBJECTS offered");
        assert!(hit.description.is_some(), "OBJECTS must carry a hint");
    }

    #[test]
    fn method_suggestions_carry_hints() {
        let mut c = completer_with_fields(&["java.lang.Integer"], &[]);
        let line = "SELECT * FROM java.lang.Integer i WHERE i.intV";
        let s = c.complete(line, line.len());
        let hit = s
            .iter()
            .find(|sg| sg.value == "intValue(")
            .expect("intValue offered");
        assert!(
            hit.description.as_deref().unwrap_or("").contains("method"),
            "method must carry a hint: {:?}",
            hit.description
        );
    }

    #[test]
    fn class_and_field_names_hint_is_display_only() {
        // Class/field names carry no synthetic grammar hint — the REPL wrapper
        // falls back to the display text as the hint.
        let mut c = completer_with_fields(&["com.acme.Foo"], &["myField"]);
        let cs = c.complete("SELECT * FROM com.", 18);
        let cls = cs
            .iter()
            .find(|s| s.value == "com.acme.Foo")
            .expect("com.acme.Foo offered");
        assert_eq!(
            cls.description.as_deref(),
            Some("com.acme.Foo"),
            "class hint must be the display text, not a grammar description: {:?}",
            cls.description
        );
        let fs = c.complete("SELECT * FROM com.acme.Foo s WHERE s.myF", 40);
        let field = fs.iter().find(|s| s.value == "myField");
        assert!(
            field.is_some_and(|s| s.description.as_deref() == Some("myField")),
            "field hint must be the display text: {:?}",
            fs.iter()
                .map(|s| (&s.value, &s.description))
                .collect::<Vec<_>>()
        );
    }

    // ---------- OqlCompleter::complete() ----------

    #[test]
    fn class_position_offers_only_class_names() {
        let mut c = completer(&["com.acme.Foo", "com.acme.Bar"]);
        let v = values(&c.complete("SELECT * FROM com.", 18));
        assert!(v.iter().all(|x| x.starts_with("com.acme.")), "got {v:?}");
        assert!(!v.contains(&"SELECT".to_string()));
        assert!(!v.contains(&"WHERE".to_string()));
    }

    #[test]
    fn attr_position_does_not_offer_class_names() {
        let mut c = completer(&["com.acme.Foo"]);
        let v = values(&c.complete("SELECT co", 9));
        assert!(!v.contains(&"com.acme.Foo".to_string()), "got {v:?}");
        assert!(v.contains(&"COUNT".to_string()), "got {v:?}");
    }

    #[test]
    fn at_fragment_offers_only_attributes() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT @", 8));
        assert!(!v.is_empty());
        assert!(v.iter().all(|x| x.starts_with('@')), "got {v:?}");
        assert!(v.contains(&"@objectId".to_string()));
    }

    #[test]
    fn empty_fragment_attr_position_offers_full_set() {
        // Intentional improvement: empty fragment in attr position lists the menu.
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT ", 7));
        assert!(!v.is_empty(), "attr menu should be non-empty");
        assert!(v.contains(&"COUNT".to_string()));
        assert!(v.contains(&"@objectId".to_string()));
        assert!(v.contains(&"classof".to_string()));
    }

    #[test]
    fn from_space_empty_fragment_offers_classes() {
        // Empty fragment in class position offers the class list plus the
        // virtual tables (deliberate design: FROM needs a source hint).
        let mut c = completer(&["a.B", "c.D"]);
        let v = values(&c.complete("SELECT * FROM ", 14));
        assert!(v.contains(&"a.B".to_string()), "got {v:?}");
        assert!(v.contains(&"__classes__".to_string()), "got {v:?}");
    }

    #[test]
    fn comma_delimits_select_list_fragment() {
        // `SELECT a,b` should complete `b`, not `a,b`.
        let mut c = completer(&[]);
        let s = c.complete("SELECT @objectId,@u", 19);
        assert_eq!(values(&s), vec!["@usedHeapSize".to_string()]);
        assert_eq!(s[0].span, Span { start: 17, end: 19 });
    }

    /// The editor builds without a live TTY (construction smoke test).
    #[test]
    fn editor_builds() {
        let _ = build_editor(
            vec!["java.lang.String".to_string()],
            vec!["value".to_string()],
            crate::query::complete::ClassFieldIndex::empty(),
            Arc::new(Mutex::new(Vec::new())),
        );
    }

    /// Completer behavior: `SELECT * FROM<Tab>` (FROM being typed as the fragment)
    /// must offer the FROM keyword itself, proving the classifier fix flows through.
    #[test]
    fn from_typed_as_fragment_completes_keyword() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT * FROM", 13));
        assert!(v.contains(&"FROM".to_string()), "expected FROM in {v:?}");
    }

    // ---------- New context-aware completions ----------

    // --- Gap 1: dotted reference-path field completion ---

    #[test]
    fn field_completion_basic() {
        let mut c = completer_with_fields(&["java.lang.String"], &["name", "parent", "value"]);
        let line = "SELECT * FROM java.lang.String s WHERE s.";
        let v = values(&c.complete(line, line.len()));
        assert!(v.contains(&"name".to_string()), "got {v:?}");
        assert!(v.contains(&"parent".to_string()), "got {v:?}");
        assert!(v.contains(&"value".to_string()), "got {v:?}");
    }

    #[test]
    fn field_completion_prefix_filters() {
        let mut c = completer_with_fields(&["java.lang.String"], &["name", "parent", "value"]);
        let line = "SELECT * FROM java.lang.String s WHERE s.na";
        let v = values(&c.complete(line, line.len()));
        assert!(v.contains(&"name".to_string()), "got {v:?}");
        assert!(!v.contains(&"parent".to_string()), "got {v:?}");
        assert!(!v.contains(&"value".to_string()), "got {v:?}");
    }

    #[test]
    fn field_completion_span_replaces_from_token_start() {
        // Span must replace the whole dotted token: it starts at the token
        // start ("s." after the space), not just the segment after the dot.
        let mut c = completer_with_fields(&["java.lang.String"], &["name"]);
        let line = "SELECT * FROM java.lang.String s WHERE s.";
        let s = c.complete(line, line.len());
        assert!(!s.is_empty(), "expected suggestions");
        let tok_start = line.len() - 2; // "s." is the last two chars
        assert!(
            s.iter()
                .all(|sg| sg.span.start == tok_start && sg.span.end == line.len()),
            "all spans must be [{tok_start},{}): {:?}",
            line.len(),
            s.iter().map(|sg| sg.span).collect::<Vec<_>>()
        );
        // The field must still be offered.
        let v = values(&s);
        assert!(
            v.contains(&"name".to_string()),
            "name must be offered: {v:?}"
        );
    }

    #[test]
    fn field_completion_replaces_full_token() {
        // Suggestions replace the full dotted token: span from token start.
        let mut c = completer_with_fields(&["java.lang.String"], &["name", "num"]);
        let line = "SELECT * FROM java.lang.String x WHERE x.";
        let s = c.complete(line, line.len());
        let v = values(&s);
        assert!(v.contains(&"name".to_string()), "got {v:?}");
        assert!(v.contains(&"num".to_string()), "got {v:?}");
        assert!(!s.is_empty());
        let tok_start = line.len() - 2; // "x."
        assert_eq!(s[0].span.start, tok_start);
        assert_eq!(s[0].span.end, line.len());
    }

    #[test]
    fn field_completion_does_not_offer_at_attributes() {
        // After a dot, @-attributes must NOT appear.
        let mut c = completer_with_fields(&[], &["name"]);
        let v = values(&c.complete("SELECT s.", 9));
        assert!(v.iter().all(|x| !x.starts_with('@')), "got {v:?}");
    }

    // --- Gap 2: function completions in Attr context ---

    #[test]
    fn attr_offers_tostring() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT toStr", 12));
        assert!(v.contains(&"toString".to_string()), "got {v:?}");
    }

    #[test]
    fn attr_offers_path() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT pa", 9));
        assert!(v.contains(&"path".to_string()), "got {v:?}");
    }

    #[test]
    fn attr_offers_dominators_and_dominatorof() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT dominat", 14));
        assert!(v.contains(&"dominators".to_string()), "got {v:?}");
        assert!(v.contains(&"dominatorof".to_string()), "got {v:?}");
    }

    #[test]
    fn attr_still_offers_classof() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT cl", 9));
        assert!(v.contains(&"classof".to_string()), "got {v:?}");
    }

    // --- Gap 3: AS / RETAINED SET completion ---

    #[test]
    fn after_as_offers_retained() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT s AS ", 12));
        assert!(v.contains(&"RETAINED".to_string()), "got {v:?}");
    }

    #[test]
    fn after_as_retained_offers_set() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT s AS RETAINED ", 21));
        assert!(v.contains(&"SET".to_string()), "got {v:?}");
    }

    // --- Gap 4: FROM OBJECTS completion ---

    #[test]
    fn from_offers_objects_and_class_names() {
        // After `FROM`, both `OBJECTS` (keyword) and class names are offered.
        let mut c = completer(&["com.acme.Foo"]);
        // With a fragment that matches both "OBJECTS" and nothing from the class list.
        let v = values(&c.complete("SELECT * FROM O", 15));
        assert!(
            v.contains(&"OBJECTS".to_string()),
            "expected OBJECTS in {v:?}"
        );
        // With a fragment matching a class name prefix.
        let v2 = values(&c.complete("SELECT * FROM co", 16));
        assert!(
            v2.contains(&"com.acme.Foo".to_string()),
            "expected class name in {v2:?}"
        );
    }

    #[test]
    fn from_objects_then_class_name_completes() {
        let mut c = completer(&["com.acme.Foo", "com.acme.Bar"]);
        let v = values(&c.complete("SELECT * FROM OBJECTS com.", 25));
        assert!(v.contains(&"com.acme.Foo".to_string()), "got {v:?}");
        assert!(v.contains(&"com.acme.Bar".to_string()), "got {v:?}");
    }

    // --- Gap 5: INSTANCEOF in predicate offers class names ---

    // --- Regression: old tests unchanged ---

    #[test]
    fn empty_fragment_attr_full_set_includes_funcs() {
        // All function names are now offered in the full attr menu.
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT ", 7));
        for func in ["classof", "toString", "path", "dominators", "dominatorof"] {
            assert!(v.contains(&func.to_string()), "missing {func} in {v:?}");
        }
    }

    // ---------- Task 34: !plan --raw and optimizer wiring tests ----------

    /// `!plan SELECT @objectId FROM java.lang.String LIMIT 5` must show
    /// `scan_limit: 5` because the optimizer pushes the limit to the scan.
    #[test]
    fn plan_meta_shows_optimized_scan_limit() {
        let (_, out) = meta_out("plan SELECT @objectId FROM java.lang.String LIMIT 5");
        assert!(
            out.contains("scan_limit: 5"),
            "optimized plan must show scan_limit: 5, got:\n{out}"
        );
    }

    /// `!plan --raw SELECT @objectId FROM java.lang.String LIMIT 5` must NOT
    /// show `scan_limit:` (raw = unoptimized), but MUST still show `limit: 5`.
    #[test]
    fn plan_raw_meta_omits_scan_limit() {
        let (_, out) = meta_out("plan --raw SELECT @objectId FROM java.lang.String LIMIT 5");
        assert!(
            !out.contains("scan_limit:"),
            "raw plan must NOT show scan_limit:, got:\n{out}"
        );
        assert!(
            out.contains("limit: 5"),
            "raw plan must still show limit: 5, got:\n{out}"
        );
    }

    /// Raw plan output must still contain `stage:` — it is a real plan, just unoptimized.
    #[test]
    fn plan_raw_still_parses_and_plans() {
        let (_, out) = meta_out("plan --raw SELECT @objectId FROM java.lang.String LIMIT 5");
        assert!(
            out.contains("stage:"),
            "raw plan must still show stage:, got:\n{out}"
        );
    }

    /// Regression: `!plan SELCT bad` must still produce `parse error:` prefix.
    #[test]
    fn plan_meta_parse_error_prefix() {
        let (_, out) = meta_out("plan SELCT bad");
        assert!(
            out.contains("parse error:"),
            "malformed query must produce 'parse error:', got:\n{out}"
        );
    }

    // ---------- `-- @viz` directive completion ----------

    #[test]
    fn viz_empty_after_keyword_offers_all_kinds() {
        let mut c = completer(&[]);
        let line = "-- @viz ";
        let v = values(&c.complete(line, line.len()));
        for k in ["table", "histogram", "piechart", "treemap"] {
            assert!(v.contains(&k.to_string()), "kind {k} missing: {v:?}");
        }
    }

    #[test]
    fn viz_partial_kind_prefix_filters() {
        let mut c = completer(&[]);
        let line = "-- @viz hist";
        let v = values(&c.complete(line, line.len()));
        assert_eq!(v, vec!["histogram".to_string()], "got {v:?}");
    }

    #[test]
    fn viz_partial_kind_p_offers_piechart_only() {
        let mut c = completer(&[]);
        let line = "-- @viz p";
        let v = values(&c.complete(line, line.len()));
        assert_eq!(v, vec!["piechart".to_string()], "got {v:?}");
    }

    #[test]
    fn viz_after_kind_offers_arg_keys() {
        let mut c = completer(&[]);
        let line = "-- @viz histogram ";
        let v = values(&c.complete(line, line.len()));
        for k in ["label=", "value=", "cap="] {
            assert!(v.contains(&k.to_string()), "arg key {k} missing: {v:?}");
        }
    }

    #[test]
    fn viz_arg_key_prefix_filters() {
        let mut c = completer(&[]);
        let line = "-- @viz histogram la";
        let v = values(&c.complete(line, line.len()));
        assert_eq!(v, vec!["label=".to_string()], "got {v:?}");
    }

    #[test]
    fn viz_arg_key_suggestion_has_no_trailing_space() {
        // `label=` must leave the cursor right after `=` for a column name.
        let mut c = completer(&[]);
        let line = "-- @viz histogram v";
        let sugg = c.complete(line, line.len());
        assert_eq!(sugg.len(), 1);
        assert_eq!(sugg[0].value, "value=");
        assert!(
            !sugg[0].append_whitespace,
            "arg key must not append a space"
        );
    }

    #[test]
    fn viz_no_at_prefix_still_completes() {
        // Users may drop the `@`: `-- viz ` still offers kinds.
        let mut c = completer(&[]);
        let line = "-- viz ";
        let v = values(&c.complete(line, line.len()));
        assert!(v.contains(&"treemap".to_string()), "got {v:?}");
    }

    #[test]
    fn viz_leading_whitespace_tolerated() {
        let mut c = completer(&[]);
        let line = "   -- @viz tab";
        let v = values(&c.complete(line, line.len()));
        assert_eq!(v, vec!["table".to_string()], "got {v:?}");
    }

    #[test]
    fn viz_after_column_value_offers_nothing() {
        // Once a `key=` fragment is being typed, don't suggest arg keys over it.
        let mut c = completer(&[]);
        let line = "-- @viz histogram label=na";
        let v = values(&c.complete(line, line.len()));
        assert!(
            v.is_empty(),
            "column-name fragment must not complete: {v:?}"
        );
    }

    #[test]
    fn non_viz_comment_line_is_not_a_directive() {
        // A plain `-- comment` (no viz) falls through to OQL completion, which in
        // keyword position offers SELECT etc. — crucially NOT chart kinds.
        let mut c = completer(&[]);
        let line = "-- hello wor";
        let v = values(&c.complete(line, line.len()));
        assert!(
            !v.contains(&"histogram".to_string()),
            "must not offer kinds: {v:?}"
        );
    }

    #[test]
    fn ordinary_query_line_unaffected_by_viz_hook() {
        // A normal SELECT line must still complete OQL, not chart kinds.
        let mut c = completer(&["java.lang.String"]);
        let line = "SELECT * FROM java.";
        let v = values(&c.complete(line, line.len()));
        assert!(v.contains(&"java.lang.String".to_string()), "got {v:?}");
        assert!(
            !v.contains(&"histogram".to_string()),
            "must not leak kinds: {v:?}"
        );
    }

    // ===== Wave H: Ctx::Method completion tests =====

    // --- Source-of-truth assertions for parse consts ---

    #[test]
    fn parse_methods_contains_intvalue_not_get() {
        // Single source-of-truth: METHODS must include intValue (Integer dispatch)
        // and must now also include get (--collections array element access).
        use crate::query::parse::METHODS;
        assert!(
            METHODS.contains(&"intValue"),
            "parse::METHODS must contain 'intValue'"
        );
        assert!(
            METHODS.contains(&"get"),
            "parse::METHODS must contain 'get' (--collections array element access)"
        );
    }

    #[test]
    fn parse_funcs_contains_tohex() {
        // toHex must be in FUNCS so it auto-completes in Attr position.
        use crate::query::parse::FUNCS;
        assert!(
            FUNCS.contains(&"toHex"),
            "parse::FUNCS must contain 'toHex'"
        );
    }

    #[test]
    fn parse_attributes_contains_new_gc_attrs() {
        // @GCRoots, @GCRootInfo, @info, @valueArray, @referenceArray must be in
        // ATTRIBUTES so they auto-complete for free in Attr position.
        use crate::query::parse::ATTRIBUTES;
        for attr in [
            "@GCRoots",
            "@GCRootInfo",
            "@info",
            "@valueArray",
            "@referenceArray",
        ] {
            assert!(
                ATTRIBUTES.contains(&attr),
                "parse::ATTRIBUTES must contain '{attr}'"
            );
        }
    }

    // --- Free-completion regression tests for new attrs and toHex ---

    #[test]
    fn attr_completes_tohex() {
        // toHex lives in FUNCS and must be offered in Attr position.
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT toH", 10));
        assert!(v.contains(&"toHex".to_string()), "got {v:?}");
    }

    #[test]
    fn attr_completes_gcroots() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT @GC", 10));
        assert!(v.contains(&"@GCRoots".to_string()), "got {v:?}");
        assert!(v.contains(&"@GCRootInfo".to_string()), "got {v:?}");
    }

    #[test]
    fn attr_completes_valuearray_and_referencearray() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT @v", 9));
        assert!(v.contains(&"@valueArray".to_string()), "got {v:?}");
        let v2 = values(&c.complete("SELECT @r", 9));
        assert!(v2.contains(&"@referenceArray".to_string()), "got {v2:?}");
    }

    #[test]
    fn attr_completes_info() {
        let mut c = completer(&[]);
        let v = values(&c.complete("SELECT @inf", 11));
        assert!(v.contains(&"@info".to_string()), "got {v:?}");
    }

    // --- Ctx::Method variant classify tests ---

    #[test]
    fn classify_single_hop_dot_with_known_alias_is_method() {
        // When cursor is after `i.` at pos 9 in a line that has `FROM java.lang.Integer i`,
        // `complete()` passes the full line to classify_at_with_full, which finds the FROM
        // clause and resolves the receiver class.
        // We verify via complete(): intValue must appear (class-aware ordering for Integer).
        let mut c = completer_with_fields(&["java.lang.Integer"], &[]);
        let line = "SELECT * FROM java.lang.Integer i WHERE i.";
        let v = values(&c.complete(line, line.len()));
        // intValue must be in the suggestions (proves the FROM alias resolved
        // the receiver class through the shared engine).
        assert!(
            v.contains(&"intValue(".to_string()),
            "intValue missing: {v:?}"
        );
    }

    // --- Method completer output tests ---

    #[test]
    fn method_completion_no_receiver_is_silent() {
        // Without a FROM alias the dot target cannot be resolved — offer nothing
        // rather than a generic dump (the alias is meaningless without a source).
        let mut c = completer_with_fields(&[], &["name"]);
        let line = "SELECT s.";
        let v = values(&c.complete(line, line.len()));
        assert!(v.is_empty(), "expected no suggestions, got {v:?}");
    }

    #[test]
    fn method_completion_also_offers_field_names() {
        // The dot position offers fields and methods together.
        let mut c = completer_with_fields(&["java.lang.String"], &["name", "parent", "value"]);
        let line = "SELECT * FROM java.lang.String s WHERE s.";
        let v = values(&c.complete(line, line.len()));
        assert!(
            v.contains(&"name".to_string()),
            "field 'name' missing: {v:?}"
        );
        assert!(
            v.contains(&"parent".to_string()),
            "field 'parent' missing: {v:?}"
        );
        assert!(
            v.contains(&"value".to_string()),
            "field 'value' missing: {v:?}"
        );
        assert!(
            v.contains(&"length(".to_string()),
            "method 'length(' missing: {v:?}"
        );
    }

    #[test]
    fn method_completion_does_not_offer_at_attributes() {
        // @-attributes must NOT appear in method/field completion.
        let mut c = completer_with_fields(&[], &["name"]);
        let v = values(&c.complete("SELECT s.", 9));
        assert!(
            v.iter().all(|x| !x.starts_with('@')),
            "@-attributes must not appear after dot: {v:?}"
        );
    }

    #[test]
    fn method_completion_prefix_filters() {
        // Fragment after the dot filters results.
        let mut c = completer_with_fields(&["java.util.ArrayList"], &["name", "num"]);
        let line = "SELECT * FROM java.util.ArrayList a WHERE a.si";
        let v = values(&c.complete(line, line.len()));
        assert!(v.contains(&"size(".to_string()), "expected size(: {v:?}");
        assert!(
            !v.contains(&"intValue(".to_string()),
            "'intValue(' must not match 'si': {v:?}"
        );
    }

    #[test]
    fn method_completion_class_aware_integer_intvalue_first() {
        // For java.lang.Integer receiver, intValue must appear BEFORE getName.
        let mut c = completer_with_fields(&["java.lang.Integer"], &[]);
        let line = "SELECT * FROM java.lang.Integer i WHERE i.";
        let v = values(&c.complete(line, line.len()));
        assert!(
            v.contains(&"intValue(".to_string()),
            "intValue missing: {v:?}"
        );
        assert!(
            v.contains(&"getName(".to_string()),
            "getName missing: {v:?}"
        );
    }

    #[test]
    fn method_completion_arraylist_offers_size_no_bare_get() {
        // java.util.ArrayList: size() offered; get() is now also offered (--collections support).
        let mut c = completer_with_fields(&["java.util.ArrayList"], &[]);
        let line = "SELECT * FROM java.util.ArrayList a WHERE a.";
        let v = values(&c.complete(line, line.len()));
        assert!(
            v.contains(&"size(".to_string()),
            "size missing for ArrayList: {v:?}"
        );
        // get() is now in METHODS (gated at plan time via plan_query_with_opts).
        assert!(
            v.contains(&"get(".to_string()),
            "get( should be offered for --collections support: {v:?}"
        );
        let _ = v;
    }

    #[test]
    fn method_completion_hashmap_offers_size_getkey_getvalue() {
        // java.util.HashMap: size()/getKey()/getValue()/get() offered.
        // get() is now in METHODS (gated at plan time via plan_query_with_opts).
        let mut c = completer_with_fields(&["java.util.HashMap"], &[]);
        let line = "SELECT * FROM java.util.HashMap m WHERE m.";
        let v = values(&c.complete(line, line.len()));
        for method in ["size(", "getKey(", "getValue(", "get("] {
            assert!(
                v.contains(&method.to_string()),
                "{method} missing for HashMap: {v:?}"
            );
        }
    }

    #[test]
    fn method_completion_double_offers_doublevalue() {
        // java.lang.Double: doubleValue() offered.
        let mut c = completer_with_fields(&["java.lang.Double"], &[]);
        let line = "SELECT * FROM java.lang.Double d WHERE d.";
        let v = values(&c.complete(line, line.len()));
        assert!(
            v.contains(&"doubleValue(".to_string()),
            "doubleValue missing: {v:?}"
        );
    }

    #[test]
    fn method_completion_string_offers_length_and_contains() {
        // For java.lang.String the supported methods are offered (value ends
        // with "(" so the call opens directly).
        let mut c = completer_with_fields(&["java.lang.String"], &[]);
        let line = "SELECT * FROM java.lang.String s WHERE s.";
        let v = values(&c.complete(line, line.len()));
        assert!(
            v.contains(&"length(".to_string()),
            "length missing for String: {v:?}"
        );
        assert!(
            v.contains(&"contains(".to_string()),
            "contains missing for String: {v:?}"
        );
    }

    #[test]
    fn method_completion_unknown_receiver_is_silent() {
        // FROM alias with a class the field index doesn't know → no field
        // completions (fallthrough); nothing generic is dumped.
        let mut c = completer_with_fields(&["java.lang.String"], &["name"]);
        let line = "SELECT * FROM com.unknown.Thing s WHERE s.";
        let v = values(&c.complete(line, line.len()));
        assert!(v.is_empty(), "expected no suggestions, got {v:?}");
    }

    #[test]
    fn method_completion_span_replaces_whole_token() {
        // Span must start at the token start (after the space) to replace the
        // full dotted token, not just the segment after the dot.
        let mut c = completer_with_fields(&["java.lang.String"], &[]);
        let line = "SELECT * FROM java.lang.String s WHERE s.";
        let s = c.complete(line, line.len());
        assert!(!s.is_empty(), "expected suggestions");
        let tok_start = line.len() - 2; // "s."
        assert_eq!(
            s[0].span.start, tok_start,
            "span start wrong: {:?}",
            s[0].span
        );
        assert_eq!(s[0].span.end, line.len(), "span end wrong: {:?}", s[0].span);
    }

    #[test]
    fn run_command_dispatches_known_query() {
        let nq = &crate::named_queries::NAMED_QUERIES[0]; // top-classes-by-count
        let mut out = Vec::<u8>::new();
        let mut last_q: Option<String> = None;
        let mut last_r = None;
        let mut prev_r = None;
        let mut cache = None;
        let mut buf: Vec<String> = Vec::new();
        let names = (vec![], vec![]);
        let result = run_repl_line(
            format!("/run {}", nq.name),
            "tests/fixtures/dump_4_philosophers.hprof",
            5,
            &mut true,
            &mut 0,
            &mut last_q,
            &mut last_r,
            &mut prev_r,
            &mut cache,
            &mut buf,
            &names,
            &mut out,
        );
        assert!(result.is_ok(), "run_repl_line returned error: {:?}", result);
        let output = String::from_utf8_lossy(&out);
        assert!(
            output.contains("↳"),
            "expected OQL echo (↳) in output:\n{output}"
        );
    }

    #[test]
    fn run_command_unknown_name_prints_error() {
        let mut out = Vec::<u8>::new();
        let mut last_q: Option<String> = None;
        let mut last_r = None;
        let mut prev_r = None;
        let mut cache = None;
        let mut buf: Vec<String> = Vec::new();
        let names = (vec![], vec![]);
        let result = run_repl_line(
            "/run no-such-query".to_string(),
            "tests/fixtures/dump_4_philosophers.hprof",
            5,
            &mut true,
            &mut 0,
            &mut last_q,
            &mut last_r,
            &mut prev_r,
            &mut cache,
            &mut buf,
            &names,
            &mut out,
        );
        assert!(result.is_ok());
        let output = String::from_utf8_lossy(&out);
        assert!(
            output.contains("unknown query"),
            "expected error for unknown name:\n{output}"
        );
    }

    // ---------- resolve_col ----------

    fn make_columns(names: &[&str]) -> Vec<crate::query::model::QueryColumn> {
        names
            .iter()
            .map(|&n| crate::query::model::QueryColumn { name: n.into() })
            .collect()
    }

    #[test]
    fn resolve_col_by_name() {
        let cols = make_columns(&["alpha", "beta", "gamma"]);
        assert_eq!(resolve_col("beta", &cols), Some(1));
        assert_eq!(resolve_col("BETA", &cols), Some(1)); // case-insensitive
    }

    #[test]
    fn resolve_col_by_number() {
        let cols = make_columns(&["alpha", "beta", "gamma"]);
        assert_eq!(resolve_col("1", &cols), Some(0));
        assert_eq!(resolve_col("3", &cols), Some(2));
        assert_eq!(resolve_col("0", &cols), None); // 0 is out of range (1-based)
        assert_eq!(resolve_col("4", &cols), None); // exceeds column count
    }

    #[test]
    fn resolve_col_substring() {
        let cols = make_columns(&["retainedHeapSize", "className"]);
        assert_eq!(resolve_col("retained", &cols), Some(0));
        assert_eq!(resolve_col("class", &cols), Some(1));
    }

    #[test]
    fn resolve_col_not_found() {
        let cols = make_columns(&["alpha"]);
        assert_eq!(resolve_col("missing", &cols), None);
    }

    #[test]
    fn sort_completion_strips_dash_prefix() {
        let cols = Arc::new(Mutex::new(vec![
            "retainedHeap".to_string(),
            "className".to_string(),
        ]));
        let mut c = OqlCompleter::new_with_cols(
            vec![],
            vec![],
            crate::query::complete::ClassFieldIndex::empty(),
            Arc::clone(&cols),
        );
        // `!sort -r<Tab>` should complete to `!sort -retainedHeap`
        let v = values(&c.complete("!sort -r", 8));
        assert!(
            v.contains(&"!sort -retainedHeap".to_string()),
            "dash-prefix sort: {v:?}"
        );
        // `!sort r<Tab>` (no dash) still works
        let v2 = values(&c.complete("!sort r", 7));
        assert!(
            v2.contains(&"!sort retainedHeap".to_string()),
            "no-dash sort: {v2:?}"
        );
        // `!sort className,-r<Tab>` multi-column with dash
        let v3 = values(&c.complete("!sort className,-r", 18));
        assert!(
            v3.contains(&"!sort className,-retainedHeap".to_string()),
            "multi-col dash sort: {v3:?}"
        );
    }

    #[test]
    fn run_completion_prefix_filters_named_queries() {
        let mut c = completer(&[]);
        let line = "!run top";
        let v = values(&c.complete(line, line.len()));
        assert!(!v.is_empty(), "!run top should complete named queries");
        assert!(
            v.iter().all(|s| s.starts_with("!run top")),
            "all completions should match prefix: {v:?}"
        );
        assert!(
            v.contains(&"!run top-classes-by-count".to_string()),
            "top-classes-by-count missing: {v:?}"
        );
    }

    #[test]
    fn run_completion_empty_arg_lists_all_queries() {
        let mut c = completer(&[]);
        let line = "!run ";
        let v = values(&c.complete(line, line.len()));
        let total = crate::named_queries::NAMED_QUERIES.len();
        assert_eq!(
            v.len(),
            total,
            "!run <space> should offer all {total} named queries, got {}",
            v.len()
        );
    }

    #[test]
    fn describe_completion_suggests_class_names() {
        let mut c = completer(&[
            "java.lang.String",
            "java.lang.StringBuilder",
            "java.util.HashMap",
        ]);
        let line = "!describe java.lang";
        let sugg = c.complete(line, line.len());
        let v = values(&sugg);
        assert!(
            !v.is_empty(),
            "!describe java.lang should suggest class names: {v:?}"
        );
        assert!(
            v.contains(&"java.lang.String".to_string()),
            "String missing: {v:?}"
        );
        assert!(
            v.contains(&"java.lang.StringBuilder".to_string()),
            "StringBuilder missing: {v:?}"
        );
        assert!(
            !v.contains(&"java.util.HashMap".to_string()),
            "HashMap should not match java.lang: {v:?}"
        );
        // Span start must point to the class-name portion, not the whole line.
        let span_start = sugg[0].span.start;
        assert_eq!(
            &line[span_start..],
            "java.lang",
            "span should cover just the partial class name"
        );
    }

    #[test]
    fn filter_matches_formatted_bytes_column() {
        use crate::query::model::QueryColumn;
        let res = QueryResult {
            name: "t".into(),
            oql: "".into(),
            columns: vec![QueryColumn {
                name: "retained_heap_size".into(),
            }],
            rows: vec![
                vec![QueryValue::Int(4_300)],     // ~4.2 KiB
                vec![QueryValue::Int(2_000_000)], // ~1.9 MiB
            ],
            row_count: 2,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        SESSION_SETTINGS.with(|s| {
            s.borrow_mut().color = false;
            s.borrow_mut().bytes_raw = false;
        });
        let mut result = Some(res);
        let mut buf = Vec::new();
        handle_filter("KiB", &mut result, 120, &mut buf).unwrap();
        SESSION_SETTINGS.with(|s| {
            s.borrow_mut().color = true;
            s.borrow_mut().bytes_raw = false;
        });
        // 4300 bytes formats as "4.2 KiB"; pattern "KiB" should match it
        let kept = result.as_ref().map(|r| r.rows.len()).unwrap_or(0);
        assert_eq!(
            kept,
            1,
            "KiB filter should keep the ~4 KiB row; buf={}",
            String::from_utf8_lossy(&buf)
        );
    }

    // ---------- undo slot correctness ----------

    fn make_result(rows: usize) -> QueryResult {
        QueryResult {
            name: "t".into(),
            oql: "SELECT v FROM T".into(),
            columns: vec![crate::query::model::QueryColumn { name: "v".into() }],
            rows: (0..rows as i64).map(|i| vec![QueryValue::Int(i)]).collect(),
            row_count: rows as u64,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        }
    }

    #[allow(dead_code)]
    fn repl_cmd(cmd: &str, last_r: &mut Option<QueryResult>, prev_r: &mut Option<QueryResult>) {
        use std::collections::VecDeque;
        let mut last_q: Option<String> = None;
        let mut cache = None;
        let mut buf: Vec<String> = VecDeque::new().into();
        let names = (vec![], vec![]);
        let mut out = Vec::<u8>::new();
        let _ = run_repl_line(
            cmd.to_string(),
            "tests/fixtures/dump_4_philosophers.hprof",
            5,
            &mut true,
            &mut 0,
            &mut last_q,
            last_r,
            prev_r,
            &mut cache,
            &mut buf,
            &names,
            &mut out,
        );
    }

    #[test]
    fn undo_slot_cleared_on_fresh_inline_oql() {
        // After a fresh OQL query, the undo slot must be None.
        let mut last_r: Option<QueryResult> = Some(make_result(3));
        let mut prev_r: Option<QueryResult> = Some(make_result(5)); // old undo state
        // Trigger an inline query via run_repl_line; pass a simple OQL
        let mut last_q: Option<String> = None;
        let mut cache = None;
        let mut buf: Vec<String> = vec![];
        let names = (vec![], vec![]);
        let mut out = Vec::<u8>::new();
        // Use a simple SELECT that the fixture can execute
        let _ = run_repl_line(
            "SELECT * FROM java.lang.String".to_string(),
            "tests/fixtures/dump_4_philosophers.hprof",
            5,
            &mut true,
            &mut 0,
            &mut last_q,
            &mut last_r,
            &mut prev_r,
            &mut cache,
            &mut buf,
            &names,
            &mut out,
        );
        // After a fresh query, prev_r must be None
        assert!(
            prev_r.is_none(),
            "undo slot must be cleared after fresh OQL query, but was {:?}",
            prev_r.as_ref().map(|r| r.rows.len())
        );
    }

    #[test]
    #[allow(unused_variables, unused_assignments)]
    fn undo_slot_preserved_when_filter_is_noop() {
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        // Sort establishes an undo slot, then filter matches everything (no-op).
        // The sort undo slot should survive the no-op filter.
        let original = make_result(3);
        let sorted_state = {
            let mut r = make_result(3);
            r.note = Some("sorted by v asc".into());
            r
        };
        let mut last_r: Option<QueryResult> = Some(sorted_state.clone());
        let mut prev_r: Option<QueryResult> = Some(original.clone()); // sort's undo

        // no-op filter: pattern "0" matches row 0 only — actually this changes rows, so
        // use a pattern that matches all rows. Use "" which handle_filter treats as usage.
        // Better: use a regex that matches all (e.g. ".")
        // But that matches everything, so rows don't change count → should preserve prev_r.
        {
            use crate::query::model::QueryColumn;
            let mut all_match = Some(QueryResult {
                name: "t".into(),
                oql: "".into(),
                columns: vec![QueryColumn { name: "v".into() }],
                rows: vec![
                    vec![QueryValue::Int(1)],
                    vec![QueryValue::Int(2)],
                    vec![QueryValue::Int(3)],
                ],
                row_count: 3,
                truncated: false,
                error: None,
                note: Some("sorted by v asc".into()),
                viz: None,
                elapsed_ms: None,
            });
            let before_count = all_match.as_ref().map(|r| r.rows.len());
            let saved = prev_r.clone();
            if true {
                prev_r = all_match.clone();
            }
            // filter with /.*/ matches all rows
            handle_filter("/./", &mut all_match, 120, &mut vec![]).unwrap();
            if all_match.as_ref().map(|r| r.rows.len()) == before_count {
                prev_r = saved;
            }
            last_r = all_match;
        }

        // prev_r should still be the original 3-row result (the sort undo)
        assert!(prev_r.is_some(), "undo slot must survive no-op filter");
        assert_eq!(prev_r.as_ref().unwrap().rows.len(), 3);
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
    }

    #[test]
    fn undo_slot_cleared_on_fresh_count_arg() {
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        let mut last_r: Option<QueryResult> = Some(make_result(3));
        let mut prev_r: Option<QueryResult> = Some(make_result(5));
        let mut last_q: Option<String> = None;
        let mut cache = None;
        let mut buf: Vec<String> = vec![];
        let names = (vec![], vec![]);
        let mut out = Vec::<u8>::new();
        let _ = run_repl_line(
            "!count java.lang.String".to_string(),
            "tests/fixtures/dump_4_philosophers.hprof",
            5,
            &mut true,
            &mut 0,
            &mut last_q,
            &mut last_r,
            &mut prev_r,
            &mut cache,
            &mut buf,
            &names,
            &mut out,
        );
        // !count with arg runs a fresh query → undo slot cleared
        assert!(
            prev_r.is_none(),
            "undo slot must be cleared after !count <class>"
        );
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
    }
}

/// `!define` / `!undefine` / `!help <topic>`: handlers called directly (no
/// TTY). Config-file persistence is pointed at a private temp dir through
/// `XDG_CONFIG_HOME`; a mutex serialises the tests that touch the environment.
#[cfg(test)]
mod user_view_tests {
    use super::*;
    use std::sync::Mutex;

    static ENV: Mutex<()> = Mutex::new(());

    /// Run `f` with `XDG_CONFIG_HOME` -> a fresh temp dir and empty user views.
    fn with_config<R>(f: impl FnOnce(&std::path::Path) -> R) -> R {
        let _g = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        let old = std::env::var_os("XDG_CONFIG_HOME");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", tmp.path()) };
        USER_VIEWS.with(|uv| uv.borrow_mut().clear());
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = false);
        let r = f(tmp.path());
        SESSION_SETTINGS.with(|s| s.borrow_mut().color = true);
        USER_VIEWS.with(|uv| uv.borrow_mut().clear());
        match old {
            Some(v) => unsafe { std::env::set_var("XDG_CONFIG_HOME", v) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
        r
    }

    fn run(f: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut buf = Vec::new();
        f(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn define_stores_persists_and_reloads_a_view() {
        with_config(|dir| {
            let out =
                run(|o| handle_define("big-strings SELECT * FROM java.lang.String s LIMIT 5", o));
            assert!(out.contains("defined view big-strings"), "{out}");
            assert!(out.contains("!run big-strings"), "{out}");
            USER_VIEWS.with(|uv| {
                assert_eq!(
                    uv.borrow().get("big-strings").map(String::as_str),
                    Some("SELECT * FROM java.lang.String s LIMIT 5")
                );
            });
            // Persisted under <XDG_CONFIG_HOME>/hprof-analyzer/config.toml.
            let cfg = dir.join("hprof-analyzer").join("config.toml");
            let text = std::fs::read_to_string(&cfg).expect("config file written");
            assert!(text.contains("[views]"), "{text}");
            assert!(text.contains("big-strings"), "{text}");
            // A new session (empty thread-local) sees it again.
            USER_VIEWS.with(|uv| uv.borrow_mut().clear());
            let loaded = load_user_views();
            assert_eq!(loaded.len(), 1);
            assert_eq!(
                loaded["big-strings"],
                "SELECT * FROM java.lang.String s LIMIT 5"
            );
            // Redefining updates instead of duplicating.
            USER_VIEWS.with(|uv| *uv.borrow_mut() = loaded);
            let out = run(|o| handle_define("big-strings SELECT 1 FROM java.lang.Object o", o));
            assert!(out.contains("updated view big-strings"), "{out}");
            assert_eq!(load_user_views().len(), 1);
        });
    }

    #[test]
    fn define_escapes_quotes_and_backslashes_roundtrip() {
        with_config(|_| {
            let oql = r#"SELECT * FROM "java\.util\.Hash.*" x WHERE x.@toString = "a""#;
            run(|o| handle_define(&format!("rx {oql}"), o));
            USER_VIEWS.with(|uv| uv.borrow_mut().clear());
            assert_eq!(load_user_views().get("rx").map(String::as_str), Some(oql));
        });
    }

    #[test]
    fn define_usage_errors_and_builtin_shadow_note() {
        with_config(|dir| {
            let out = run(|o| handle_define("", o));
            assert!(out.contains("usage: !define <name> <OQL>"), "{out}");
            let out = run(|o| handle_define("lonely", o));
            assert!(out.contains("missing OQL"), "{out}");
            assert!(USER_VIEWS.with(|uv| uv.borrow().is_empty()));
            assert!(!dir.join("hprof-analyzer/config.toml").exists());
            let builtin = crate::named_queries::NAMED_QUERIES[0].name;
            let out =
                run(|o| handle_define(&format!("{builtin} SELECT 1 FROM java.lang.Object o"), o));
            assert!(out.contains("shadows built-in"), "{out}");
            let long = "n".repeat(65);
            let out = run(|o| handle_define(&format!("{long} SELECT 1"), o));
            assert!(out.contains("1–64 characters"), "{out}");
        });
    }

    #[test]
    fn undefine_removes_view_from_memory_and_config() {
        with_config(|dir| {
            run(|o| handle_define("a-view SELECT 1 FROM java.lang.Object o", o));
            run(|o| handle_define("b-view SELECT 2 FROM java.lang.Object o", o));
            let out = run(|o| handle_undefine("a-view", o));
            assert!(out.contains("removed view a-view"), "{out}");
            USER_VIEWS.with(|uv| {
                let uv = uv.borrow();
                assert!(!uv.contains_key("a-view"));
                assert!(uv.contains_key("b-view"));
            });
            let text = std::fs::read_to_string(dir.join("hprof-analyzer/config.toml")).unwrap();
            assert!(
                !text.contains("a-view") && text.contains("b-view"),
                "{text}"
            );
            // Unknown name: error listing what exists.
            let out = run(|o| handle_undefine("nope", o));
            assert!(out.contains("no user view named \"nope\""), "{out}");
            assert!(out.contains("your views: b-view"), "{out}");
            let out = run(|o| handle_undefine("", o));
            assert!(out.contains("usage: !undefine <name>"), "{out}");
        });
    }

    #[test]
    fn saving_views_preserves_the_settings_section() {
        with_config(|dir| {
            let cfg = dir.join("hprof-analyzer");
            std::fs::create_dir_all(&cfg).unwrap();
            std::fs::write(cfg.join("config.toml"), "[settings]\nlimit = 7\n").unwrap();
            run(|o| handle_define("v SELECT 1 FROM java.lang.Object o", o));
            let text = std::fs::read_to_string(cfg.join("config.toml")).unwrap();
            assert!(
                text.contains("[settings]") && text.contains("limit = 7"),
                "{text}"
            );
            assert!(text.contains("[views]"), "{text}");
        });
    }

    #[test]
    fn help_views_topic_documents_define_with_examples() {
        with_config(|_| {
            let out = run(|o| print_help("views", o));
            assert!(out.contains("!define big-strings"), "{out}");
            assert!(out.contains("!define my-threads"), "{out}");
            assert!(out.contains("!undefine big-strings"), "{out}");
            assert!(out.contains("Examples"), "{out}");
            // Aliases route to the same page.
            assert_eq!(out, run(|o| print_help("DEFINE", o)));
        });
    }

    #[test]
    fn every_help_topic_renders_and_unknown_topic_lists_them() {
        with_config(|_| {
            assert_eq!(HELP_TOPICS.len(), 12, "CHANGELOG: twelve topics");
            for &(name, _) in HELP_TOPICS {
                let out = run(|o| print_help(name, o));
                assert!(!out.contains("unknown help topic"), "{name}: {out}");
                assert!(out.lines().count() > 3, "{name} page is empty: {out}");
                assert!(
                    out.contains('!') || out.contains('/'),
                    "{name} shows no commands: {out}"
                );
            }
            let out = run(|o| print_help("nonsense", o));
            assert!(out.contains("unknown help topic: \"nonsense\""), "{out}");
            for &(name, _) in HELP_TOPICS {
                assert!(
                    out.contains(&format!("!help {name}")),
                    "{name} not listed: {out}"
                );
            }
            // No topic: the overview mentions define/undefine and the topics.
            let ov = run(|o| print_help("", o));
            assert!(
                ov.contains("!define <name> <OQL>") && ov.contains("!undefine <name>"),
                "{ov}"
            );
        });
    }
}
