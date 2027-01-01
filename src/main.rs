//! CLI entry point and two-pass orchestration for the HPROF heap-dump analyzer.
//!
//! The default (no-subcommand) form sniffs the positional input: a `.hprof`,
//! `.hprof.gz`, `.tar.gz`, or `.tgz` dump (or HPROF magic) runs the analyze
//! pipeline, anything else is re-rendered as a saved Report JSON. Named
//! subcommands: `compare mat` (MAT export vs our
//! JSON) / `compare reports` (cross-dump growth), `completions` (shell completion
//! scripts), and `dev` (diagnostics).
//!
//! The analyze pipeline runs: pass1 (scan) -> pass2 (build graph) -> compress
//! cold arrays -> rpo DFS -> inbound CSR -> dominators -> retained -> build_model
//! -> render. Allocation/free/compress ordering here is load-bearing for the
//! peak-RSS budget on multi-GB dumps; see the inline notes before changing it.

use hprof_analyzer::bitset;
use hprof_analyzer::chunkvec;
use hprof_analyzer::classify;
use hprof_analyzer::collection_config;
use hprof_analyzer::cvec;
mod diff;
mod diff_reports;
use hprof_analyzer::dominator;
mod html;
mod mat;
use hprof_analyzer::md;
use hprof_analyzer::named_queries;
use hprof_analyzer::opts;
use hprof_analyzer::pass1;
use hprof_analyzer::pass2;
use hprof_analyzer::progress;
use hprof_analyzer::query;
use hprof_analyzer::reader;
use hprof_analyzer::report;
use hprof_analyzer::retained;
use hprof_analyzer::rpo_dfs;
use hprof_analyzer::run_oql;
mod serve;
use hprof_analyzer::source;
use hprof_analyzer::sweep;
use hprof_analyzer::trace;
#[allow(unused_imports)] // used by the `mat` module (crate::types)
use hprof_analyzer::types;
use hprof_analyzer::unreachable_retained;
mod update;
use hprof_analyzer::vbyte;

use std::io::IsTerminal;
use std::{io, process, time::Instant};

use opts::{AnalyzeOptions, DEFAULT_QUERY_PATH_DEPTH, DetailLevel, OutputFormat};
use pass1::Pass1;
use run_oql::{NoClassIndex, RetainedEdgeStructs, query_uses_edges, run_oql_escalated};

/// clap `value_parser` for `--query-path-depth`: reject `0` (and non-numeric
/// input) with an actionable message. `usize`'s parser already rejects negative
/// and non-numeric values; we add the `> 0` guard on top.
fn parse_query_path_depth(s: &str) -> Result<usize, String> {
    let n: usize = s
        .parse()
        .map_err(|_| format!("`{s}` is not a valid non-negative integer for --query-path-depth"))?;
    if n == 0 {
        return Err(
            "--query-path-depth must be > 0 (bounded path walks need at least one hop)".into(),
        );
    }
    Ok(n)
}

use clap::{CommandFactory, Parser, Subcommand, ValueEnum, ValueHint, builder::PossibleValue};
use clap_complete::Shell;

/// Analyze a heap dump or re-render a saved report. The input is sniffed:
/// a `.hprof`, `.hprof.gz`, `.tar.gz`, or `.tgz` dump (or any file starting
/// with the HPROF magic) runs the full analysis pipeline; anything else is
/// treated as a saved Report JSON and re-rendered.
#[derive(Parser)]
#[command(
    name = "hprof-analyzer",
    version,
    about = "Analyze Java HPROF heap dumps (Eclipse MAT parity)",
    long_about = "A fast, low-memory analyzer for Java HPROF heap dumps.\n\n\
        Give it a heap dump and it parses the dump in a few streaming passes and \
        emits static reports that replicate three Eclipse MAT views: System \
        Overview, Leak Suspects, and Top Consumers, plus a Threads overview and \
        some extended collection views. Give it a saved Report JSON instead and \
        it re-renders that report without re-parsing the dump. Reports render as \
        plain Markdown, Markdown with ASCII graphs, self-contained HTML, or \
        machine-readable JSON.",
    after_help = "EXAMPLES:\n  \
        hprof-analyzer heap.hprof                         # Markdown to stdout\n  \
        hprof-analyzer heap.hprof report.html             # HTML (format from .html)\n  \
        hprof-analyzer heap.hprof report.json             # JSON (format from .json)\n  \
        hprof-analyzer heap.hprof -f md-graphs            # Markdown + ASCII graphs\n  \
        hprof-analyzer report.json report.html            # re-render saved JSON to HTML\n  \
        hprof-analyzer query heap.hprof --query 'SELECT COUNT(*) FROM java.lang.String'  # ad-hoc OQL\n  \
        hprof-analyzer query heap.hprof --repl            # interactive OQL shell\n  \
        hprof-analyzer heap.hprof out.html --query-file q.oql       # queries folded into a report\n  \
        hprof-analyzer compare reports r1.json r2.json [r3.json …]  # cross-dump growth diff\n  \
        hprof-analyzer completions zsh > _hprof-analyzer  # shell completions\n\n\
        OQL grammar, the -- @viz chart directive, and the --query= equals-form\n  \
        gotcha are documented in docs/OQL.md.\n\n\
        Install zsh completions:\n  \
        hprof-analyzer completions zsh > \"${fpath[1]}/_hprof-analyzer\"\n  \
        Then start a new shell (or run: exec zsh) for completions to take effect.\n\n\
        DUMPS STILL BEING WRITTEN:\n  \
        A dump that changes during the analysis (or was modified moments ago and\n  \
        is empty or ends early) is waited for until it has not changed for\n  \
        HPROF_DUMP_STABLE_QUIET_MS (default 10000), then analyzed again; after\n  \
        HPROF_DUMP_STABLE_MAX_MS (default 3600000) of changes it gives up.\n\n\
        EXIT CODES:\n  \
        0   success\n  \
        1   error (invalid or unreadable dump, write failure, …)\n  \
        2   invalid command-line arguments\n  \
        75  the dump was still being written when the wait gave up (retry later)",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// A `.hprof`, `.hprof.gz`, `.hprof.tar.gz`, `.tar.gz`, or `.tgz` heap dump
    /// to analyze, or a saved Report JSON (or `.json.gz`, or `-` for stdin) to
    /// re-render. Required when no subcommand is given.
    #[arg(value_hint = ValueHint::FilePath)]
    input: Option<String>,

    /// Output path; writes to stdout when omitted. A `.gz` suffix writes
    /// gzip-compressed. When `--format` is not given, the format is inferred
    /// from this path's extension (.html/.htm, .json[.gz], .md).
    #[arg(value_hint = ValueHint::AnyPath)]
    output: Option<String>,

    /// Report output format. Overrides the extension-inferred format;
    /// defaults to Markdown when neither is given.
    #[arg(short, long, value_enum)]
    format: Option<FormatArg>,

    /// Output-size detail preset. `default` reproduces the historical caps;
    /// `minimal` shrinks and `max` expands every per-analysis output cap
    /// (leak-suspect children, dominator subtree, alloc sites, thread
    /// locals, top consumers). Ignored when re-rendering a saved report.
    #[arg(long, value_enum, default_value_t = DetailLevel::Default)]
    detail: DetailLevel,

    /// Log per-phase timing (and RSS on Linux) to stderr.
    #[arg(short, long)]
    verbose: bool,

    /// Print resident-set size (RSS) at each labeled pipeline stage to stderr,
    /// as `[trace-rss] <stage> RSS=N MB (peak N MB)`. Linux reads VmHWM for the
    /// peak; use it to pinpoint which stage drives the memory high-water mark.
    /// Analyze-only.
    #[arg(long)]
    trace_rss: bool,

    /// Write a performance profile of the analysis to PATH (JSON) and print a
    /// summary to stderr: per sub-phase wall time, CPU share (CPU-bound vs
    /// waiting on I/O), bytes read (a full re-scan of the dump shows up here),
    /// RSS, and how much each step raised peak RSS, plus which step set the
    /// peak. Built on the HPROF_TIMING phase markers and --trace-rss probes;
    /// costs nothing when off. Analyze-only.
    #[arg(long, value_name = "PATH")]
    perf_report: Option<std::path::PathBuf>,

    /// Show a live progress line on stderr. `auto` (default) enables it only
    /// when stderr is a terminal and --verbose is not set.
    #[arg(long, value_enum, default_value_t = ProgressWhen::Auto)]
    progress: ProgressWhen,

    /// Compute approximate duplicate-object analysis: finds content-identical
    /// `java.lang.String` values and content-identical primitive arrays
    /// (byte[], int[], etc.), then reports wasted bytes and top offenders.
    /// Hashes content to 64 bits — never retains the raw data, so RSS stays
    /// bounded. Adds a few extra heap-file scans; off by default. Analyze-only.
    #[arg(long)]
    find_duplicates: bool,

    /// Compute container attribution by holder Class#field (opt-in; adds
    /// ~300MB peak RSS). Analyze-only.
    #[arg(long)]
    collections: bool,

    /// Path to a TOML file defining custom collection handlers.
    /// Auto-discovers .hprof-analyzer.toml (CWD) or $HOME/.config/hprof-analyzer/collections.toml.
    #[arg(long, value_name = "PATH")]
    collection_config: Option<std::path::PathBuf>,

    /// Define an ad hoc class category without a config file, e.g.
    /// --category application=com.mycompany. (repeatable). Classes are
    /// classified by first-matching prefix, checked in the order these
    /// flags are given, BEFORE any [[category]] entries from
    /// --category-config and before the built-in `framework`/`jdk`
    /// categories. A class matching nothing is reported under `other`.
    #[arg(long = "category", value_name = "NAME=PREFIX")]
    category: Vec<String>,

    /// Path to a TOML file with [[category]] entries (same
    /// .hprof-analyzer.toml file [[collection]]/[[query]] entries live in;
    /// auto-discovered the same way when this flag is omitted). See
    /// --category for the ad hoc single-flag alternative.
    #[arg(long, value_name = "PATH")]
    category_config: Option<std::path::PathBuf>,

    /// Run an OQL query against the heap and include results in the report.
    /// May be repeated. Example: --query "SELECT * FROM java.lang.String".
    /// To embed a `-- @viz` chart directive, use the attached equals form so
    /// the leading `--` is not read as a flag: --query="-- @viz histogram
    /// <newline> SELECT ...". See docs/OQL.md for the full grammar.
    #[arg(long = "query", value_name = "OQL")]
    query: Vec<String>,

    /// Read one OQL query per non-empty line from a file (lines starting with
    /// `#` are comments; a `-- @viz` line attaches to the next query).
    #[arg(long = "query-file", value_name = "PATH", value_hint = ValueHint::FilePath)]
    query_file: Option<String>,

    /// Max hops for OQL `path(a, b)` bounded walks (must be > 0).
    #[arg(long = "query-path-depth", value_name = "N", default_value_t = DEFAULT_QUERY_PATH_DEPTH, value_parser = parse_query_path_depth)]
    query_path_depth: usize,

    /// Make this run leave a query-ready disk cache next to the dump
    /// (`<dump>.hprof-cache/`), so later `query` / REPL / MCP queries on the
    /// same dump start from it instead of re-parsing (seconds instead of
    /// minutes). The report and any `--query` results come from that same
    /// single parse. Uses the cached analysis pipeline (as `heap report`), so
    /// `--mat`, `--obj-graph`, `--dev`/`--bundle-path` are not available with
    /// it. See docs/QUERY-CACHE.md. Analyze-only.
    #[arg(long)]
    cache: bool,

    /// Cap on captured reference-path edges for OQL queries that walk fields
    /// (`n.key.value`, `n.val.cache.store.@retainedHeapSize`, ...). Unlimited by
    /// default: edges are captured by field NAME across all classes, so a finite
    /// default silently starved real dumps (e.g. 200M+ `HashMap$Node` objects
    /// exhaust any small cap and later paths read `null`). Memory grows ~12
    /// bytes per edge; set N to bound it (results are then flagged truncated),
    /// or `unlimited`. Also: env HPROF_REFWALK_EDGE_CAP.
    #[arg(long = "refwalk-edge-cap", value_name = "N|unlimited", global = true, value_parser = hprof_analyzer::query::parse_cap)]
    refwalk_edge_cap: Option<usize>,

    /// Cap on String instances captured while decoding `toString(...)` in OQL.
    /// Unlimited by default (~25 bytes per captured String plus decoded text
    /// while decoding; ~10 GB extra on a dump with 50M Strings). Set N to bound
    /// RSS; Strings past the cap are then recovered only for the paths a query
    /// walks. Also: env HPROF_STRING_VALUES_CAP.
    #[arg(long = "string-values-cap", value_name = "N|unlimited", global = true, value_parser = hprof_analyzer::query::parse_cap)]
    string_values_cap: Option<usize>,

    /// Restrict OQL results to GC-reachable objects (Eclipse MAT parity). Off by
    /// default for analyze so the report stays byte-identical; opt in to prune
    /// unreachable objects from `--query` results.
    #[arg(long)]
    reachable_only: bool,

    /// Store field-name labels on forward edges so that leak-suspect
    /// "path to GC roots" steps show `ParentClass.fieldName → ChildClass`.
    /// Gated (off by default): adds ~2 bytes per reference edge in the heap
    /// (~100–500 MB extra RSS for large dumps). Analyze-only.
    #[arg(long)]
    ref_paths: bool,

    /// Collect per-class reference-field statistics: for the top-50 most
    /// common classes by instance count, report total non-null ref counts and
    /// sum of retained sizes for their pointees. Adds one O(n) pass.
    #[arg(long)]
    field_stats: bool,

    /// How many histogram rows (sorted by retained desc) get an expandable
    /// GC-root path in the report. Default 20; use 0 to disable. Overrides
    /// the value set by --detail. Analyze-only.
    #[arg(long, value_name = "N")]
    hist_root_path_top: Option<usize>,

    /// Enable all heavy opt-in analyses: equivalent to passing
    /// --obj-graph --collections --find-duplicates together.
    /// Adds ~330 MB peak RSS on large dumps (--obj-graph ~30 MB,
    /// --collections ~300 MB). --ref-paths is excluded because it can add
    /// 100–500 MB on top; pass it separately when field-name labels are needed.
    /// Analyze-only.
    #[arg(long)]
    full_analysis: bool,

    /// Capture the outbound-reference graph and dominator subtree for the top
    /// retained objects. Enables the interactive Object Graph Explorer (outbound
    /// refs, inbound refs, GC-root path, dominator drill-down) in the HTML report.
    /// Adds ~1–3 MB to the report; ~30 MB peak RSS freed after analysis.
    /// Implied by --full-analysis. Analyze-only.
    ///
    /// Optional value controls the edge capture tier:
    ///   --obj-graph          → small  (100 edges/obj, ~1–3 MB delta)
    ///   --obj-graph=medium   → medium (150 edges/obj, ~2–5 MB delta)
    ///   --obj-graph=large    → large  (300 edges/obj, ~5–15 MB delta)
    #[arg(long, num_args = 0..=1, default_missing_value = "small", value_name = "TIER", value_parser = [
        PossibleValue::new("small").help("100 edges/obj, ~1–3 MB report delta (default)"),
        PossibleValue::new("medium").help("150 edges/obj, ~2–5 MB report delta"),
        PossibleValue::new("large").help("300 edges/obj, ~5–15 MB report delta"),
    ])]
    obj_graph: Option<String>,

    /// Collection-detail size preset for --collections / --full-analysis.
    /// Controls how many holder-edges, container records, node-KV entries, and
    /// element-type samples are captured. Larger sizes give richer collection
    /// breakdowns at the cost of higher peak RSS.
    ///
    ///   --size small   → lowest RSS (1M edges, 10k collections tracked)
    ///   --size default → balanced (2.5M edges, 50k collections) [default]
    ///   --size large   → 2× balanced caps (5M edges, 100k collections)
    ///   --size max     → original uncapped limits (10M edges, 200k collections)
    ///
    /// Only affects --collections / --full-analysis; ignored for basic analysis.
    #[arg(long, value_name = "SIZE", value_parser = [
        PossibleValue::new("small").help("1M edges, 10k collections tracked; lowest RSS"),
        PossibleValue::new("default").help("2.5M edges, 50k collections; balanced (default)"),
        PossibleValue::new("large").help("5M edges, 100k collections; richer output"),
        PossibleValue::new("max").help("10M edges, 200k collections; uncapped"),
    ])]
    size: Option<String>,

    /// Embed the React app bundle as plain readable JS in the HTML report
    /// (no deflate/base64). The report is ~750 KB larger but the JS is visible
    /// and editable in browser DevTools — useful for iterating on the UI.
    /// Implies --format html. Analyze-only.
    #[arg(long)]
    dev: bool,

    /// Read the React app bundle from PATH instead of the compile-time embedded
    /// bytes. Use together with --dev to iterate on JS/CSS without rebuilding
    /// the binary: run `node esbuild.config.mjs` in web/, then re-run this
    /// command with --dev --bundle-path web/dist/bundle.js.
    /// Implies --dev.
    #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    bundle_path: Option<std::path::PathBuf>,

    /// Emit Eclipse MAT-compatible binary index files into DIR while running
    /// the normal analysis (the report output is unaffected). The files are
    /// named `<dump>.<kind>.index` using the input basename as the prefix.
    /// Analyze-only; adds some transient RSS to re-materialize compressed arrays.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    mat: Option<std::path::PathBuf>,

    /// Path to the MemoryAnalyzer executable (used with --mat to auto-detect
    /// the MAT plugins directory and resolve the correct parser ID).
    #[arg(long, value_hint = ValueHint::FilePath)]
    mat_binary: Option<std::path::PathBuf>,
}

/// Named subcommands. The default (no subcommand) analyzes or re-renders the
/// positional input; see `Cli`.
#[derive(Subcommand)]
enum Cmd {
    /// Show available versions and optionally replace the running binary.
    ///
    /// With no argument: shows the current version, latest nightly build, and
    /// latest stable release without changing anything.
    ///
    /// With a channel argument: downloads that release and replaces this binary.
    ///   hprof-analyzer update nightly   # replace with latest nightly
    ///   hprof-analyzer update latest    # replace with latest stable release
    Update {
        /// Channel to update from. Omit to just show version info.
        #[arg(value_enum)]
        channel: Option<update::Channel>,
    },
    /// Compare reports (MAT export vs ours, or two of ours across time)
    Compare {
        #[command(subcommand)]
        cmd: CompareCmd,
    },
    /// Generate a shell completion script (write it to your completions dir)
    Completions {
        /// Target shell.
        shell: Shell,
    },
    /// Developer / diagnostic commands
    Dev {
        #[command(subcommand)]
        cmd: DevCmd,
    },
    /// Start a loopback HTTP server exposing OQL and report-section endpoints.
    Server {
        /// Path to the .hprof dump (.hprof, .hprof.gz, .tar.gz, .tgz).
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
        /// Port to bind (default 7070; loopback only).
        #[arg(long, value_name = "N")]
        port: Option<u16>,
    },
    /// Run one or more OQL queries against a heap dump and print the results.
    /// Fast query-only path (no full report): retained-size, dominator, and
    /// reference-graph attributes (@retainedHeapSize, dominators(x), @inbounds,
    /// path(a,b), ...) need the full report instead. See docs/OQL.md.
    ///
    /// PERFORMANCE NOTE: this command parses the whole dump on every run
    /// (minutes on a 30 GB dump) unless the dump has a query-ready disk cache.
    /// Create it once, in the same run that produces the report, and repeat
    /// queries are answered from the cache next to the dump in seconds:
    ///   hprof-analyzer heap report --cache dump.hprof   (see docs/QUERY-CACHE.md)
    /// Queries that need dominators, reference paths, toString() or subqueries
    /// still parse the dump. Alternatively export to SQLite and query with SQL
    /// (typically 30-60x faster for aggregate queries):
    ///   hprof-analyzer heap export-db dump.hprof dump.sqlite  (see docs/sqlite-export.md)
    ///
    /// OQL FEATURES AVAILABLE IN THE QUERY-ONLY PATH:
    ///   SELECT, WHERE, ORDER BY, LIMIT, OFFSET, GROUP BY, HAVING, UNION,
    ///   INTERSECT, EXCEPT, DISTINCT, WITH (CTEs), subqueries (IN/FROM),
    ///   INSTANCEOF, CLASS, ENTRIES, CAST, string functions (upper/lower/
    ///   length/trim/substring/concat/replace), arithmetic (+/-/*//%),
    ///   @displayName, @objectId, @usedHeapSize, classof(), toString(),
    ///   jsonify(), array subscript (s[0]/s[0:3]), PERCENTILE/MEDIAN,
    ///   VALUES inline table, INNER JOIN / LEFT JOIN with VALUES.
    ///
    /// EXAMPLES:
    ///   hprof-analyzer query dump.hprof --query "SELECT @displayName, COUNT(*) FROM INSTANCEOF java.lang.Object GROUP BY @displayName ORDER BY 2 DESC LIMIT 10"
    ///   hprof-analyzer query dump.hprof --query "SELECT * FROM (VALUES (1,\"a\"),(2,\"b\")) AS t(id,name)"
    ///   hprof-analyzer query dump.hprof --query "SELECT t.name, v.label FROM java.lang.Thread t INNER JOIN (VALUES (\"main\",\"primary\")) AS v(name,label) ON t.name = v.name"
    #[command(
        after_help = "For the full OQL grammar, see `docs/OQL.md` or run `hprof-analyzer query dump.hprof --server` and GET /help."
    )]
    Query {
        /// Path to the .hprof dump (.hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .hprof.tgz).
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
        /// OQL query text (may be repeated). For a `-- @viz` directive use the
        /// attached equals form: --query="-- @viz histogram\nSELECT ...".
        #[arg(long = "query", value_name = "OQL")]
        query: Vec<String>,
        /// Read queries from a file, one per line (`#` comments allowed; a
        /// `-- @viz` line attaches to the next query).
        #[arg(long = "query-file", value_name = "PATH", value_hint = ValueHint::FilePath)]
        query_file: Option<String>,
        /// Max hops for OQL `path(a, b)` bounded walks (must be > 0).
        #[arg(long = "query-path-depth", value_name = "N", default_value_t = DEFAULT_QUERY_PATH_DEPTH, value_parser = parse_query_path_depth)]
        query_path_depth: usize,
        /// Start an interactive OQL REPL reading queries from stdin.
        #[arg(long)]
        repl: bool,
        /// Run a loopback HTTP server so tools can POST OQL and get JSON back.
        /// See the startup banner for usage; GET /help returns the language ref.
        #[arg(long, conflicts_with = "repl")]
        server: bool,
        /// Port for --server (default 7070; binds 127.0.0.1 only).
        #[arg(long, value_name = "N")]
        port: Option<u16>,
        /// Restrict OQL results to GC-reachable objects (Eclipse MAT parity).
        /// This is the default for the `query` subcommand; pass `--all` to
        /// include unreachable objects (raw heap scan).
        #[arg(long, conflicts_with = "all")]
        reachable_only: bool,
        /// Include unreachable objects in OQL results (raw heap scan), opting
        /// out of the reachable-only default.
        #[arg(long)]
        all: bool,
        /// Run a named query by name (see `query --list-named` for available names).
        #[arg(long = "run", value_name = "NAME")]
        run: Option<String>,
        /// List all named queries and exit.
        #[arg(long = "list-named")]
        list_named: bool,
        /// Output format for query results.
        /// `text` (default) prints aligned ASCII tables; `json` emits a JSON
        /// array of QueryResult objects suitable for scripting.
        #[arg(short, long, value_enum, default_value_t = QueryFormatArg::Text)]
        format: QueryFormatArg,
        /// When to show the live progress line on stderr.
        #[arg(long, value_enum, default_value_t = ProgressWhen::Auto)]
        progress: ProgressWhen,
    },
    /// Start an interactive OQL REPL (alias for `query <dump> --repl`).
    ///
    /// Opens a readline-style prompt where you can type OQL queries,
    /// press Tab for grammar-aware completion, and use `!help` for
    /// available meta-commands.
    ///
    /// EXAMPLES:
    ///   hprof-analyzer repl dump.hprof
    ///   hprof-analyzer repl dump.hprof --query-path-depth 10
    Repl {
        /// Path to the .hprof dump (.hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .hprof.tgz).
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
        /// Max hops for OQL `path(a, b)` bounded walks (must be > 0).
        #[arg(long = "query-path-depth", value_name = "N", default_value_t = DEFAULT_QUERY_PATH_DEPTH, value_parser = parse_query_path_depth)]
        query_path_depth: usize,
    },
    /// Eclipse MAT cache generation
    Mat {
        #[command(subcommand)]
        cmd: MatCmd,
    },
    /// Heap dump analysis with transparent disk caching.
    ///
    /// On the first run against a dump, the full pipeline (5–15 min) executes
    /// and results are written to a cache directory alongside the dump.
    /// All subsequent runs load from cache in ~1 s.
    Heap {
        #[command(subcommand)]
        cmd: HeapCmd,
        /// Define an ad hoc class category, e.g. --category application=com.mycompany.
        /// (repeatable; same semantics as the top-level --category flag).
        #[arg(long = "category", value_name = "NAME=PREFIX", global = true)]
        category: Vec<String>,
        /// Path to a TOML file with [[category]] entries (same auto-discovery
        /// rules as the top-level --category-config flag).
        #[arg(long, value_name = "PATH", global = true)]
        category_config: Option<std::path::PathBuf>,
        /// Proceed despite a truncated dump (D1): `heap summary`/`heap load`/
        /// `heap report` refuse a plain .hprof file that ended mid-record;
        /// pass --force to accept the partial analysis (`heap summary` then
        /// prints a loud warning on stderr). The gzip/zip/tar paths stay
        /// lenient and ignore this flag.
        #[arg(long, global = true)]
        force: bool,
        /// Make the disk cache query-ready: also persist the per-object
        /// `kind`/`class_ids` tables (about 0.4 MB per million objects, in
        /// `arrays.bin`, no extra pass on a fresh analysis), so later `query` /
        /// REPL / server / MCP queries start from the cache in seconds instead
        /// of re-parsing the dump. On an existing cache without them this costs
        /// one extra pass 1. Works on its own (no --query needed). Also enabled
        /// by HPROF_QUERY_CACHE=1. See docs/QUERY-CACHE.md.
        #[arg(long, global = true)]
        cache: bool,
    },
    /// Start an MCP server that exposes heap-analysis tools via stdin/stdout.
    ///
    /// Designed for Claude Desktop and other MCP clients. Configure with:
    ///   claude mcp add hprof -- hprof-analyzer mcp
    Mcp {
        /// Pre-load this dump on startup (faster for single-dump sessions).
        #[arg(long, value_name = "HPROF", value_hint = ValueHint::FilePath)]
        dump: Option<String>,
        /// Also expose the heap HTTP endpoints on this loopback port, sharing
        /// the same preloaded session (requires `--dump`). Lets scripts/curl
        /// hit the REST API while an MCP client talks over stdio — one process,
        /// all interfaces.
        #[arg(long, value_name = "PORT")]
        http_port: Option<u16>,
    },
    /// Reduce data exposure in a heap dump before sharing — but read the
    /// disclaimer below before treating the result as safe.
    ///
    /// !! DISCLAIMER — what redaction does NOT remove !!
    ///
    /// Redaction zeros data values (array bytes, scalar fields) but the
    /// following information is always preserved so the file remains a valid,
    /// browsable HPROF dump:
    ///
    ///   - All class names (e.g. com.example.PaymentService)
    ///
    ///   - All field names (e.g. password, apiKey, connectionString)
    ///
    ///   - All method names and source file names (in thread stack frames)
    ///
    ///   - Thread names (java.lang.Thread.name)
    ///
    ///   - Object graph structure: which objects reference which, retained sizes
    ///
    ///   - JVM internal metadata: class loader hierarchy, GC roots
    ///
    ///   - In LEAN mode also: scalar instance fields (int/long/boolean on objects)
    ///     and STRING_IN_UTF8 symbol table entries —
    ///     annotation literals like @Value("${spring.datasource.url}") survive
    ///
    /// The redacted file can still reveal the application's architecture,
    /// library versions, which frameworks are in use, and data-access patterns.
    /// It is NOT suitable for sharing with untrusted parties or publishing
    /// publicly. Use it to share with colleagues or vendors who need to diagnose
    /// a memory issue and who would otherwise need the raw dump.
    ///
    /// TWO MODES:
    ///
    /// Lean (default, single-pass): zeros all primitive array element bytes
    /// (byte[], char[], int[], long[], float[], double[], short[], boolean[])
    /// and static primitive field values in CLASS_DUMP records.
    /// This covers String values — their char[]/byte[] backing arrays are zeroed.
    /// Scalar instance fields (int/long/etc. directly on objects) are left in place.
    /// The JVM symbol table (STRING_IN_UTF8 records) is also left in place, so
    /// annotation literal strings like @Value("${spring.datasource.url}") and
    /// @RequestMapping("/api/v1/users") survive in the file verbatim.
    ///
    /// Complete (--complete, two-pass): everything lean does, PLUS:
    ///   - scalar instance fields and CLASS_DUMP static primitive values
    ///   - non-structural JVM symbol table entries: annotation values (@Value,
    ///     @RequestMapping, etc.), Spring EL expressions, config key patterns
    ///
    ///   Structural names (class names, field names, method names, source file
    ///   names) are preserved so the dump remains browsable in MAT/jhat.
    ///
    /// Use lean for quick sharing where field-level integers can be tolerated.
    /// Use --complete when annotation-literal strings or scalar field values
    /// (counters, hashes, enum ordinals) must not leak.
    ///
    /// The output is a valid HPROF file that MAT, jhat, and hprof-analyzer can
    /// open. A sentinel STRING record (payload
    /// `hprof-analyzer:redacted:v1:<mode>`) is appended after the
    /// HPROF_HEAP_DUMP_END record so hprof-analyzer displays a "Redacted dump"
    /// banner and skips
    /// meaningless analyses. Because it is a standard record type, every
    /// parser accepts it — Eclipse MAT (strict mode), jhat, and hprof-slurp
    /// included.
    ///
    /// Output format is inferred from the extension:
    ///   .hprof         raw binary
    ///   .gz            gzip-compressed (.hprof.gz and plain .gz)
    ///   .hprof.zip     zip archive (single entry "dump.hprof")
    Redact {
        /// Input dump (.hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .hprof.tgz).
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
        /// Output path (.hprof, .gz, or .hprof.zip).
        #[arg(value_hint = ValueHint::FilePath)]
        output: String,
        /// Complete (two-pass) mode: also zeros scalar instance fields, CLASS_DUMP
        /// static values, and non-structural JVM symbol table strings (annotation
        /// literals, Spring EL expressions, URL path constants, etc.).
        /// Class names, field names, and method names are preserved for browsability.
        /// Default is lean mode (single-pass, zeros only primitive array elements).
        #[arg(long)]
        complete: bool,
    },
    /// Check whether a heap dump has already been redacted.
    ///
    /// Exits 0 and prints "redacted" if the redaction sentinel is present
    /// (a STRING record whose payload starts with
    /// `hprof-analyzer:redacted:v1:`, or the legacy tag-0xDE marker record
    /// from older versions). Exits 1 and prints "not redacted" if it is
    /// absent. Exits 2 on I/O error.
    ///
    /// Accepts .hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .hprof.tgz.
    CheckRedacted {
        /// Path to the heap dump (.hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .hprof.tgz).
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
    },
    /// Scan a heap dump for secrets: API keys, tokens, passwords, and other
    /// credentials left in JVM memory, plus personal data (e-mail addresses,
    /// IBANs, payment-card numbers). Credential patterns sourced from betterleaks
    /// (https://github.com/betterleaks/betterleaks, MIT License).
    ///
    /// Findings are reported in two groups: Credentials (API keys, tokens,
    /// passwords, connection strings) and Personal data (e-mail addresses,
    /// IBANs, payment-card numbers; checksum-validated). Where a value is held
    /// by an object, the holder is shown (e.g. Customer.email). Use
    /// --no-personal-data to report credentials only.
    ///
    /// Default output is human-readable, grouped by group and category.
    /// Use --format tsv for machine-readable: CATEGORY\tCLASS.FIELD,...\tVALUE\tGROUP
    /// or --format json for one JSON document with per-category counts.
    ///
    /// Values are masked by default; use --verbatim to print them in plain text.
    DetectSecrets {
        /// Path to the heap dump (.hprof, .hprof.gz, .hprof.zip, .hprof.tar.gz, .hprof.tgz).
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
        /// When to show the live progress line on stderr.
        #[arg(long, value_enum, default_value_t = ProgressWhen::Auto)]
        progress: ProgressWhen,
        /// Print secret values verbatim instead of masking them.
        #[arg(long)]
        verbatim: bool,
        /// Output format: human-readable (default), tab-separated values, or JSON.
        #[arg(long, value_enum, default_value_t = SecretsFormat::Human)]
        format: SecretsFormat,
        /// Do not report the personal-data group (e-mail addresses, IBANs, payment cards).
        #[arg(long)]
        no_personal_data: bool,
    },
}

/// `mat` subcommands.
#[derive(Subcommand)]
enum MatCmd {
    /// Generate Eclipse MAT-compatible binary index files for a heap dump.
    ///
    /// Runs the full analysis pipeline on HPROF and writes the MAT cache files
    /// into DIR (default: same directory as the dump). The files are named
    /// `<dump>.<kind>.index` matching MAT's own naming convention. After this
    /// completes, Eclipse MAT can open the dump instantly without re-parsing.
    Caches {
        /// The `.hprof`, `.hprof.gz`, `.tar.gz`, or `.tgz` heap dump to analyze.
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
        /// Directory to write the MAT index files into. Defaults to the
        /// directory containing the heap dump.
        #[arg(value_hint = ValueHint::DirPath)]
        dir: Option<String>,
        /// Path to the MemoryAnalyzer executable. Used to auto-detect the
        /// MAT plugins directory and resolve the correct parser ID for the
        /// `.index` header. When omitted, common installation paths are tried.
        #[arg(long, value_hint = ValueHint::FilePath)]
        mat_binary: Option<String>,
    },
}

/// `heap` subcommands — heap dump analysis with transparent disk caching.
#[derive(Subcommand)]
enum HeapCmd {
    /// Print a text summary: top suspects + top classes by retained size.
    Summary {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Emit JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Print a section of the full analysis report.
    Report {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Section to print: leaks, top, threads, overview, triage, waste, indicators,
        /// retainers, arrays, collections, references, dominators, components, alloc_sites,
        /// thread_locals, framework, field_stats, categories, static-collections, resources,
        /// or all (default).
        #[arg(long, value_name = "SECTION", value_parser = [
            PossibleValue::new("triage").help("Severity-tagged signals; best first call for diagnosis"),
            PossibleValue::new("leaks").help("Leak suspects with root paths, dominator tree, and the static-field owner (owner_static_class) when a static field holds the leak"),
            PossibleValue::new("top").help("Biggest objects and classes by retained size"),
            PossibleValue::new("overview").help("Heap totals, object count, identifier size"),
            PossibleValue::new("threads").help("Per-thread retained sizes and stack traces"),
            PossibleValue::new("waste").help("Duplicate strings and empty collections"),
            PossibleValue::new("indicators").help("Anon classes, ThreadLocal null keys, DirectByteBuffer total"),
            PossibleValue::new("retainers").help("Top stack frames/fields by retained size"),
            PossibleValue::new("arrays").help("Array length distribution"),
            PossibleValue::new("collections").help("Collection fill ratios and map load factors"),
            PossibleValue::new("references").help("Soft/Weak/Phantom reference counts"),
            PossibleValue::new("dominators").help("Big-drop objects (retain >> largest child)"),
            PossibleValue::new("components").help("Retained heap per class loader"),
            PossibleValue::new("alloc_sites").help("Allocation sites"),
            PossibleValue::new("thread_locals").help("Thread-local variable analysis"),
            PossibleValue::new("framework").help("Framework-specific analysis"),
            PossibleValue::new("field_stats").help("Field statistics"),
            PossibleValue::new("categories").help("JDK/framework/application (or custom) class category rollup"),
            PossibleValue::new("static-collections").help("Collection classes (ArrayList/HashMap/…) with retained/shallow ratio"),
            PossibleValue::new("resources").help("File/stream/JDBC resource handle instance counts"),
            PossibleValue::new("top-objects").help("Top individual objects by retained size"),
            PossibleValue::new("top-classes").help("Top classes by retained size"),
            PossibleValue::new("gc-roots").help("GC root counts and retained by type"),
            PossibleValue::new("classloaders").help("Classloader count, loader rollup, duplicate classes"),
            PossibleValue::new("strings").help("String/char[] counts and duplicate waste stats"),
            PossibleValue::new("packages").help("Biggest packages tree"),
            PossibleValue::new("culprits").help("Primary culprit objects (top retained holders)"),
            PossibleValue::new("self-referential").help("Self-referential class leak patterns"),
            PossibleValue::new("all").help("All sections (default)"),
        ])]
        section: Option<String>,
        /// Emit JSON instead of Markdown.
        #[arg(long)]
        json: bool,
        /// Suppress data values (string contents, system-property values,
        /// constant-array values) so the report is safe to share. Class names,
        /// counts, sizes, dominator tree, and triage are preserved.
        #[arg(long)]
        redact: bool,
        /// Also run the duplicate-String / duplicate-primitive-array analysis
        /// (adds a few extra heap-file scans). A cached report computed without
        /// it is discarded and the dump re-analyzed.
        #[arg(long)]
        find_duplicates: bool,
        /// Also run this OQL query on the dump after the report, from the disk
        /// cache this run writes (same single parse; repeatable). Implies
        /// --cache. Prints each result table after the report section.
        #[arg(long, value_name = "OQL")]
        query: Vec<String>,
        /// Also run the queries in this file (one per line, `#` comments; a
        /// `-- @viz` line attaches to the next query). Implies --cache.
        #[arg(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
        query_file: Option<String>,
    },
    /// Print a class histogram sorted by retained size.
    Histogram {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Number of classes to print (default 50).
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
        /// Only show classes whose (pretty) name contains this substring
        /// (case-insensitive). Applied before --limit.
        #[arg(long = "class-filter", value_name = "SUBSTR")]
        class_filter: Option<String>,
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Run an OQL query against a heap dump.
    ///
    /// Every OQL query is a full heap scan (no indexes). For repeated queries
    /// or complex aggregations, export to SQLite first with `heap export-db`
    /// and query with SQL — typically 30-60x faster.
    Query {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// OQL query text.
        #[arg(long = "oql", value_name = "OQL")]
        oql: String,
        /// Include GC-unreachable objects (raw heap scan). By default only
        /// GC-reachable objects are returned (Eclipse MAT parity).
        #[arg(long)]
        all: bool,
        /// Emit JSON instead of an ASCII table.
        #[arg(long)]
        json: bool,
    },
    /// Show the optimized OQL query plan without executing it.
    Plan {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// OQL query text (or a built-in view name) to plan.
        #[arg(long = "oql", value_name = "OQL")]
        oql: String,
        /// Emit JSON ({ok, plan}) instead of the plain plan text.
        #[arg(long)]
        json: bool,
    },
    /// Compare two dumps for class-level retained-heap growth (leak regression).
    Compare {
        /// Baseline (older) .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        baseline: String,
        /// Current (newer) .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        current: String,
        /// Max growth-leader / new-class / grown-suspect rows (default 20).
        #[arg(long, value_name = "N", default_value_t = 20)]
        limit: usize,
    },
    /// Browse the dominator tree.
    Browse {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Object index (0-based @objectId from query results, or 'index' from browse output). Omit to start at GC root.
        #[arg(long = "index", value_name = "N")]
        index: Option<u64>,
        /// Levels of children to expand (default 3).
        #[arg(long, value_name = "N", default_value_t = 3)]
        depth: u8,
        /// Max children per node (default 10).
        #[arg(long, value_name = "N", default_value_t = 10)]
        width: usize,
        /// Emit JSON instead of a tree view.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a single object by dense index (@objectId).
    Inspect {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Dense object index (0-based): from @objectId in query results or 'index' in browse output. NOT from obj_index_1based in get_report.
        #[arg(long = "index", value_name = "N")]
        index: u64,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// List all objects that directly reference the given object (requires graph cache).
    /// Run `heap load --with-graph <dump>` first if graph cache is not present.
    FindIncoming {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Dense object index (0-based): from @objectId in query results or 'index' in browse output.
        #[arg(long = "index", value_name = "N")]
        index: u64,
        /// Max referrers to show (default 50).
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print OQL documentation.
    Docs {
        /// Topic: syntax, attributes, examples, workflow, or all (default).
        #[arg(long, value_name = "TOPIC", value_parser = [
            PossibleValue::new("syntax").help("OQL syntax reference"),
            PossibleValue::new("attributes").help("@objectId, @retainedHeapSize, and other built-in attributes"),
            PossibleValue::new("examples").help("20 ready-to-run query patterns"),
            PossibleValue::new("workflow").help("Recommended investigation sequence"),
            PossibleValue::new("all").help("All documentation (default)"),
        ])]
        topic: Option<String>,
    },
    /// List the 20 built-in named query views (ready-to-run OQL, no dump needed).
    Views {
        /// Emit JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
    /// Pre-populate the disk cache without printing any output.
    Load {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Also build the reference graph (needed for @inbounds/@outbounds).
        #[arg(long)]
        with_graph: bool,
        /// Also run the duplicate-String / duplicate-primitive-array analysis
        /// (adds a few extra heap-file scans). A cached report computed without
        /// it is discarded and the dump re-analyzed.
        #[arg(long)]
        find_duplicates: bool,
    },
    /// Show cache entries and sizes for a dump (or all dumps in a directory).
    CacheList {
        /// Path to the .hprof dump, or a directory to scan.
        #[arg(value_hint = ValueHint::AnyPath)]
        path: Option<String>,
    },
    /// Delete cached results for a dump (forces re-analysis on next run).
    CacheClear {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
    },
    /// Look up the Java field name for a specific reference edge.
    ///
    /// Requires a graph-mode cache (built with --with-graph). Use
    /// `heap inspect` or `heap outbound` first to find the edge_index.
    FieldName {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Dense object index of the source object.
        #[arg(long = "src", value_name = "N")]
        src: u64,
        /// 0-based index of the outbound edge within the object's edge list.
        #[arg(long = "edge", value_name = "N")]
        edge: u64,
    },
    /// Walk the dominator chain from an object up to the virtual GC root.
    ///
    /// Each node in the chain dominates the starting object — every path from
    /// a GC root to the object passes through every node in the chain.
    DominatorPath {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Dense object index (0-based).
        #[arg(long = "index", value_name = "N")]
        index: u64,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// List all objects that the specified object directly references (outbound edges).
    ///
    /// Requires a graph-mode cache (built with --with-graph).
    Outbound {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Dense object index (0-based).
        #[arg(long = "index", value_name = "N")]
        index: u64,
        /// Max references to show (default 50).
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// List GC root objects (entry points of the retention graph).
    GcRoots {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Max roots to show (default 500).
        #[arg(long, value_name = "N", default_value_t = 500)]
        limit: usize,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the retained set (dominator subtree) of an object — what would be
    /// freed if the object were garbage collected.
    RetainedSet {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Dense object index (0-based).
        #[arg(long = "index", value_name = "N")]
        index: u64,
        /// Max objects to show (default 50).
        #[arg(long, value_name = "N", default_value_t = 50)]
        limit: usize,
        /// Optional class name substring to filter results.
        #[arg(long, value_name = "CLASS")]
        class_filter: Option<String>,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Aggregate inbound references by source class across all instances of a
    /// target class. Answers "which classes are holding onto my Strings?"
    ///
    /// Requires a graph-mode cache (built with --with-graph).
    FindIncomingByClass {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Class name substring to match (case-insensitive).
        #[arg(long = "class", value_name = "CLASS")]
        class: String,
        /// Max source classes to show (default 20).
        #[arg(long, value_name = "N", default_value_t = 20)]
        limit: usize,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Export the heap analysis as a SQLite database for ad-hoc SQL queries.
    ///
    /// Creates a `.sqlite` file containing classes, objects (with sizes,
    /// dominator, GC root info), and reference edges. Supports recursive-CTE
    /// dominator tree walks and standard SQL aggregation — an alternative to
    /// OQL for users who prefer SQL tooling (DBeaver, sqlite3 CLI, Python).
    ///
    /// EXAMPLES:
    ///   hprof-analyzer heap export-db dump.hprof dump.sqlite
    ///   hprof-analyzer heap export-db dump.hprof dump.sqlite --no-edges
    ///   sqlite3 dump.sqlite "SELECT c.name, COUNT(*) n FROM object o
    ///     JOIN class c ON o.class_id=c.id GROUP BY c.name ORDER BY n DESC LIMIT 20"
    ExportDb {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Output path for the SQLite database file.
        #[arg(value_hint = ValueHint::AnyPath)]
        output: String,
        /// Skip the reference (edge) table. Faster export, smaller DB, but
        /// no graph traversal queries.
        #[arg(long)]
        no_edges: bool,
        /// Skip decoding java.lang.String values (faster export, no string_value column data).
        #[arg(long)]
        no_strings: bool,
    },
    /// Start a loopback HTTP server exposing all heap subcommands as JSON
    /// endpoints. Loads the cache once (running the full pipeline if needed),
    /// then serves fast REST responses without MCP.
    ///
    /// EXAMPLES:
    ///   hprof-analyzer heap server dump.hprof
    ///   hprof-analyzer heap server dump.hprof --port 30044
    ///   curl http://127.0.0.1:30044/summary
    ///   curl http://127.0.0.1:30044/report?section=leaks
    ///   curl http://127.0.0.1:30044/query -d 'SELECT @displayName FROM java.lang.Thread'
    Server {
        /// Path to the .hprof dump.
        #[arg(value_hint = ValueHint::FilePath)]
        dump: String,
        /// Port to bind (default 30044; loopback only).
        #[arg(long, value_name = "N")]
        port: Option<u16>,
    },
}

/// `compare` subcommands: MAT-parity check, or cross-dump growth.
#[derive(Subcommand)]
enum CompareCmd {
    /// Compare a MAT export against our canonical JSON (exit 2 on FAIL)
    Mat {
        /// Path to the Eclipse MAT report (HTML/zip).
        #[arg(value_hint = ValueHint::FilePath)]
        mat: String,
        /// Path to our canonical Report JSON.
        #[arg(value_hint = ValueHint::FilePath)]
        ours: String,
        /// Diff output format (Markdown or JSON); defaults to Markdown.
        #[arg(short, long, value_enum)]
        format: Option<FormatArg>,
    },
    /// Cross-dump growth: compare 2+ canonical Report JSONs as a time series
    /// (first = baseline, last = current)
    Reports {
        /// Report JSON paths in time order (first = baseline). Two or more are
        /// required; use "-" for stdin (at most one).
        #[arg(value_hint = ValueHint::FilePath, num_args = 2..)]
        reports: Vec<String>,
        /// Diff output format (Markdown, JSON, or HTML); defaults to Markdown.
        #[arg(short, long, value_enum)]
        format: Option<FormatArg>,
        /// Write output to this path instead of stdout. Gzip-compressed when the
        /// path ends in `.gz`.
        #[arg(short, long, value_hint = ValueHint::FilePath)]
        output: Option<String>,
    },
}

/// Developer / diagnostic subcommands.
#[derive(Subcommand)]
enum DevCmd {
    /// Print the JSON Schema of the report model
    EmitSchema,
    /// Aggregate per-dump *.diff.json files into a gate report (exit 2 on gate-fail)
    SweepAggregate {
        #[arg(value_hint = ValueHint::DirPath)]
        dir: String,
    },
    /// Dump pass-1 parse stats as JSON
    DumpPass1 {
        #[arg(value_hint = ValueHint::FilePath)]
        input: String,
    },
}

/// CLI mirror of `OutputFormat` (kept separate so clap owns the value-enum).
#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum FormatArg {
    /// Human-readable Markdown.
    Md,
    /// Markdown with embedded graph/chart blocks.
    MdGraphs,
    /// Canonical Report JSON.
    Json,
    /// Standalone HTML.
    Html,
}

/// Output format for the `query` subcommand.
#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum QueryFormatArg {
    /// Aligned ASCII tables (default).
    Text,
    /// JSON array of QueryResult objects.
    Json,
}

// clap's `ValueEnum` for `DetailLevel` lives in opts.rs (orphan rule: both
// the trait and the type are foreign to the binary crate).

/// When to show the live progress line on stderr.
#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum ProgressWhen {
    /// Enable only when stderr is a terminal and no verbose/trace flag is set.
    Auto,
    /// Always emit progress lines to stderr.
    Always,
    /// Never emit progress lines.
    Never,
}

#[derive(clap::ValueEnum, Clone, Default)]
enum SecretsFormat {
    /// Grouped, human-readable output with category headers and location hints.
    #[default]
    Human,
    /// Tab-separated: CATEGORY\tLOCATIONS\tVALUE\tGROUP — one finding per line.
    Tsv,
    /// One JSON document: per-category counts and every finding with its group.
    Json,
}

impl From<FormatArg> for OutputFormat {
    fn from(f: FormatArg) -> Self {
        match f {
            FormatArg::Md => OutputFormat::Md,
            FormatArg::MdGraphs => OutputFormat::MdGraphs,
            FormatArg::Json => OutputFormat::Json,
            FormatArg::Html => OutputFormat::Html,
        }
    }
}

/// Choose the output format: an explicit `--format` always wins; otherwise
/// infer from the output path's extension; otherwise fall back to Markdown
/// (the stdout default). `md-graphs` is never inferred — it shares the `.md`
/// extension with plain Markdown, so it stays opt-in via `-f md-graphs`.
/// Parse `--category NAME=PREFIX` flags (in flag order) and merge them,
/// prepended, with `[[category]]` entries from the config file (same
/// search/precedence as `--collection-config`). User-supplied categories
/// (both the ad hoc `--category` flags AND the file's `[[category]]`
/// entries) always evaluate before the two built-ins — see
/// `classify.rs` module docs. A malformed `--category` value (missing
/// `=`) is a hard CLI usage error (unlike a malformed config FILE entry,
/// which only warns and is dropped — a typo'd command-line flag the user
/// is actively looking at right now should fail loudly, not silently
/// no-op).
fn resolve_categories(
    category_flags: &[String],
    category_config: Option<&std::path::Path>,
) -> Vec<crate::classify::CategoryDef> {
    let mut out: Vec<crate::classify::CategoryDef> = Vec::new();
    for spec in category_flags {
        let Some((name, prefix)) = spec.split_once('=') else {
            fail(format!(
                "invalid --category {spec:?}: expected NAME=PREFIX (e.g. --category application=com.mycompany.)"
            ));
        };
        if name.is_empty() || prefix.is_empty() {
            fail(format!(
                "invalid --category {spec:?}: NAME and PREFIX must both be non-empty"
            ));
        }
        out.push(crate::classify::CategoryDef::prefix(name, &[prefix]));
    }
    out.extend(crate::collection_config::load_config_categories(
        category_config,
    ));
    crate::classify::lint_category_order(&out);
    out
}

fn resolve_format(explicit: Option<FormatArg>, out: Option<&str>) -> OutputFormat {
    if let Some(f) = explicit {
        return f.into();
    }
    if let Some(path) = out {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".html") || lower.ends_with(".htm") {
            return OutputFormat::Html;
        }
        if lower.ends_with(".json") || lower.ends_with(".json.gz") {
            return OutputFormat::Json;
        }
        // .md / .markdown (and anything else) → plain Markdown.
    }
    OutputFormat::Md
}

/// Write report text to `path`, or to stdout when `path` is `None`. A `.gz`
/// suffix is written gzip-compressed (matching how `render` reads it back).
fn write_output(path: Option<&str>, text: &str) -> io::Result<()> {
    match path {
        Some(p) if p.ends_with(".gz") => {
            use std::io::Write;
            let f = std::fs::File::create(p).map_err(|e| io::Error::new(e.kind(), e))?;
            let mut enc = flate2::write::GzEncoder::new(f, flate2::Compression::best());
            enc.write_all(text.as_bytes())?;
            enc.finish()?;
            Ok(())
        }
        Some("-") | None => {
            print!("{text}");
            Ok(())
        }
        Some(p) => std::fs::write(p, text).map_err(|e| io::Error::new(e.kind(), e)),
    }
}

/// Print a one-line `error:` message to stderr and exit with status 1.
fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    process::exit(1);
}

/// Exit code when the dump was still being written (it kept changing until
/// the restart limit or wait timeout): EX_TEMPFAIL, so watcher scripts can
/// retry later instead of treating the file as invalid.
const EXIT_DUMP_STILL_WRITTEN: i32 = 75;

/// Report an analysis error and exit: 75 if the dump was still being
/// written, 1 otherwise.
fn fail_analyze(input: &str, e: &io::Error) -> ! {
    eprintln!("error: {}", analyze_error_hint(input, e));
    if hprof_analyzer::source::is_dump_changed(e) {
        process::exit(EXIT_DUMP_STILL_WRITTEN);
    }
    process::exit(1);
}

fn run_redact(
    input: &str,
    output: &str,
    complete: bool,
) -> io::Result<hprof_analyzer::redact::RedactStats> {
    use hprof_analyzer::redact::RedactMode;
    use hprof_analyzer::source::HprofSource;
    use std::fs::File;

    let source = HprofSource::from(input);
    let lower = output.to_ascii_lowercase();
    let mode = if complete {
        RedactMode::Complete
    } else {
        RedactMode::Lean
    };

    let progress = |_phase: &str, _fraction: f64| {};

    if lower.ends_with(".gz") {
        let file = File::create(output)?;
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::best());
        hprof_analyzer::redact::redact(&source, gz, mode, true, progress)
    } else if lower.ends_with(".hprof.zip") || lower.ends_with(".zip") {
        let file = File::create(output)?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("dump.hprof", opts)
            .map_err(io::Error::other)?;
        let stats = hprof_analyzer::redact::redact(&source, &mut zip, mode, true, progress)?;
        zip.finish().map_err(io::Error::other)?;
        Ok(stats)
    } else {
        let file = File::create(output)?;
        hprof_analyzer::redact::redact(&source, file, mode, true, progress)
    }
}

fn run_check_redacted(input: &str) {
    let source = source::HprofSource::from(input);
    match pass1::Pass1::run(&source, false) {
        Ok(p1) => {
            if p1.redacted {
                println!("redacted");
                std::process::exit(0);
            } else {
                println!("not redacted");
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
}

/// Strings decoded and scanned per batch by `detect-secrets` (bounds the decoded
/// text and referrer attribution held in memory at once).
const SECRETS_BATCH_STRINGS: usize = 250_000;

/// Batch size, overridable with `HPROF_SECRETS_BATCH_STRINGS` (for tuning/tests).
fn secrets_batch_strings() -> usize {
    std::env::var("HPROF_SECRETS_BATCH_STRINGS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n: &usize| n > 0)
        .unwrap_or(SECRETS_BATCH_STRINGS)
}

fn run_detect_secrets(
    input: &str,
    progress: ProgressWhen,
    verbatim: bool,
    format: SecretsFormat,
    personal_data: bool,
) {
    use hprof_analyzer::query::run::ReplCache;
    use hprof_analyzer::secrets::SecretPatterns;
    use hprof_analyzer::source::HprofSource;

    let show_progress = match progress {
        ProgressWhen::Always => true,
        ProgressWhen::Never => false,
        ProgressWhen::Auto => std::io::stderr().is_terminal(),
    };

    let source = HprofSource::from(input);
    let cache = ReplCache::build_with_progress(&source, true, &mut |stage, _frac| {
        if show_progress {
            eprint!("\r\x1b[K[hprof] {stage}...");
        }
    });
    if show_progress {
        eprint!("\r\x1b[K");
    }
    let cache = match cache {
        Ok(c) => c,
        Err(e) => fail(format!("failed to load {input}: {e}")),
    };

    // Scan EVERY String, in bounded batches (never truncated, never one decoded
    // copy of the whole heap): the secrets pass must not silently skip Strings.
    let patterns = SecretPatterns::with_personal_data(personal_data);
    let mut state = hprof_analyzer::secrets::ScanState::new();
    let stats = {
        let mut progress = |stage: &str| {
            if show_progress {
                eprint!("\r\x1b[K[hprof] {stage}...");
            }
        };
        let r = cache.scan_strings_in_batches(
            secrets_batch_strings(),
            &mut progress,
            &mut |values, attribution| patterns.scan_batch(values, attribution, &mut state),
        );
        if show_progress {
            eprint!("\r\x1b[K");
        }
        match r {
            Ok(st) => st,
            Err(e) => fail(format!("failed to scan strings: {e}")),
        }
    };
    if stats.decoded < stats.total {
        eprintln!(
            "warning: only {} of {} Strings could be decoded and scanned ({} had no readable backing array)",
            stats.decoded,
            stats.total,
            stats.total - stats.decoded
        );
    }
    let findings = patterns.finish_with_symbol_table(state, &cache.p1.strings);

    if findings.is_empty() {
        // Human output is stdout like the findings; TSV stays machine-clean
        // (empty stdout) with the notice on stderr.
        match format {
            SecretsFormat::Human => println!("No secrets found."),
            SecretsFormat::Tsv => eprintln!("No secrets found."),
            SecretsFormat::Json => println!("{{\"counts\": {{}}, \"findings\": []}}"),
        }
        return;
    }

    use hprof_analyzer::secrets::{FindingGroup, SecretFinding};
    let display = |f: &SecretFinding| -> String {
        if verbatim {
            f.value.clone()
        } else {
            mask_finding(f)
        }
    };
    let locs_of = |f: &SecretFinding, sep: &str| -> String {
        f.locations
            .iter()
            .map(|(c, field)| format!("{c}.{field}"))
            .collect::<Vec<_>>()
            .join(sep)
    };
    let group_id = |g: FindingGroup| match g {
        FindingGroup::Credentials => "credentials",
        FindingGroup::PersonalData => "personal-data",
    };

    match format {
        SecretsFormat::Tsv => {
            // CATEGORY, LOCATIONS, VALUE, GROUP (credentials | personal-data)
            for f in &findings {
                let locs = if f.locations.is_empty() {
                    "-".to_owned()
                } else {
                    locs_of(f, ",")
                };
                // SEC-07: escape control chars so tabs/newlines don't break TSV structure.
                let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
                println!(
                    "{}\t{}\t{}\t{}",
                    clean(&f.category),
                    clean(&locs),
                    clean(&display(f)),
                    group_id(f.group())
                );
            }
        }
        SecretsFormat::Json => {
            let rows: Vec<serde_json::Value> = findings
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "group": group_id(f.group()),
                        "category": f.category,
                        "value": display(f),
                        "locations": f.locations.iter()
                            .map(|(c, field)| format!("{c}.{field}"))
                            .collect::<Vec<_>>(),
                    })
                })
                .collect();
            let mut counts = serde_json::Map::new();
            for f in &findings {
                let e = counts
                    .entry(f.category.clone())
                    .or_insert(serde_json::json!(0));
                *e = serde_json::json!(e.as_u64().unwrap_or(0) + 1);
            }
            let out = serde_json::json!({ "counts": counts, "findings": rows });
            println!(
                "{}",
                serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into())
            );
        }
        SecretsFormat::Human => {
            println!("Found {} finding(s):", findings.len());
            for group in [FindingGroup::Credentials, FindingGroup::PersonalData] {
                let in_group: Vec<&SecretFinding> =
                    findings.iter().filter(|f| f.group() == group).collect();
                if in_group.is_empty() {
                    continue;
                }
                // Categories in first-seen order.
                let mut categories: Vec<&str> = Vec::new();
                for f in &in_group {
                    if !categories.contains(&f.category.as_str()) {
                        categories.push(f.category.as_str());
                    }
                }
                println!();
                println!(
                    "== {} ({} finding{}, {} categor{}) ==",
                    group.label(),
                    in_group.len(),
                    if in_group.len() == 1 { "" } else { "s" },
                    categories.len(),
                    if categories.len() == 1 { "y" } else { "ies" }
                );
                for cat in &categories {
                    let items: Vec<&&SecretFinding> =
                        in_group.iter().filter(|f| f.category == *cat).collect();
                    println!();
                    println!(
                        "  {cat} ({} value{})",
                        items.len(),
                        if items.len() == 1 { "" } else { "s" }
                    );
                    for f in items {
                        let shown = display(f);
                        if f.locations.is_empty() {
                            println!("    {shown}");
                        } else {
                            println!("    {shown}  [{}]", locs_of(f, ", "));
                        }
                    }
                }
            }
            println!();
        }
    }
}

/// Mask a finding for display: personal data keeps just enough to recognise
/// it (e-mail: first character + domain; card: last four digits).
fn mask_finding(f: &hprof_analyzer::secrets::SecretFinding) -> String {
    use hprof_analyzer::pii;
    match f.category.as_str() {
        pii::EMAIL => match f.value.split_once('@') {
            Some((local, domain)) => {
                let first: String = local.chars().take(1).collect();
                format!("{first}***@{domain}")
            }
            None => mask_secret(&f.value),
        },
        pii::CARD | pii::CARD_SEPARATED => {
            let digits: Vec<char> = f.value.chars().filter(|c| c.is_ascii_digit()).collect();
            let n = digits.len();
            if n < 8 {
                return "*".repeat(f.value.chars().count());
            }
            let last4: String = digits[n - 4..].iter().collect();
            format!("{}{last4}", "*".repeat(n - 4))
        }
        _ => mask_secret(&f.value),
    }
}

fn mask_secret(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let n = chars.len();
    if n <= 20 {
        return "*".repeat(n);
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[n - 4..].iter().collect();
    format!("{head}****{tail}")
}

// ── D1/D2/H6 CLI helpers ─────────────────────────────────────────────────────

/// True when the file at `path` is a PLAIN (uncompressed, unarchived) stream:
/// no gzip magic (1f 8b), no zip magic (PK\x03\x04). Used by the D1
/// truncation gate — plain `.hprof` reads are strict, container formats stay
/// lenient (their truncation is handled by the existing gzip/zip warnings).
fn is_plain_stream(path: &str) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 4];
    let n = f.read(&mut head).unwrap_or(0);
    if n >= 2 && head[..2] == [0x1f, 0x8b] {
        return false; // gzip
    }
    if n >= 4 && head[..2] == [0x50, 0x4b] {
        return false; // zip
    }
    true
}

/// Escape raw bytes for display in an error message: printable ASCII shows as
/// itself, everything else as `\xHH`. Quotes/backslashes escaped too.
fn escape_bytes_for_msg(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 4);
    for &b in bytes {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b' '..=b'~' => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out
}

/// D2: turn a dump-loading error into a message that says what the file
/// actually is instead of leaking internal parser details:
///  - empty file → "file is empty or not a valid HPROF dump"
///  - gzip/zip/HPROF magic → genuine parse error, passed through
///  - anything else (e.g. a `.lz4` file, a text file named `.hprof`) →
///    "unsupported compression or invalid HPROF header …" with the actual
///    first bytes shown escaped.
fn friendly_dump_error(path: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        return format!("dump file not found: {path}");
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return format!("failed to analyze {path}: {e}");
    };
    let mut head = [0u8; 16];
    let n = std::io::Read::read(&mut f, &mut head).unwrap_or(0);
    let head = &head[..n];
    if n == 0 {
        return format!("file is empty or not a valid HPROF dump: {path}");
    }
    let looks_hprof = head.starts_with(b"JAVA PROFILE")
        || (n >= 2 && head[..2] == [0x1f, 0x8b]) // gzip
        || (n >= 4 && head[..2] == [0x50, 0x4b]); // zip
    if looks_hprof {
        // The container/HPROF magic is right — this is a real parse failure.
        return format!("failed to analyze {path}: {e}");
    }
    format!(
        "unsupported compression or invalid HPROF header — '{path}' does not look like a \
         .hprof file (starts with: \"{}\")",
        escape_bytes_for_msg(head)
    )
}

/// H6(d): size formatter for standalone CLI tables — MiB math with MiB labels
/// (`B`/`KiB`/`MiB`/`GiB`/`TiB`), 2 decimals above KiB so close sizes stay
/// distinguishable. The report's `format_bytes` keeps its MB-as-MiB labels
/// (with the SIZE_BASIS_CAPTION); these standalone tables carry no caption, so
/// the label says exactly what the number is.
fn fmt_size_mib(n: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;
    if n < KIB {
        return format!("{n} B");
    }
    let k = n as f64 / KIB as f64;
    if n < MIB {
        return format!("{k:.1} KiB");
    }
    let m = n as f64 / MIB as f64;
    if n < GIB {
        return format!("{m:.2} MiB");
    }
    let g = n as f64 / GIB as f64;
    if n < TIB {
        return format!("{g:.2} GiB");
    }
    format!("{:.2} TiB", n as f64 / TIB as f64)
}

/// H6(b): recursively add an `object_index` key mirroring each node's legacy
/// `index` key (browse JSON), so browse/inspect JSON key names agree. `index`
/// is kept as a deprecated alias for one release.
fn add_object_index_aliases(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(map) => {
            if let Some(i) = map.get("index").cloned() {
                map.entry("object_index").or_insert(i);
            }
            for (_k, child) in map.iter_mut() {
                add_object_index_aliases(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                add_object_index_aliases(item);
            }
        }
        _ => {}
    }
}

/// Parse args and dispatch to the selected subcommand.
/// Always print a full backtrace on panic.
///
/// Release builds use `panic = "abort"`, so a panic cannot be caught with
/// `catch_unwind` — the process aborts. The hook still runs first, so this is
/// the one place to capture diagnostics. Without it, a field report only says
/// "run with RUST_BACKTRACE=1", which nobody can do after a multi-minute
/// analysis on a customer machine. The backtrace is forced (independent of
/// RUST_BACKTRACE); a panic is a one-off, so its cost is irrelevant.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let bt = std::backtrace::Backtrace::force_capture();
        eprintln!(
            "\nhprof-analyzer {} internal error: thread '{thread_name}' panicked at {location}:\n\
             {msg}\n\nstack backtrace:\n{bt}\n\
             This is a bug in hprof-analyzer, not necessarily a problem with the heap dump.\n\
             Please report it together with the complete output above.",
            env!("CARGO_PKG_VERSION"),
        );
    }));
}

fn main() {
    // Restore default SIGPIPE handling so `… | head` (or any reader that closes
    // early) terminates us via the signal like a normal Unix filter, instead of
    // Rust's default SIG_IGN turning the closed pipe into an EPIPE that panics
    // on the next stdout write. Unix only; a no-op elsewhere.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    install_panic_hook();

    let cli = Cli::parse();
    hprof_analyzer::query::configure_caps(cli.refwalk_edge_cap, cli.string_values_cap);
    match cli.cmd {
        None => run_default(cli),
        Some(Cmd::Update { channel }) => {
            if let Err(e) = update::run(channel) {
                fail(e);
            }
        }
        Some(Cmd::Compare { cmd }) => match cmd {
            CompareCmd::Mat { mat, ours, format } => {
                // Name a missing input up front — `run_diff` opens both files but
                // surfaces only a bare OS error, so pre-check for a clear message.
                for p in [&mat, &ours] {
                    if p != "-" && !std::path::Path::new(p).exists() {
                        fail(format!("cannot open '{p}': no such file or directory"));
                    }
                }
                let json_out = resolve_format(format, None) == OutputFormat::Json;
                match diff::run_diff(&mat, &ours, json_out) {
                    Ok(true) => {}
                    Ok(false) => process::exit(2),
                    Err(e) => fail(e),
                }
            }
            CompareCmd::Reports {
                reports,
                format,
                output,
            } => {
                // Name a missing input up front for a clear error, mirroring the
                // MAT arm. Skip "-" (stdin) — it has no filesystem path.
                for p in &reports {
                    if p != "-" && !std::path::Path::new(p).exists() {
                        fail(format!("cannot open '{p}': no such file or directory"));
                    }
                }
                match diff_reports::run(
                    &reports,
                    resolve_format(format, None),
                    Some(html::render_diff_html),
                ) {
                    Ok(text) => {
                        if let Some(path) = output {
                            let bytes = text.into_bytes();
                            if path.ends_with(".gz") {
                                use std::io::Write;
                                match std::fs::File::create(&path) {
                                    Ok(f) => {
                                        let mut gz = flate2::write::GzEncoder::new(
                                            f,
                                            flate2::Compression::default(),
                                        );
                                        if let Err(e) = gz
                                            .write_all(&bytes)
                                            .and_then(|_| gz.finish().map(|_| ()))
                                        {
                                            fail(format!("gzip write error: {e}"));
                                        }
                                    }
                                    Err(e) => fail(format!("cannot create '{path}': {e}")),
                                }
                            } else if let Err(e) = std::fs::write(&path, &bytes) {
                                fail(format!("cannot write '{path}': {e}"));
                            }
                        } else {
                            print!("{text}");
                        }
                    }
                    Err(e) => fail(e),
                }
            }
        },
        Some(Cmd::Completions { shell }) => {
            let mut cmd = Cli::command();
            if shell == Shell::Zsh {
                let mut buf = Vec::new();
                clap_complete::generate(shell, &mut cmd, "hprof-analyzer", &mut buf);
                let script = String::from_utf8_lossy(&buf);
                print!("{}", patch_zsh_completions(&script));
            } else if shell == Shell::Bash {
                let mut buf = Vec::new();
                clap_complete::generate(shell, &mut cmd, "hprof-analyzer", &mut buf);
                let script = String::from_utf8_lossy(&buf);
                let flags = classify_bash_flags(&cmd);
                print!("{}", patch_bash_completions(&script, &flags));
            } else {
                clap_complete::generate(shell, &mut cmd, "hprof-analyzer", &mut io::stdout());
            }
        }
        Some(Cmd::Dev { cmd }) => match cmd {
            DevCmd::EmitSchema => {
                let schema = schemars::schema_for!(report::Report);
                match serde_json::to_string_pretty(&schema) {
                    Ok(js) => println!("{js}"),
                    Err(e) => fail(e),
                }
            }
            DevCmd::SweepAggregate { dir } => match sweep::run_aggregate(&dir) {
                Ok(true) => {}
                Ok(false) => process::exit(2),
                Err(e) => fail(e),
            },
            DevCmd::DumpPass1 { input } => {
                if let Err(e) = dump_pass1_json(&input) {
                    fail(e);
                }
            }
        },
        Some(Cmd::Server { input, port }) => {
            if !input_is_hprof(&input) {
                fail(format!(
                    "'{input}' is not an HPROF dump; the `server` subcommand needs a .hprof[.gz/.zip/.tar.gz] file"
                ));
            }
            let opts = AnalyzeOptions {
                reachable_only: true,
                ..DetailLevel::Default.options()
            };
            if let Err(e) = serve::run_server(&input, port.unwrap_or(serve::DEFAULT_PORT), opts) {
                fail_analyze(&input, &e);
            }
        }
        Some(Cmd::Query {
            input,
            query,
            query_file,
            query_path_depth,
            repl,
            server,
            port,
            reachable_only: _,
            all,
            run,
            list_named,
            format,
            progress,
        }) => {
            if !input_is_hprof(&input) {
                fail(format!(
                    "'{input}' is not an HPROF dump; the `query` subcommand needs a .hprof[.gz/.zip/.tar.gz] file"
                ));
            }
            // --server and --repl take their queries from HTTP/stdin, so any
            // --query/--query-file is dropped. Warn rather than silently ignore.
            if (server || repl) && (!query.is_empty() || query_file.is_some()) {
                let mode = if server { "--server" } else { "--repl" };
                eprintln!(
                    "warning: {mode} takes queries interactively; --query/--query-file are ignored"
                );
            }
            if server {
                // Loopback HTTP server: POST OQL, get JSON back. Reads no stdin;
                // --query/--query-file are ignored.
                if let Err(e) = crate::query::server::run_server(
                    &input,
                    query_path_depth,
                    port.unwrap_or(serve::DEFAULT_PORT),
                ) {
                    fail_analyze(&input, &e);
                }
            } else if repl {
                // Interactive mode reads queries from stdin; --query/--query-file
                // are ignored.
                if let Err(e) = crate::query::repl::run_repl(&input, query_path_depth) {
                    fail_analyze(&input, &e);
                }
            } else {
                if list_named {
                    for nq in crate::named_queries::NAMED_QUERIES {
                        println!("{:40}  [{}]  {}", nq.name, nq.group, nq.display);
                    }
                    return;
                }
                let mut queries_vec = query;
                if let Some(ref name) = run {
                    let nq = crate::named_queries::NAMED_QUERIES
                        .iter()
                        .find(|q| q.name == name);
                    match nq {
                        None => {
                            let prefix_end = name
                                .char_indices()
                                .nth(3)
                                .map(|(i, _)| i)
                                .unwrap_or(name.len());
                            let prefix = &name[..prefix_end];
                            let candidates: Vec<&str> = crate::named_queries::NAMED_QUERIES
                                .iter()
                                .filter(|q| q.name.starts_with(prefix))
                                .map(|q| q.name)
                                .collect();
                            eprintln!("error: unknown named query {:?}", name);
                            if !candidates.is_empty() {
                                eprintln!("  did you mean: {}", candidates.join(", "));
                            }
                            std::process::exit(1);
                        }
                        Some(nq) => {
                            queries_vec.push(nq.oql.to_string());
                        }
                    }
                }
                let opts = AnalyzeOptions {
                    queries: queries_vec,
                    query_file,
                    query_path_depth,
                    // Query subcommand defaults to reachable-only (MAT parity);
                    // --all opts back into a raw-heap scan. --reachable-only is
                    // redundant-but-allowed since the default is already true.
                    reachable_only: !all,
                    ..DetailLevel::Default.options()
                };
                // Reuse the analyze pipeline, printing only the query results as text.
                let show_progress = match progress {
                    ProgressWhen::Always => true,
                    ProgressWhen::Never => false,
                    ProgressWhen::Auto => std::io::stderr().is_terminal(),
                };
                progress::set_enabled(show_progress);
                let json_out = format == QueryFormatArg::Json;
                if let Err(e) = run_queries(&input, opts, json_out) {
                    fail_analyze(&input, &e);
                }
            }
        }
        Some(Cmd::Repl {
            input,
            query_path_depth,
        }) => {
            if !input_is_hprof(&input) {
                fail(format!(
                    "'{input}' is not an HPROF dump; the `repl` subcommand needs a .hprof[.gz/.zip/.tar.gz] file"
                ));
            }
            if let Err(e) = crate::query::repl::run_repl(&input, query_path_depth) {
                fail_analyze(&input, &e);
            }
        }
        Some(Cmd::Mat { cmd }) => match cmd {
            MatCmd::Caches {
                input,
                dir,
                mat_binary,
            } => {
                if !input_is_hprof(&input) {
                    fail(format!(
                        "'{input}' does not look like a .hprof[.gz/.zip/.tar.gz] file"
                    ));
                }
                progress::set_enabled(std::io::stderr().is_terminal());
                let mat_dir = dir.as_deref().unwrap_or_else(|| {
                    std::path::Path::new(&input)
                        .parent()
                        .and_then(|p| p.to_str())
                        .unwrap_or(".")
                });
                let base = std::path::Path::new(&input)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("dump");
                let prefix = base
                    .strip_suffix(".hprof.tar.gz")
                    .or_else(|| base.strip_suffix(".hprof.gz"))
                    .or_else(|| base.strip_suffix(".tar.gz"))
                    .or_else(|| base.strip_suffix(".tgz"))
                    .or_else(|| base.strip_suffix(".hprof"))
                    .unwrap_or(base);
                let mat_bin_path = mat_binary.as_deref().map(std::path::Path::new);
                let mat_emitter =
                    match mat::MatEmitter::new(std::path::Path::new(mat_dir), prefix, mat_bin_path)
                    {
                        Ok(e) => e,
                        Err(e) => fail(format!("cannot create MAT index dir '{mat_dir}': {e}")),
                    };
                if let Err(e) = run(
                    &input,
                    Some("/dev/null"),
                    OutputFormat::Md,
                    false,
                    cvec::Codec::Deflate1,
                    AnalyzeOptions {
                        skip_report: true,
                        ..DetailLevel::Default.options()
                    },
                    Some(mat_emitter),
                ) {
                    fail(e);
                }
            }
        },
        Some(Cmd::Heap {
            cmd,
            category,
            category_config,
            force,
            cache,
        }) => {
            if let Err(e) = run_heap_cmd(cmd, category, category_config.as_deref(), force, cache) {
                fail(e);
            }
        }
        Some(Cmd::Mcp { dump, http_port }) => {
            let preload = dump.clone().map(std::path::PathBuf::from);
            if http_port.is_some() && preload.is_none() {
                fail(
                    "mcp --http-port requires --dump (the HTTP server shares the preloaded session)",
                );
            }
            let http_opts = hprof_analyzer::AnalyzeOptions::default();
            if let Err(e) =
                hprof_analyzer::mcp::run_mcp_server_with_http(preload, http_port, http_opts)
            {
                fail(e);
            }
        }
        Some(Cmd::Redact {
            input,
            output,
            complete,
        }) => match run_redact(&input, &output, complete) {
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
            Ok(stats) => {
                if complete {
                    // E1: complete-mode redaction does NOT preserve dominator/
                    // retained structure — verified on dump_1_mnemonics: 616
                    // ordinary objects are reclassified and suspect #2 changes
                    // (scala.runtime.LazyVals$ → java.lang.Object[]). Warn the
                    // operator instead of implying structural parity.
                    eprintln!(
                        "\x1b[1;33m⚠ complete-mode redaction alters dominator/retained structure — \
                             do NOT use this redacted dump for structural leak analysis; \
                             use lean mode for suspect-preserving redaction\x1b[0m"
                    );
                }
                if stats.unknown_class_instances > 0 {
                    eprintln!(
                        "\x1b[1;33m⚠ {} instance(s) had no CLASS_DUMP in the file — \
                             their bodies were copied verbatim (primitive values not redacted). \
                             This should not occur in a valid HPROF.\x1b[0m",
                        stats.unknown_class_instances
                    );
                }
            }
        },
        Some(Cmd::CheckRedacted { input }) => {
            run_check_redacted(&input);
        }
        Some(Cmd::DetectSecrets {
            input,
            progress,
            verbatim,
            format,
            no_personal_data,
        }) => {
            run_detect_secrets(&input, progress, verbatim, format, !no_personal_data);
        }
    }
}

/// Handler for all `heap` subcommands. Loads from cache (or runs the pipeline
/// on first call), then dispatches to the appropriate output function.
fn run_heap_cmd(
    cmd: HeapCmd,
    category: Vec<String>,
    category_config: Option<&std::path::Path>,
    force: bool,
    cache_flag: bool,
) -> anyhow::Result<()> {
    use hprof_analyzer::{analyze_with_cache, cache::CacheMode, mcp::oql_docs};
    // Validate category specs before passing them to the lib.
    for spec in &category {
        let Some((name, prefix)) = spec.split_once('=') else {
            fail(format!(
                "invalid --category {spec:?}: expected NAME=PREFIX (e.g. --category application=com.mycompany.)"
            ));
        };
        if name.is_empty() || prefix.is_empty() {
            fail(format!(
                "invalid --category {spec:?}: NAME and PREFIX must both be non-empty"
            ));
        }
    }
    // Build lib_opts via the hprof_analyzer public API so its type matches what
    // analyze_with_cache expects (hprof_analyzer::AnalyzeOptions, not opts::AnalyzeOptions —
    // same code, different crate-path in a split lib+bin setup).
    let mut lib_opts = hprof_analyzer::AnalyzeOptions::default()
        .with_category_specs(&category)
        .with_category_config(category_config);
    // `--query`/`--query-file` on `heap report` run from the cache this run writes.
    lib_opts.query_cache |= cache_flag
        || matches!(
            &cmd,
            HeapCmd::Report { query, query_file, .. } if !query.is_empty() || query_file.is_some()
        );
    lib_opts.find_duplicates = matches!(
        &cmd,
        HeapCmd::Report {
            find_duplicates: true,
            ..
        } | HeapCmd::Load {
            find_duplicates: true,
            ..
        }
    );

    // Helper: load a session with progress on stderr.
    let load =
        |dump: &str, mode: CacheMode| -> anyhow::Result<hprof_analyzer::cache::CachedSession> {
            let path = std::path::Path::new(dump);
            if !path.exists() {
                anyhow::bail!("dump file not found: {dump}");
            }
            // H6(e): when a cached report already exists, --category specs
            // cannot change what it contains (the cache key does not include
            // them). Warn loudly instead of silently ignoring the flag.
            if !category.is_empty()
                && hprof_analyzer::cache::CacheDir::for_dump(path)
                    .map(|c| c.is_valid(mode))
                    .unwrap_or(false)
            {
                eprintln!(
                    "warning: --category is ignored for {dump}: a cached report already exists \
                     and the cache key does not include category options. Run \
                     `hprof-analyzer heap cache-clear {dump}` and reload to re-analyze \
                     with categories."
                );
            }
            let show_progress = std::io::stderr().is_terminal();
            // The cache is keyed by the dump only, not by analysis options: a
            // report cached WITHOUT the duplicate analysis would silently serve
            // "no duplicates" for --find-duplicates. Detect that and re-analyze.
            let was_cached = lib_opts.find_duplicates
                && hprof_analyzer::cache::CacheDir::for_dump(path)
                    .map(|c| c.is_valid(mode))
                    .unwrap_or(false);
            let analyze = || {
                analyze_with_cache(path, &lib_opts, mode, |stage| {
                    if show_progress {
                        eprint!("\r\x1b[K[hprof] {stage}...");
                    }
                })
                .map_err(|e| anyhow::anyhow!("{}", friendly_dump_error(dump, &e)))
            };
            let mut result = analyze()?;
            if was_cached
                && result.report.overview.duplicate_strings.is_none()
                && result.report.overview.duplicate_prim_arrays.is_none()
            {
                eprintln!(
                    "note: the cached report for {dump} was computed without --find-duplicates; \
                     discarding it and re-analyzing (a dump with no Strings or primitive arrays \
                     is re-analyzed on every --find-duplicates run)."
                );
                result.cache.clear()?;
                result = analyze()?;
            }
            if show_progress {
                eprint!("\r\x1b[K");
            }
            Ok(result)
        };

    // D1: refuse a truncated PLAIN .hprof dump unless --force. Gzip/zip/tar
    // inputs stay lenient (a truncated archive still yields a partial report
    // with the existing warning) because the container may hide the real
    // end-of-dump; redaction also relies on lenient parsing of partial input.
    // Called AFTER `load` so the gate applies both to freshly-parsed and
    // cached sessions (truncated_input is persisted in the cached report).
    let truncation_gate =
        |sess: &hprof_analyzer::cache::CachedSession, dump: &str| -> anyhow::Result<()> {
            if !sess.report.truncated_input || !is_plain_stream(dump) || force {
                return Ok(());
            }
            let file_size = sess.pass1.file_size;
            eprintln!(
                "\x1b[1;31m⚠ DUMP IS TRUNCATED\x1b[0m — '{dump}' ended mid-record after \
             {file_size} bytes; the analysis below covers only the records read before \
             truncation and is INCOMPLETE."
            );
            anyhow::bail!("dump is truncated — pass --force to analyze the partial data anyway")
        };

    match cmd {
        HeapCmd::Summary { dump, json } => {
            let sess = load(&dump, CacheMode::Full)?;
            truncation_gate(&sess, &dump)?;
            let r = &sess.report;
            if r.truncated_input {
                // Loud, unmissable warning on stderr so it survives `| head`, JSON
                // piping, etc. The summary itself is still emitted (partial-report
                // contract — see README.md / CHANGELOG.md), but the reader is told
                // the numbers below reflect only what was read before truncation.
                eprintln!(
                    "\x1b[1;33mWARNING: truncated heap dump — the file ended mid-record. \
                     This summary reflects only the {} objects read before truncation and \
                     is almost certainly incomplete. Re-copy the dump for a full analysis.\x1b[0m",
                    r.overview.total_objects
                );
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "truncated_input": r.truncated_input,
                        "suspects": &r.leaks.suspects.iter().take(5).map(|s| serde_json::json!({
                            "name": s.pretty_class,
                            "retained_bytes": s.retained,
                        })).collect::<Vec<_>>(),
                        "top_classes": &r.top.biggest_classes.iter().take(5).map(|c| serde_json::json!({
                            "class": c.pretty_class,
                            "instances": c.instances,
                            "retained_bytes": c.retained,
                        })).collect::<Vec<_>>(),
                    }))?
                );
            } else {
                println!("## Top Leak Suspects\n");
                if r.leaks.suspects.is_empty() {
                    println!("_(No single class dominates heap retention.)_");
                } else {
                    for (i, s) in r.leaks.suspects.iter().take(5).enumerate() {
                        println!(
                            "{}. {} — {} retained",
                            i + 1,
                            s.pretty_class,
                            hprof_analyzer::report::format_bytes(s.retained),
                        );
                    }
                }
                println!("\n## Top Classes by Retained Size\n");
                if r.top.biggest_classes.is_empty() {
                    println!("_(No class data available.)_");
                } else {
                    for (i, c) in r.top.biggest_classes.iter().take(5).enumerate() {
                        println!(
                            "{}. {} — {} instances, {} retained",
                            i + 1,
                            c.pretty_class,
                            c.instances,
                            hprof_analyzer::report::format_bytes(c.retained),
                        );
                    }
                }
            }
        }
        HeapCmd::Report {
            dump,
            section,
            json,
            redact,
            find_duplicates: _,
            query,
            query_file,
        } => {
            let sess = load(&dump, CacheMode::Full)?;
            truncation_gate(&sess, &dump)?;
            let sec = section.as_deref().unwrap_or("all");
            // When --redact, work from a redacted clone of the report so data
            // values are suppressed before rendering (either format).
            let redacted = if redact {
                let mut clone = sess.report.clone();
                hprof_analyzer::report::redact_report(&mut clone);
                Some(clone)
            } else {
                None
            };
            let report = redacted.as_ref().unwrap_or(&sess.report);
            if json {
                let val = hprof_analyzer::heap_ops::report_section_from_report(report, sec, None)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!("{}", serde_json::to_string_pretty(&val)?);
            } else {
                println!("{}", hprof_analyzer::render_report_section(report, sec));
            }
            // Queries given with the report run from the cache just written:
            // one parse in total.
            if !query.is_empty() || query_file.is_some() {
                let mut qopts = DetailLevel::Default.options();
                qopts.queries = query;
                qopts.query_file = query_file;
                qopts.reachable_only = true;
                run_queries(&dump, qopts, json).map_err(|e| anyhow::anyhow!("{e}"))?;
            }
        }
        HeapCmd::Histogram {
            dump,
            limit,
            class_filter,
            json,
        } => {
            let sess = load(&dump, CacheMode::Full)?;
            // Use the full class histogram (untruncated), not `top.biggest_classes`
            // which is capped at the `top_consumers` limit (default 20).
            let mut rows: Vec<_> = sess.report.overview.histogram.iter().collect();
            if let Some(f) = &class_filter {
                let f = f.to_ascii_lowercase();
                rows.retain(|c| c.pretty_class.to_ascii_lowercase().contains(&f));
            }
            rows.truncate(limit);
            let json_rows: Vec<_> = rows
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "class": c.pretty_class,
                        "instances": c.instances,
                        "retained_bytes": c.retained,
                    })
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&json_rows)?);
            } else {
                println!(
                    "{:<60} {:>12} {:>14} {:>16}",
                    "Class", "Instances", "Retained", "Bytes"
                );
                println!("{}", "-".repeat(106));
                for c in rows {
                    println!(
                        "{:<60} {:>12} {:>14} {:>16}",
                        c.pretty_class,
                        c.instances,
                        // H6(d): MiB math with MiB labels at 2-decimal precision
                        // (raw bytes column disambiguates close sizes), sorted by
                        // raw retained so equal labels can never hide ordering.
                        fmt_size_mib(c.retained),
                        c.retained,
                    );
                }
            }
        }
        HeapCmd::Query {
            dump,
            oql,
            json,
            all,
        } => {
            let dump_str = dump.as_str();
            // Resolve view name or raw OQL
            let resolved_oql = named_queries::NAMED_QUERIES
                .iter()
                .find(|nq| nq.name.eq_ignore_ascii_case(oql.trim()))
                .map(|nq| nq.oql.to_string())
                .unwrap_or_else(|| oql.clone());
            let reachable_only = !all;
            let results =
                hprof_analyzer::run_oql_query(dump_str, &resolved_oql, reachable_only, &lib_opts)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            // An empty result may be a class that is not in the dump (error)
            // or an INSTANCEOF on an interface (warning); the server and MCP
            // paths already say so, the CLI used to print an empty table.
            let mut results = results;
            if let Some(r) = results.first_mut() {
                if hprof_analyzer::query::run::result_is_effectively_empty(r) && r.error.is_none() {
                    if let Ok(q) = hprof_analyzer::query::parse::parse_or_report(&resolved_oql) {
                        match hprof_analyzer::mcp::empty_result_diagnostic(
                            std::path::Path::new(dump_str),
                            &q,
                        ) {
                            Ok(Some(hprof_analyzer::mcp::EmptyResultDiag::MissingClass(c))) => {
                                r.error = Some(format!("class `{c}` not present in dump"));
                            }
                            Ok(Some(
                                hprof_analyzer::mcp::EmptyResultDiag::InterfaceInstanceof(n),
                            )) if r.note.is_none() => r.note = Some(n),
                            _ => {}
                        }
                    }
                }
            }
            if let Ok(q) = hprof_analyzer::query::parse::parse_or_report(&resolved_oql) {
                if let (Some(h), Some(r)) = (
                    hprof_analyzer::query::run::string_value_hint(&q),
                    results.first_mut(),
                ) {
                    if r.error.is_none() {
                        hprof_analyzer::query::run::append_note(&mut r.note, h);
                    }
                }
            }
            let mut first_error: Option<String> = None;
            for r in results {
                if first_error.is_none() {
                    first_error = r.error.clone();
                }
                if json {
                    let cols: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
                    let rows: Vec<Vec<serde_json::Value>> = r
                        .rows
                        .iter()
                        .map(|row| row.iter().map(qval_to_json).collect())
                        .collect();
                    let mut out = serde_json::json!({
                        "columns": cols,
                        "rows": rows,
                        "row_count": r.row_count,
                        "truncated": r.truncated,
                    });
                    if let Some(e) = &r.error {
                        out["error"] = serde_json::json!(e);
                    }
                    if let Some(n) = &r.note {
                        out["note"] = serde_json::json!(n);
                    }
                    println!("{}", serde_json::to_string_pretty(&out)?);
                } else {
                    if r.error.is_some() {
                        // Reported once, with exit status 1, after the loop.
                        continue;
                    }
                    // Simple aligned table
                    let widths: Vec<usize> =
                        r.columns.iter().map(|c| c.name.len().max(12)).collect();
                    let header: Vec<&str> = r.columns.iter().map(|c| c.name.as_str()).collect();
                    println!(
                        "{}",
                        header
                            .iter()
                            .zip(widths.iter())
                            .map(|(h, w)| format!("{h:>w$}"))
                            .collect::<Vec<_>>()
                            .join("  ")
                    );
                    println!(
                        "{}",
                        widths
                            .iter()
                            .map(|w| "-".repeat(*w))
                            .collect::<Vec<_>>()
                            .join("  ")
                    );
                    for row in &r.rows {
                        let cells: Vec<String> = row
                            .iter()
                            .zip(widths.iter())
                            .map(|(v, w)| {
                                let s = match v {
                                    hprof_analyzer::query::model::QueryValue::Null => {
                                        "null".to_string()
                                    }
                                    hprof_analyzer::query::model::QueryValue::Bool(b) => {
                                        b.to_string()
                                    }
                                    hprof_analyzer::query::model::QueryValue::Int(n) => {
                                        n.to_string()
                                    }
                                    hprof_analyzer::query::model::QueryValue::Float(f) => {
                                        format!("{f:.3}")
                                    }
                                    hprof_analyzer::query::model::QueryValue::Str(s) => s.clone(),
                                    hprof_analyzer::query::model::QueryValue::ObjRef {
                                        index,
                                        class,
                                        ..
                                    } => format!("{class}@{index}"),
                                };
                                format!("{s:>w$}")
                            })
                            .collect();
                        println!("{}", cells.join("  "));
                    }
                    if r.truncated {
                        println!(
                            "({} rows shown — LIMIT applied; more results may exist)",
                            r.row_count
                        );
                    }
                    if let Some(n) = &r.note {
                        println!("note: {n}");
                    }
                }
            }
            // Exit 1 (via `fail`) when the query reported an error, e.g. a
            // class that is not in the dump.
            if let Some(e) = first_error {
                anyhow::bail!("{e}");
            }
        }
        HeapCmd::Plan { dump, oql, json } => {
            let sess = load(&dump, CacheMode::Full)?;
            let result = hprof_analyzer::heap_ops::explain(&sess, &oql)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                // Extract the "plan" string for a plain-text dump.
                match result.get("plan").and_then(|p| p.as_str()) {
                    Some(plan) => println!("{plan}"),
                    None => println!("{}", serde_json::to_string_pretty(&result)?),
                }
            }
        }
        HeapCmd::Compare {
            baseline,
            current,
            limit,
        } => {
            let result = hprof_analyzer::heap_ops::compare_dumps(
                std::path::Path::new(&baseline),
                std::path::Path::new(&current),
                limit,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        HeapCmd::Browse {
            dump,
            index,
            depth,
            width,
            json,
        } => {
            let sess = load(&dump, CacheMode::Full)?;
            let (dc_off, dc_tgt) = sess
                .cache
                .read_dominator_children()?
                .ok_or_else(|| anyhow::anyhow!("arrays.bin missing from cache"))?;
            let retained = sess
                .cache
                .read_retained()?
                .ok_or_else(|| anyhow::anyhow!("retained missing from cache"))?;
            let shallow = sess
                .cache
                .read_shallow()?
                .ok_or_else(|| anyhow::anyhow!("shallow missing from cache"))?;
            let class_idx = sess
                .cache
                .read_class_idx()?
                .ok_or_else(|| anyhow::anyhow!("class_idx missing from cache"))?;
            let n = shallow.len();
            let start = index.unwrap_or(n as u64);
            // H6(a): an out-of-range --index used to render a silent
            // `<unknown>` node with 0 retained; error with the valid range
            // instead (D4 phrasing: the index space covers objects AND
            // classes/other entries).
            if let Some(ix) = index {
                if ix >= n as u64 {
                    anyhow::bail!(
                        "object_index {ix} out of range — index range covers objects AND \
                         classes/other entries: 0..{} ({} ordinary objects)",
                        n - 1,
                        sess.report.overview.total_objects,
                    );
                }
            }
            let class_by_idx: std::collections::HashMap<u32, String> = sess
                .class_names
                .iter()
                .enumerate()
                .map(|(i, n)| (i as u32, n.clone()))
                .collect();
            let tree = hprof_analyzer::mcp::browse_tree(
                start,
                depth.min(8),
                width.min(50),
                n,
                &dc_off,
                &dc_tgt,
                &retained,
                &shallow,
                &class_idx,
                &class_by_idx,
            );
            if json {
                // H6(b): `browse` JSON keyed nodes as `index` while `inspect`
                // (and every other heap subcommand) uses `object_index`. Emit
                // `object_index` on every node and keep `index` as a deprecated
                // alias for one release.
                let mut tree = tree;
                add_object_index_aliases(&mut tree);
                println!("{}", serde_json::to_string_pretty(&tree)?);
            } else {
                print_dom_tree(&tree, 0);
            }
        }
        HeapCmd::Inspect { dump, index, json } => {
            // Use Graph mode if already cached (no extra work), otherwise Full.
            let graph_cached =
                hprof_analyzer::cache::CacheDir::for_dump(std::path::Path::new(&dump))
                    .map(|c| c.is_valid(CacheMode::Graph))
                    .unwrap_or(false);
            let mode = if graph_cached {
                CacheMode::Graph
            } else {
                CacheMode::Full
            };
            let sess = load(&dump, mode)?;
            let shallow = sess
                .cache
                .read_shallow()?
                .ok_or_else(|| anyhow::anyhow!("shallow missing"))?;
            let retained = sess
                .cache
                .read_retained()?
                .ok_or_else(|| anyhow::anyhow!("retained missing"))?;
            let class_idx = sess
                .cache
                .read_class_idx()?
                .ok_or_else(|| anyhow::anyhow!("class_idx missing"))?;
            let idx = index as usize;
            if idx >= shallow.len() {
                anyhow::bail!(
                    "object_index {idx} out of range — index range covers objects AND \
                     classes/other entries: 0..{} ({} ordinary objects)",
                    shallow.len() - 1,
                    sess.report.overview.total_objects,
                );
            }
            let cidx = class_idx[idx] as usize;
            let class_name = sess
                .class_names
                .get(cidx)
                .map(|s| s.as_str())
                .unwrap_or("<unknown>");
            // H6(c): java.lang.Class objects are CLASS_DUMP records — objread
            // cannot decode them (no INSTANCE_DUMP body, hprof offset is the
            // 0 sentinel), so `fields_result` is always None for them. Report
            // the class-object metadata we DO have from pass1 instead of
            // bare silence.
            let is_class_object = class_name == "java.lang.Class";
            let class_object_note: Option<String> = if is_class_object {
                match sess
                    .pass1
                    .index_to_addr(idx)
                    .and_then(|addr| sess.pass1.class_map.get(&addr))
                {
                    Some(ci) => {
                        let statics = ci.static_obj_count;
                        let prim_bytes = ci.static_prim_bytes;
                        Some(format!(
                            "class object (CLASS_DUMP) — no instance fields to decode. \
                             Static fields: {statics} object ref(s), {prim_bytes} primitive byte(s) \
                             (values not decoded; use `heap report --section static-collections` \
                             or OQL for class-level data)"
                        ))
                    }
                    None => Some(
                        "class object (CLASS_DUMP) — no instance fields to decode; \
                         static-field metadata unavailable for this index"
                            .to_string(),
                    ),
                }
            } else {
                None
            };
            // H6(c): resolve raw reference addresses to `class@index` when the
            // target is in the id_map (Pass1Snapshot::addr_to_index, O(log n)).
            let resolve_ref = |addr: u64| -> String {
                match sess.pass1.addr_to_index(addr) {
                    Some(t) => {
                        let tcls = sess
                            .class_names
                            .get(class_idx[t] as usize)
                            .map(|s| s.as_str())
                            .unwrap_or("<unknown>");
                        format!("{tcls}@{t} (0x{addr:x})")
                    }
                    None => format!("0x{addr:x}"),
                }
            };
            let field_ref_display = |fv: &hprof_analyzer::objread::FieldValue| -> String {
                match fv {
                    hprof_analyzer::objread::FieldValue::Prim(v) => v.to_string(),
                    hprof_analyzer::objread::FieldValue::Ref(addr) => resolve_ref(*addr),
                    hprof_analyzer::objread::FieldValue::Null => "null".to_string(),
                }
            };

            // Attempt to read field values from the dump (requires offsets.bin).
            let fields_result: Option<Vec<hprof_analyzer::objread::InstanceField>> = sess
                .cache
                .read_hprof_offsets()
                .ok()
                .flatten()
                .and_then(|offsets| offsets.get(idx).copied().filter(|&o| o != 0))
                .and_then(|offset| {
                    let path = &sess.dump_path;
                    let id_size = sess.pass1.id_size as usize;
                    let cm = &sess.pass1.class_map;
                    let st = &sess.pass1.strings;
                    if hprof_analyzer::objread::is_gz_path(path) && sess.cache.has_gz_index() {
                        hprof_analyzer::objread::open_for_offset(path, &sess.cache, offset)
                            .ok()
                            .and_then(|mut r| {
                                hprof_analyzer::objread::read_instance_via(
                                    r.as_mut(),
                                    offset,
                                    cm,
                                    st,
                                    id_size,
                                )
                                .ok()
                                .flatten()
                            })
                    } else {
                        hprof_analyzer::objread::read_instance_at(path, offset, cm, st, id_size)
                            .ok()
                            .flatten()
                    }
                    .map(|(_, _, f)| f)
                });

            // Read inbound refs from the full CSR when the graph is cached.
            struct InboundSummary {
                total: usize,
                refs: Vec<(usize, String, u32, u64)>, // (src_idx, class, shallow, retained)
            }
            let inbound: Option<InboundSummary> = if graph_cached {
                sess.cache
                    .read_inbound_csr()
                    .ok()
                    .flatten()
                    .and_then(|(inb_off, inb_tgt)| {
                        if idx + 1 < inb_off.len() {
                            let start = inb_off[idx] as usize;
                            let end = inb_off[idx + 1] as usize;
                            let total = end - start;
                            let refs = inb_tgt[start..end]
                                .iter()
                                .take(20)
                                .map(|&src| {
                                    let src = src as usize;
                                    let src_cidx = class_idx[src] as usize;
                                    let src_class = sess
                                        .class_names
                                        .get(src_cidx)
                                        .cloned()
                                        .unwrap_or_else(|| "<unknown>".to_string());
                                    (src, src_class, shallow[src], retained[src])
                                })
                                .collect();
                            Some(InboundSummary { total, refs })
                        } else {
                            None
                        }
                    })
            } else {
                None
            };

            if json {
                let mut obj = serde_json::json!({
                    "object_index": idx,
                    "class": class_name,
                    "shallow_bytes": shallow[idx],
                    "retained_bytes": retained[idx],
                });
                if let Some(fields) = &fields_result {
                    let fj: Vec<serde_json::Value> = fields
                        .iter()
                        .map(|f| {
                            let mut v = serde_json::json!({
                                "class": f.owner,
                                "name": f.name,
                                "value": inspect_field_value_to_json(&f.value),
                            });
                            // H6(c): resolve reference fields to their dense
                            // index + class when the target is in the id_map.
                            if let hprof_analyzer::objread::FieldValue::Ref(addr) = &f.value {
                                if let Some(t) = sess.pass1.addr_to_index(*addr) {
                                    v["resolved"] = serde_json::json!({
                                        "object_index": t,
                                        "class": sess
                                            .class_names
                                            .get(class_idx[t] as usize)
                                            .cloned()
                                            .unwrap_or_else(|| "<unknown>".to_string()),
                                    });
                                }
                            }
                            v
                        })
                        .collect();
                    obj["fields"] = serde_json::json!(fj);
                }
                if let Some(note) = &class_object_note {
                    obj["class_object_note"] = serde_json::json!(note);
                }
                if let Some(ib) = &inbound {
                    let refs_json: Vec<serde_json::Value> = ib
                        .refs
                        .iter()
                        .map(|(src, cls, sh, ret)| {
                            serde_json::json!({
                                "object_index": src,
                                "class": cls,
                                "shallow_bytes": sh,
                                "retained_bytes": ret,
                            })
                        })
                        .collect();
                    obj["inbound_refs"] = serde_json::json!({
                        "total": ib.total,
                        "shown": ib.refs.len(),
                        "truncated": ib.total > 20,
                        "refs": refs_json,
                    });
                }
                println!("{}", serde_json::to_string_pretty(&obj)?);
            } else {
                println!("Object #{idx}");
                println!("  Class:    {class_name}");
                println!("  Shallow:  {} bytes", shallow[idx]);
                println!(
                    "  Retained: {} ({} bytes)",
                    hprof_analyzer::report::format_bytes(retained[idx]),
                    retained[idx],
                );
                if let Some(fields) = &fields_result {
                    if !fields.is_empty() {
                        println!("  Fields:");
                        for f in fields {
                            // H6(c): object refs render as `class@index (0x…)`
                            // instead of a bare hex address.
                            println!(
                                "    {}.{} = {}",
                                f.owner,
                                f.name,
                                field_ref_display(&f.value)
                            );
                        }
                    }
                } else if let Some(note) = &class_object_note {
                    println!("  Fields: ({note})");
                }
                if let Some(ib) = &inbound {
                    println!(
                        "  Referenced by: {} object{}{}",
                        ib.total,
                        if ib.total == 1 { "" } else { "s" },
                        if ib.total > 20 {
                            " (showing first 20)"
                        } else {
                            ""
                        },
                    );
                    for (src, cls, sh, ret) in &ib.refs {
                        println!(
                            "    #{src}  {cls}  shallow={sh}  retained={}",
                            hprof_analyzer::report::format_bytes(*ret)
                        );
                    }
                } else if !graph_cached {
                    println!("  Referenced by: (run `heap load --with-graph {dump}` to enable)");
                }
            }
        }
        HeapCmd::FindIncoming {
            dump,
            index,
            limit,
            json,
        } => {
            let graph_cached =
                hprof_analyzer::cache::CacheDir::for_dump(std::path::Path::new(&dump))
                    .map(|c| c.is_valid(CacheMode::Graph))
                    .unwrap_or(false);
            if !graph_cached {
                anyhow::bail!(
                    "graph cache not found for {dump}\n\
                     Run `hprof-analyzer heap load --with-graph {dump}` first."
                );
            }
            let sess = load(&dump, CacheMode::Graph)?;
            let (inb_off, inb_tgt) = sess
                .cache
                .read_inbound_csr()?
                .ok_or_else(|| anyhow::anyhow!("graph.bin missing from cache"))?;
            let shallow = sess
                .cache
                .read_shallow()?
                .ok_or_else(|| anyhow::anyhow!("shallow missing"))?;
            let retained = sess
                .cache
                .read_retained()?
                .ok_or_else(|| anyhow::anyhow!("retained missing"))?;
            let class_idx = sess
                .cache
                .read_class_idx()?
                .ok_or_else(|| anyhow::anyhow!("class_idx missing"))?;
            let idx = index as usize;
            let n = shallow.len();
            if idx >= n {
                anyhow::bail!("object_index {idx} out of range (heap has {n} objects)");
            }
            if idx + 1 >= inb_off.len() {
                anyhow::bail!("object_index {idx} has no inbound edge data in graph.bin");
            }
            let start = inb_off[idx] as usize;
            let end = inb_off[idx + 1] as usize;
            let total = end - start;
            let limit = limit.min(200);
            let shown: Vec<(usize, String, u32, u64)> = inb_tgt[start..end]
                .iter()
                .take(limit)
                .map(|&src| {
                    let src = src as usize;
                    let src_cidx = class_idx[src] as usize;
                    let src_class = sess
                        .class_names
                        .get(src_cidx)
                        .cloned()
                        .unwrap_or_else(|| "<unknown>".to_string());
                    (src, src_class, shallow[src], retained[src])
                })
                .collect();
            if json {
                let refs_json: Vec<serde_json::Value> = shown
                    .iter()
                    .map(|(src, cls, sh, ret)| {
                        serde_json::json!({
                            "object_index": src,
                            "class": cls,
                            "shallow_bytes": sh,
                            "retained_bytes": ret,
                        })
                    })
                    .collect();
                let out = serde_json::json!({
                    "object_index": idx,
                    "total_incoming_references": total,
                    "shown": shown.len(),
                    "truncated": total > limit,
                    "refs": refs_json,
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                println!(
                    "Object #{idx} is referenced by {} object{}{}:",
                    total,
                    if total == 1 { "" } else { "s" },
                    if total > limit {
                        format!(" (showing first {limit})")
                    } else {
                        String::new()
                    },
                );
                for (src, cls, sh, ret) in &shown {
                    println!(
                        "  #{src}  {cls}  shallow={sh}  retained={}",
                        hprof_analyzer::report::format_bytes(*ret)
                    );
                }
                if total > limit {
                    println!("  ... {} more", total - limit);
                }
            }
        }
        HeapCmd::Docs { topic } => {
            println!("{}", oql_docs::get_oql_docs(topic.as_deref()));
        }
        HeapCmd::Views { json } => {
            if json {
                let rows: Vec<serde_json::Value> = named_queries::NAMED_QUERIES
                    .iter()
                    .map(|nq| {
                        serde_json::json!({
                            "name": nq.name,
                            "display": nq.display,
                            "group": nq.group,
                            "needs_retained": nq.needs_retained,
                            "needs_collections": nq.needs_collections,
                            "oql": nq.oql,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows).unwrap());
            } else {
                let mut current_group = "";
                for nq in named_queries::NAMED_QUERIES {
                    if nq.group != current_group {
                        if !current_group.is_empty() {
                            println!();
                        }
                        println!("── {} ────────────────────────", nq.group);
                        current_group = nq.group;
                    }
                    let mut marker = String::new();
                    if nq.needs_retained {
                        marker.push_str(" [needs retained]");
                    }
                    if nq.needs_collections {
                        marker.push_str(
                            " [needs collections:true at load — analyze --collections / \
                             load_dump({collections:true}); empty rows otherwise]",
                        );
                    }
                    println!("  {}{}", nq.display, marker);
                    println!("    hprof-analyzer heap query <dump> --oql \"{}\"", nq.oql);
                }
            }
        }
        HeapCmd::Load {
            dump,
            with_graph,
            find_duplicates: _,
        } => {
            let mode = if with_graph {
                CacheMode::Graph
            } else {
                CacheMode::Full
            };
            let sess = load(&dump, mode)?;
            truncation_gate(&sess, &dump)?;
            println!("Cache populated for: {dump}");
            // I1/D4: an honest load banner. Suspects come from the leak-suspect
            // detector (report.leaks.suspects), NOT from the histogram's
            // top-by-retained; histogram tops are labeled as such separately.
            // Both index-space numbers are spelled out so a range error later
            // never contradicts the banner.
            let n = sess
                .cache
                .read_shallow()?
                .map(|s| s.len())
                .unwrap_or(sess.report.overview.total_objects as usize);
            let ordinary = sess.report.overview.total_objects;
            println!(
                "Index space: {n} entries (0..{}) — {ordinary} ordinary objects + {} classes/other entries",
                n.saturating_sub(1),
                (n as u64).saturating_sub(ordinary),
            );
            println!(
                "## Leak Suspects ({} detected)",
                sess.report.leaks.suspects.len()
            );
            if sess.report.leaks.suspects.is_empty() {
                println!("no leak suspects detected");
            } else {
                for (i, s) in sess.report.leaks.suspects.iter().take(5).enumerate() {
                    println!(
                        "  {}. {} — {} retained",
                        i + 1,
                        s.pretty_class,
                        hprof_analyzer::report::format_bytes(s.retained),
                    );
                }
            }
            println!("## Top classes by retained size (not leak suspects)");
            if sess.report.top.biggest_classes.is_empty() {
                println!("  (no class data)");
            } else {
                for (i, c) in sess.report.top.biggest_classes.iter().take(5).enumerate() {
                    println!(
                        "  {}. {} — {} instances, {} retained",
                        i + 1,
                        c.pretty_class,
                        c.instances,
                        hprof_analyzer::report::format_bytes(c.retained),
                    );
                }
            }
        }
        HeapCmd::CacheList { path } => {
            // H6(e): --category/--category-config are analysis options (they
            // participate in the analysis cache key when passed to load/summary/
            // report). On cache-list/cache-clear they do nothing — warn instead
            // of silently ignoring them, so agents don't assume the listing is
            // category-scoped.
            if !category.is_empty() || category_config.is_some() {
                eprintln!(
                    "warning: --category/--category-config are analysis options and are \
                     ignored by cache-list; cache entries are keyed per option set — \
                     use cache-clear to drop all of them"
                );
            }
            let search_path = path.as_deref().unwrap_or(".");
            let p = std::path::Path::new(search_path);
            if p.is_file() {
                // Specific dump file — show EVERY cache entry for it (all hash
                // subdirs under <dump>.hprof-cache), not just the one matching
                // the current mtime-derived hash (F1: sibling entries from a
                // previous dump mtime / other cache modes were invisible).
                let root = hprof_analyzer::cache::CacheDir::cache_root_for(p)?;
                print_cache_entries(&root);
            } else {
                list_caches(search_path);
            }
        }
        HeapCmd::CacheClear { dump } => {
            // H6(e): same ignored-flag warning as cache-list.
            if !category.is_empty() || category_config.is_some() {
                eprintln!(
                    "warning: --category/--category-config are analysis options and are \
                     ignored by cache-clear (it removes ALL entries for this dump)"
                );
            }
            // H6(f)/F1: clear ALL cache entries for this dump — every hash
            // subdir (plain, with-graph, stale-mtime siblings) plus any stray
            // files under <dump>.hprof-cache — not just the entry matching the
            // current options hash.
            let root =
                hprof_analyzer::cache::CacheDir::cache_root_for(std::path::Path::new(&dump))?;
            if !root.exists() {
                println!("No cache for: {dump}");
                return Ok(());
            }
            let mut removed = 0usize;
            let mut total_bytes = 0u64;
            let rd = match std::fs::read_dir(&root) {
                Ok(r) => r,
                Err(e) => {
                    return Err(anyhow::Error::new(e)
                        .context(format!("cannot read cache directory {}", root.display())));
                }
            };
            for entry in rd.flatten() {
                let sz = dir_size_recursive(&entry.path());
                let name = entry.file_name();
                if let Err(e) = if entry.path().is_dir() {
                    std::fs::remove_dir_all(entry.path())
                } else {
                    std::fs::remove_file(entry.path())
                } {
                    eprintln!("warning: could not remove {}: {e}", name.to_string_lossy());
                    continue;
                }
                removed += 1;
                total_bytes += sz;
                println!(
                    "  removed {} ({})",
                    name.to_string_lossy(),
                    fmt_size_mib(sz)
                );
            }
            let _ = std::fs::remove_dir(&root);
            println!(
                "Cache cleared for: {dump} — {removed} entr{} removed, {} total",
                if removed == 1 { "y" } else { "ies" },
                fmt_size_mib(total_bytes)
            );
        }
        HeapCmd::FieldName { dump, src, edge } => {
            let sess = load(&dump, CacheMode::Graph)?;
            let pool = sess.field_name_pool.as_deref().ok_or_else(|| {
                std::io::Error::other(
                    "Field name pool not available — the cache was built without --ref-paths. \
                     Re-analyze with `heap load --with-graph` after clearing the cache.",
                )
            })?;
            if pool.len() <= 1 {
                return Err(std::io::Error::other(
                    "Field names were not captured during analysis. \
                     Clear the cache and re-analyze with `--with-graph`.",
                )
                .into());
            }
            let (fwd_off, _fwd_tgt) = sess.cache.read_forward_edges()?.ok_or_else(|| {
                std::io::Error::other("graph.bin missing — load with --with-graph")
            })?;
            let fwd_field_idx = sess
                .cache
                .read_fwd_field_idx()?
                .ok_or_else(|| std::io::Error::other("fwd_field_idx missing from graph.bin"))?;
            let src_usize = src as usize;
            let n = fwd_off.len().saturating_sub(1);
            if src_usize >= n {
                return Err(std::io::Error::other(format!(
                    "src {src} out of range (heap has {n} objects)"
                ))
                .into());
            }
            let edge_start = fwd_off[src_usize] as usize;
            let edge_end = fwd_off[src_usize + 1] as usize;
            let total_edges = edge_end - edge_start;
            let ei = edge as usize;
            if ei >= total_edges {
                return Err(std::io::Error::other(format!(
                    "edge {ei} out of range — object {src} has {total_edges} outbound edge(s)"
                ))
                .into());
            }
            let pool_idx = fwd_field_idx[edge_start + ei] as usize;
            let field_name = pool.get(pool_idx).map(|s| s.as_str()).unwrap_or("");
            if field_name.is_empty() {
                println!("(unnamed edge — array element or synthetic reference)");
            } else {
                println!("{field_name}");
            }
        }
        HeapCmd::DominatorPath { dump, index, json } => {
            let sess = load(&dump, CacheMode::Full)?;
            let result = hprof_analyzer::heap_ops::dominator_path(&sess, index)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let path = result["path"].as_array().unwrap();
                println!(
                    "Dominator path for object #{index} ({} steps):\n",
                    path.len()
                );
                for (i, node) in path.iter().enumerate() {
                    let prefix = if i == 0 { "→" } else { "  ↑" };
                    println!(
                        "{prefix} #{} {}  shallow={}  retained={}",
                        node["index"],
                        node["class"].as_str().unwrap_or("?"),
                        node["shallow_bytes"],
                        hprof_analyzer::report::format_bytes(
                            node["retained_bytes"].as_u64().unwrap_or(0)
                        ),
                    );
                }
            }
        }
        HeapCmd::Outbound {
            dump,
            index,
            limit,
            json,
        } => {
            let sess = load(&dump, CacheMode::Graph)?;
            let result = hprof_analyzer::heap_ops::outbound_references(&sess, index, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let total = result["total_outbound_references"].as_u64().unwrap_or(0);
                let shown = result["shown"].as_u64().unwrap_or(0);
                println!(
                    "Object #{index} references {total} object(s){}:",
                    if total > shown {
                        format!(" (showing first {shown})")
                    } else {
                        String::new()
                    },
                );
                for r in result["refs"].as_array().unwrap_or(&vec![]) {
                    println!(
                        "  → #{} {}  shallow={}  retained={}",
                        r["target_index"],
                        r["target_class"].as_str().unwrap_or("?"),
                        r["target_shallow"],
                        hprof_analyzer::report::format_bytes(
                            r["target_retained"].as_u64().unwrap_or(0)
                        ),
                    );
                }
            }
        }
        HeapCmd::GcRoots { dump, limit, json } => {
            let sess = load(&dump, CacheMode::Full)?;
            let result = hprof_analyzer::heap_ops::gc_roots(&sess, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let total = result["total_gc_roots"].as_u64().unwrap_or(0);
                let shown = result["shown"].as_u64().unwrap_or(0);
                println!(
                    "GC roots: {total} total{}:\n",
                    if result["truncated"].as_bool().unwrap_or(false) {
                        format!(" (showing first {shown})")
                    } else {
                        String::new()
                    },
                );
                for r in result["roots"].as_array().unwrap_or(&vec![]) {
                    let shallow = r["shallow_bytes"].as_u64().unwrap_or(0);
                    let retained = r["retained_bytes"].as_u64().unwrap_or(0);
                    println!(
                        "  #{:<8} {:>10} shallow  {:>12} retained  {}",
                        r["object_index"],
                        hprof_analyzer::report::format_bytes(shallow),
                        hprof_analyzer::report::format_bytes(retained),
                        r["class"].as_str().unwrap_or("?"),
                    );
                }
            }
        }
        HeapCmd::RetainedSet {
            dump,
            index,
            limit,
            class_filter,
            json,
        } => {
            let sess = load(&dump, CacheMode::Full)?;
            let result = hprof_analyzer::heap_ops::retained_set(
                &sess,
                index,
                limit,
                class_filter.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let root_class = result["root_class"].as_str().unwrap_or("?");
                let root_ret = result["root_retained_bytes"].as_u64().unwrap_or(0);
                let total_obj = result["total_objects_in_subtree"].as_u64().unwrap_or(0);
                println!(
                    "Retained set of #{index} ({root_class}, {})\n\
                     Subtree: {total_obj} objects\n",
                    hprof_analyzer::report::format_bytes(root_ret),
                );
                println!(
                    "{:<60} {:>6} {:>12} {:>16}",
                    "Class", "Depth", "Shallow", "Retained"
                );
                println!("{}", "-".repeat(96));
                for obj in result["objects"].as_array().unwrap_or(&vec![]) {
                    println!(
                        "{:<60} {:>6} {:>12} {:>16}",
                        obj["class"].as_str().unwrap_or("?"),
                        obj["depth"],
                        obj["shallow_bytes"],
                        hprof_analyzer::report::format_bytes(
                            obj["retained_bytes"].as_u64().unwrap_or(0)
                        ),
                    );
                }
                if !result["class_summary"]
                    .as_array()
                    .unwrap_or(&vec![])
                    .is_empty()
                {
                    println!("\nClass summary (top 20 by retained):");
                    println!("{:<60} {:>8} {:>16}", "Class", "Count", "Retained");
                    println!("{}", "-".repeat(86));
                    for row in result["class_summary"].as_array().unwrap_or(&vec![]) {
                        println!(
                            "{:<60} {:>8} {:>16}",
                            row["class"].as_str().unwrap_or("?"),
                            row["count"],
                            hprof_analyzer::report::format_bytes(
                                row["total_retained"].as_u64().unwrap_or(0)
                            ),
                        );
                    }
                }
            }
        }
        HeapCmd::FindIncomingByClass {
            dump,
            class,
            limit,
            json,
        } => {
            let sess = load(&dump, CacheMode::Graph)?;
            let result = hprof_analyzer::heap_ops::find_incoming_by_class(&sess, &class, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                let matched = result["matched_instances"].as_u64().unwrap_or(0);
                let total = result["total_target_nodes"].as_u64().unwrap_or(0);
                println!(
                    "Inbound references to {:?} ({matched} instances with edges, {total} total matches):\n",
                    class,
                );
                if matched == 0 {
                    println!("No instances found matching that class name.");
                } else {
                    println!(
                        "{:<60} {:>10} {:>16} {:>16}",
                        "Source Class", "Ref Count", "Total Shallow", "Total Retained"
                    );
                    println!("{}", "-".repeat(104));
                    for row in result["rows"].as_array().unwrap_or(&vec![]) {
                        println!(
                            "{:<60} {:>10} {:>16} {:>16}",
                            row["src_class"].as_str().unwrap_or("?"),
                            row["ref_count"],
                            row["total_src_shallow"],
                            hprof_analyzer::report::format_bytes(
                                row["total_src_retained"].as_u64().unwrap_or(0)
                            ),
                        );
                    }
                }
                let hint = result["_hint"].as_str().unwrap_or("");
                if !hint.is_empty() {
                    println!("\nNote: {hint}");
                }
            }
        }
        HeapCmd::ExportDb {
            dump,
            output,
            no_edges,
            no_strings,
        } => {
            // Load in Graph mode if edges are requested and the graph cache exists;
            // fall back to Full mode otherwise.
            let mut want_edges = !no_edges;
            let mode = if want_edges {
                let graph_cached =
                    hprof_analyzer::cache::CacheDir::for_dump(std::path::Path::new(&dump))
                        .map(|c| c.is_valid(CacheMode::Graph))
                        .unwrap_or(false);
                if graph_cached {
                    CacheMode::Graph
                } else {
                    eprintln!(
                        "hint: graph cache not found — run `hprof-analyzer heap load \
                         --with-graph {dump}` first for reference edges. Exporting without edges."
                    );
                    want_edges = false;
                    CacheMode::Full
                }
            } else {
                CacheMode::Full
            };
            let sess = load(&dump, mode)?;
            truncation_gate(&sess, &dump)?;
            let opts = hprof_analyzer::export_db::ExportDbOptions {
                include_edges: want_edges,
                include_strings: !no_strings,
            };
            let show_progress = std::io::stderr().is_terminal();
            hprof_analyzer::export_db::export_db(&sess, &output, &opts, &|stage| {
                if show_progress {
                    eprint!("\r\x1b[K[export-db] {stage}");
                }
            })?;
            if show_progress {
                eprintln!();
            }
        }
        HeapCmd::Server { dump, port } => {
            // Try Graph mode first (needed for find-incoming, field-name);
            // fall back to Full if graph cache isn't available.
            let graph_cached =
                hprof_analyzer::cache::CacheDir::for_dump(std::path::Path::new(&dump))
                    .map(|c| c.is_valid(CacheMode::Graph))
                    .unwrap_or(false);
            let mode = if graph_cached {
                CacheMode::Graph
            } else {
                CacheMode::Full
            };
            let sess = load(&dump, mode)?;
            let state = hprof_analyzer::heap_server::HeapServerState {
                dump_path: dump.clone(),
                graph_cached,
                sess: std::sync::Arc::new(sess),
                lib_opts: lib_opts.clone(),
            };
            hprof_analyzer::heap_server::run_heap_server(
                state,
                port.unwrap_or(hprof_analyzer::heap_server::DEFAULT_PORT),
            )?;
        }
    }
    Ok(())
}

fn list_caches(path: &str) {
    let p = std::path::Path::new(path);
    let rd = match std::fs::read_dir(p) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Cannot read directory {path}: {e}");
            return;
        }
    };
    let mut found = false;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".hprof-cache") {
            found = true;
            print_cache_entries(&entry.path());
        }
    }
    if !found {
        println!("No cache directories found in {path}");
    }
}

/// Print one line per cache entry (hash subdir) under `root`, with an honest
/// size in MiB — empty dirs print "(empty)" instead of a misleading "0.0 MB".
fn print_cache_entries(root: &std::path::Path) {
    if !root.exists() {
        println!("No cache for: {}", root.display());
        return;
    }
    let rd = match std::fs::read_dir(root) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Cannot read cache directory {}: {e}", root.display());
            return;
        }
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    if entries.is_empty() {
        println!("{}: (empty)", root.display());
        return;
    }
    for entry in entries {
        let path = entry.path();
        let size = dir_size_recursive(&path);
        let label = if size == 0 {
            "(empty)".to_string()
        } else {
            fmt_size_mib(size)
        };
        println!("{}: {}", path.display(), label);
    }
}

fn dir_size_recursive(path: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    rd.flatten()
        .map(|e| {
            let m = e.metadata().ok();
            match m {
                Some(m) if m.is_dir() => dir_size_recursive(&e.path()),
                Some(m) => m.len(),
                None => 0,
            }
        })
        .sum()
}

fn qval_to_json(v: &hprof_analyzer::query::model::QueryValue) -> serde_json::Value {
    hprof_analyzer::heap_ops::query_value_to_json(v)
}

fn print_dom_tree(node: &serde_json::Value, indent: usize) {
    let pad = "  ".repeat(indent);
    let class = node["class"].as_str().unwrap_or("?");
    let retained = node["retained_bytes"].as_u64().unwrap_or(0);
    let index = node["index"].as_u64().unwrap_or(0);
    println!(
        "{pad}{class} (#{index}) — {} retained",
        hprof_analyzer::report::format_bytes(retained)
    );
    if let Some(children) = node["children"].as_array() {
        for child in children {
            print_dom_tree(child, indent + 1);
        }
    }
}

/// File-type classification for a bash completion flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BashFileKind {
    Hprof,
    Json,
}

/// Walk the Clap command tree and return a map of `--flag` → `BashFileKind`
/// for every named option whose help text indicates it accepts a heap dump
/// (`.hprof`) or a JSON report (`.json`).  New args are picked up automatically
/// as long as their help text follows the same convention.
fn classify_bash_flags(cmd: &clap::Command) -> std::collections::HashMap<String, BashFileKind> {
    let mut out = std::collections::HashMap::new();
    classify_bash_flags_rec(cmd, &mut out);
    out
}

fn classify_bash_flags_rec(
    cmd: &clap::Command,
    out: &mut std::collections::HashMap<String, BashFileKind>,
) {
    use clap::ValueHint;
    for arg in cmd.get_arguments() {
        if !matches!(arg.get_value_hint(), ValueHint::FilePath) {
            continue;
        }
        // Classify by value_name convention:
        //   HPROF → heap dump input  (*.hprof *.hprof.gz …)
        //   JSON  → report JSON input (*.json *.json.gz)
        // Developers adding a new flag that accepts a dump should set
        // `value_name = "HPROF"` (or "JSON") to get automatic filtering.
        // Fallback: also check the help text for `.hprof` / `.json report`.
        let vname = arg
            .get_value_names()
            .and_then(|v| v.first())
            .map(|s| s.as_str().to_ascii_uppercase())
            .unwrap_or_default();
        let help = arg
            .get_help()
            .map(|s| s.to_string())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let kind = if vname == "HPROF" || help.contains(".hprof") || help.contains("heap dump") {
            Some(BashFileKind::Hprof)
        } else if vname == "JSON" || (help.contains(".json") && help.contains("report")) {
            Some(BashFileKind::Json)
        } else {
            None
        };
        if let Some(kind) = kind {
            if let Some(long) = arg.get_long() {
                out.insert(format!("--{long}"), kind);
            }
        }
    }
    for sub in cmd.get_subcommands() {
        classify_bash_flags_rec(sub, out);
    }
}

/// Patch the clap-generated bash completion script to filter file completions
/// by extension for hprof and JSON report args.
///
/// For each named arg that takes a heap dump or JSON report, replaces the bare
/// `compgen -f "${cur}"` with a filtered version that includes directories
/// (for navigation) and only files matching the relevant extensions.
fn patch_bash_completions(
    script: &str,
    flags: &std::collections::HashMap<String, BashFileKind>,
) -> String {
    // Regex patterns for grep -E filtering.
    const HPROF_PATTERN: &str = r"\.(hprof|hprof\.gz|hprof\.zip|tgz|tar\.gz)$";
    const JSON_PATTERN: &str = r"\.(json|json\.gz)$";

    let lines: Vec<&str> = script.lines().collect();
    let mut out = String::with_capacity(script.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        // Look for a case arm line ending in `)` starting with `--flag`.
        // Handles `--flag)` and `--flag|-s)`.
        let trimmed = line.trim();
        let pending_kind: Option<BashFileKind> =
            if trimmed.ends_with(')') && trimmed.starts_with("--") {
                let flag_token: &str = trimmed
                    .trim_end_matches(')')
                    .split('|')
                    .next()
                    .unwrap_or("")
                    .trim();
                flags.get(flag_token).copied()
            } else {
                None
            };

        if let Some(kind) = pending_kind {
            out.push_str(line);
            out.push('\n');
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                let nt = next.trim();
                if nt.starts_with("COMPREPLY=($(compgen -f") {
                    let pattern = match kind {
                        BashFileKind::Hprof => HPROF_PATTERN,
                        BashFileKind::Json => JSON_PATTERN,
                    };
                    // Directories for navigation + extension-filtered files.
                    let indent = &next[..next.len() - next.trim_start().len()];
                    out.push_str(&format!(
                        "{indent}COMPREPLY=( $(compgen -d -- \"${{cur}}\") $(compgen -f -- \"${{cur}}\" | grep -E '{pattern}') )\n"
                    ));
                } else {
                    out.push_str(next);
                    out.push('\n');
                }
                let nt2 = next.trim();
                if nt2 == ";;" || nt2 == "esac" {
                    break;
                }
                i += 1;
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
        i += 1;
    }

    // Preserve trailing-newline parity with the input.
    if out.ends_with('\n') && !script.ends_with('\n')
        || out.ends_with("\n\n") && script.ends_with('\n')
    {
        out.truncate(out.len() - 1);
    }
    out
}

/// The default (no-subcommand) command: sniff the input and either run the
/// full analyze pipeline (HPROF) or re-render a saved Report JSON.
fn patch_zsh_completions(script: &str) -> String {
    // clap emits `_files` for every FilePath hint, completing all files.
    // Patch the generated zsh script line-by-line: for args that accept heap
    // dumps or JSON reports, replace the bare `_files` action with an
    // extension-filtered variant. Output paths and other file args stay as-is.
    const HPROF_GLOB: &str = r#"_files -g "*.hprof *.hprof.gz *.hprof.zip *.tgz *.tar.gz""#;
    const JSON_GLOB: &str = r#"_files -g "*.json *.json.gz""#;

    // clap puts the optional `input` and `output` positionals before the subcommand
    // position in _arguments, so typing a subcommand name (e.g. "heap") consumes it
    // as `input` and file completions bleed in alongside subcommand names.  Fix by
    // moving the subcommand and state specs first, then adjusting the $line index
    // (subcommand is now $line[1] instead of $line[3]).
    let script = fix_toplevel_subcommand_order(script);

    let result: String = script
        .lines()
        .map(|line| {
            if !line.contains(":_files'") {
                return format!("{line}\n");
            }
            let is_hprof = line.contains(":input -- ")
                || line.contains(":input:_files'")
                || line.contains(":dump -- ")
                || line.contains(":path -- Path to the .hprof")
                || line.contains("::path -- Path to the .hprof")
                || line.contains("--dump=[")
                || line.contains(":output -- Output path (.hprof")
                || line.contains(":input -- Path to the heap dump");
            let is_json = line.contains(":ours -- ") || line.contains("::reports -- Report JSON");

            if is_hprof {
                format!("{}\n", line.replace(":_files'", &format!(":{HPROF_GLOB}'")))
            } else if is_json {
                format!("{}\n", line.replace(":_files'", &format!(":{JSON_GLOB}'")))
            } else {
                format!("{line}\n")
            }
        })
        .collect();

    if script.ends_with('\n') && result.ends_with("\n\n") {
        result[..result.len() - 1].to_owned()
    } else {
        result
    }
}

/// clap generates the top-level `_arguments` block with the optional `input` and `output`
/// positionals *before* the subcommand spec.  zsh processes these in order, so the first
/// word after the program name (e.g. "heap") is consumed as the `input` positional rather
/// than as a subcommand, which causes file completions to bleed into subcommand positions.
///
/// This function swaps the order so the subcommand spec comes first:
///   before: ::input … :: :_hprof-analyzer_commands  *::: :->hprof-analyzer
///   after:  :: :_hprof-analyzer_commands  *::: :->hprof-analyzer  ::input … ::output …
///
/// It also updates the three `$line[3]` references in the state dispatcher to `$line[1]`
/// since the subcommand is now the first positional.
fn fix_toplevel_subcommand_order(script: &str) -> String {
    // Match the 4-line block that ends the top-level _arguments spec.  These lines are
    // unique: no subcommand's own _arguments block has an "::input -- A `.hprof`" line.
    let input_marker = "'::input -- A ";
    let output_marker = "'::output -- ";
    let cmd_marker = r#"":: :_hprof-analyzer_commands" \"#;
    let state_marker = r#""*::: :->hprof-analyzer" \"#;

    let lines: Vec<&str> = script.lines().collect();
    let Some(block_start) = lines.windows(4).position(|w| {
        w[0].contains(input_marker)
            && w[1].contains(output_marker)
            && w[2].trim() == cmd_marker
            && w[3].trim() == state_marker
    }) else {
        return script.to_owned();
    };

    // Rebuild the script with the subcommand + state lines moved before input/output.
    let mut out = String::with_capacity(script.len());
    for (i, line) in lines.iter().enumerate() {
        if i == block_start {
            // Emit: subcommand spec, state spec, input, output (swapped order)
            out.push_str(lines[block_start + 2]);
            out.push('\n');
            out.push_str(lines[block_start + 3]);
            out.push('\n');
            out.push_str(lines[block_start]);
            out.push('\n');
            out.push_str(lines[block_start + 1]);
            out.push('\n');
        } else if i > block_start && i < block_start + 4 {
            // Already emitted above; skip.
        } else {
            // Fix the three $line[3] references in the top-level state dispatcher.
            // They all appear within ~10 lines after the state marker.
            let fixed = line.replace("$line[3]", "$line[1]");
            out.push_str(&fixed);
            out.push('\n');
        }
    }

    // lines() strips the trailing newline; re-add exactly one if the input had one.
    if out.ends_with('\n') && (!script.ends_with('\n') || out.ends_with("\n\n")) {
        out.truncate(out.len() - 1);
    }
    out
}

fn run_default(cli: Cli) {
    let Some(input) = cli.input else {
        // No subcommand and no input: this is a usage error, so write help to
        // stderr (not stdout) and exit 2, matching clap's own missing-arg path.
        let mut cmd = Cli::command();
        let _ = cmd.write_help(&mut io::stderr());
        eprintln!();
        process::exit(2);
    };

    if input_is_hprof(&input) {
        let show_progress = match cli.progress {
            ProgressWhen::Always => true,
            ProgressWhen::Never => false,
            ProgressWhen::Auto => !cli.verbose && std::io::stderr().is_terminal(),
        };
        progress::set_enabled(show_progress);
        trace::set_enabled(cli.trace_rss);
        if cli.perf_report.is_some() {
            trace::perf_enable();
        }
        let fmt = if cli.dev || cli.bundle_path.is_some() {
            // --dev implies HTML unless an explicit format or .html extension already means HTML.
            let base = resolve_format(cli.format, cli.output.as_deref());
            if base != OutputFormat::Html {
                OutputFormat::Html
            } else {
                base
            }
        } else {
            resolve_format(cli.format, cli.output.as_deref())
        };
        let opts = cli.detail.options();
        let user_categories = resolve_categories(&cli.category, cli.category_config.as_deref());
        let mut opts = AnalyzeOptions {
            find_duplicates: cli.find_duplicates || cli.full_analysis,
            collections: cli.collections || cli.full_analysis,
            collection_config: cli.collection_config.clone(),
            coll_descs: crate::collection_config::load_collection_descs(
                cli.collection_config.as_deref(),
            ),
            queries: cli.query.clone(),
            query_file: cli.query_file.clone(),
            query_path_depth: cli.query_path_depth,
            // Analyze defaults to raw (all); --reachable-only opts into pruning.
            reachable_only: cli.reachable_only,
            ref_paths: cli.ref_paths,
            field_stats: cli.field_stats,
            obj_graph: cli.obj_graph.is_some() || cli.full_analysis,
            force_unreachable_dominator: cli.full_analysis,
            dev_report: cli.dev || cli.bundle_path.is_some(),
            bundle_path: cli.bundle_path.clone(),
            categories: user_categories,
            ..opts
        };
        if let Some(n) = cli.hist_root_path_top {
            opts.hist_root_path_top = n;
        }
        opts.report_size = match cli
            .obj_graph
            .as_deref()
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("medium") => crate::opts::ReportSize::Default,
            Some("large") => crate::opts::ReportSize::Large,
            None | Some("small") => crate::opts::ReportSize::Small,
            Some(other) => {
                eprintln!(
                    "error: unknown --obj-graph tier '{other}' (expected: small, medium, large)"
                );
                std::process::exit(2);
            }
        };
        // D-05: only apply --size when explicitly specified; don't let the default
        // silently override the --obj-graph tier that was already set above.
        if let Some(ref size_str) = cli.size {
            opts.report_size = match size_str.to_ascii_lowercase().as_str() {
                "small" => crate::opts::ReportSize::Small,
                "default" => crate::opts::ReportSize::Default,
                "large" => crate::opts::ReportSize::Large,
                "max" => crate::opts::ReportSize::Max,
                other => {
                    eprintln!(
                        "error: unknown --size tier '{other}' (expected: small, default, large, max)"
                    );
                    std::process::exit(2);
                }
            };
        }
        // Build the MAT index emitter when --mat DIR is set. The prefix is the
        // input basename with a trailing `.hprof[.gz/.tar.gz]` stripped, matching how
        // MAT names its cache files (`dump_.hprof` -> `dump_.<kind>.index`).
        let mat = match cli.mat.as_deref() {
            Some(dir) => {
                let base = std::path::Path::new(&input)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("dump");
                let prefix = base
                    .strip_suffix(".hprof.tar.gz")
                    .or_else(|| base.strip_suffix(".hprof.gz"))
                    .or_else(|| base.strip_suffix(".tar.gz"))
                    .or_else(|| base.strip_suffix(".tgz"))
                    .or_else(|| base.strip_suffix(".hprof"))
                    .unwrap_or(base);
                match mat::MatEmitter::new(dir, prefix, cli.mat_binary.as_deref()) {
                    Ok(e) => Some(e),
                    Err(e) => fail(format!(
                        "cannot create MAT index dir '{}': {e}",
                        dir.display()
                    )),
                }
            }
            None => None,
        };
        let result = if cli.cache {
            if mat.is_some() || cli.obj_graph.is_some() || cli.dev || cli.bundle_path.is_some() {
                fail(
                    "--cache cannot be combined with --mat, --obj-graph, --dev or --bundle-path \
                     (the cached pipeline does not produce them); drop one of the two",
                );
            }
            run_cached(&input, cli.output.as_deref(), fmt, opts)
        } else {
            run(
                &input,
                cli.output.as_deref(),
                fmt,
                cli.verbose,
                cvec::Codec::Deflate1,
                opts,
                mat,
            )
        };
        // Written for failed runs too: a breakdown up to the failure helps most.
        if let Some(path) = &cli.perf_report {
            if let Err(e) = trace::write_perf_report(path) {
                eprintln!(
                    "warning: could not write --perf-report {}: {e}",
                    path.display()
                );
            }
        }
        if let Err(e) = result {
            fail_analyze(&input, &e);
        }
    } else {
        // Re-render path. Analyze-only flags have no effect here — refuse them
        // with a hint rather than silently ignoring them.
        if cli.collections {
            fail(
                "--collections has no effect when re-rendering a saved report; \
                  re-run on the .hprof dump to include it",
            );
        }
        if cli.collection_config.is_some() {
            fail(
                "--collection-config has no effect when re-rendering a saved report; \
                  re-run on the .hprof dump to use it",
            );
        }
        if cli.find_duplicates {
            fail(
                "--find-duplicates has no effect when re-rendering a saved report; \
                  re-run on the .hprof dump to include it",
            );
        }
        if cli.mat.is_some() {
            fail(
                "--mat has no effect when re-rendering a saved report; \
                  re-run on the .hprof dump to emit MAT index files",
            );
        }
        if cli.detail != DetailLevel::Default {
            fail(
                "--detail has no effect when re-rendering a saved report; \
                  re-run on the .hprof dump to change output caps",
            );
        }
        // --verbose / --trace-rss / --progress are analyze-pipeline diagnostics;
        // they are harmless no-ops on the fast re-render path, so we accept them
        // silently rather than refuse them (unlike the data-affecting flags above).
        let fmt = resolve_format(cli.format, cli.output.as_deref());
        match render_report(&input, fmt) {
            Ok(text) => {
                if let Err(e) = write_output(cli.output.as_deref(), &text) {
                    let target = cli.output.as_deref().unwrap_or("<stdout>");
                    fail(format!("cannot write '{target}': {e}"));
                }
            }
            Err(e) => fail(render_error_hint(&input, &e)),
        }
    }
}

/// Like `analyze_to_report`, but also returns the per-object retained-size array
/// so callers (e.g. the HTTP server) can reuse it for OQL queries without a
/// full re-scan of the dump.
pub(crate) fn analyze_to_report_with_retained(
    source: &crate::source::HprofSource,
    opts: &AnalyzeOptions,
) -> std::io::Result<(crate::report::Report, Vec<u64>)> {
    analyze_to_report_inner(source, opts)
}

fn analyze_to_report_inner(
    source: &crate::source::HprofSource,
    opts: &AnalyzeOptions,
) -> std::io::Result<(crate::report::Report, Vec<u64>)> {
    // Wall-clock timing of the post-pass2 "dark phase" (obj-graph capture,
    // dominators, retained, build_model) to localize the runtime sink. The pass2
    // t_phase! markers reset to 0 at Pass2::build start, so "2b scan done" is
    // pass2-relative, not wall — these markers close that gap. Gated on
    // HPROF_TIMING like the pass2 markers; zero cost otherwise.
    let _t_pipe = std::time::Instant::now();
    macro_rules! t_pipe {
        ($label:expr) => {
            if trace::perf_enabled() {
                trace::mark(&format!("pipeline/{}", $label));
            }
            if std::env::var_os("HPROF_TIMING").is_some() {
                eprintln!(
                    "[timing] {}: {:.3}s",
                    $label,
                    _t_pipe.elapsed().as_secs_f64()
                );
            }
        };
    }
    let p1 = pass1::Pass1::run(source, false)?;
    let truncated_input = p1.truncated_input;
    let redacted = p1.redacted;

    if p1.class_ids.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "dump has {} objects, exceeding the {} (u32::MAX) limit of the \
                 analyzer's index scheme; cannot analyze",
                p1.class_ids.len(),
                u32::MAX
            ),
        ));
    }

    let compress = cvec::Codec::Deflate1;

    let mut no_in_sets = std::collections::HashMap::new();
    let mut no_exists_bools = std::collections::HashMap::new();
    let (
        mut g,
        mut inbound,
        shallow_c,
        class_idx_c,
        alloc_serial_c,
        _query_state,
        _refwalk_csr,
        _string_values,
        _string_values_truncated,
    ) = pass2::Pass2::build(
        source,
        p1,
        compress,
        opts,
        &[],
        &mut no_in_sets,
        &mut no_exists_bools,
    )?;
    t_pipe!("pass2 done");

    inbound.compress_id_map(compress)?;

    // parent_pre is compressed as the DFS emits it (never dense next to the
    // forward CSR + dfn); restores to the identical array. See run_once.
    let (rpo, streamed_parent_pre) = if compress != cvec::Codec::None {
        #[cfg(feature = "native")]
        let parent_pre_codec = cvec::Codec::Zstd1;
        #[cfg(not(feature = "native"))]
        let parent_pre_codec = cvec::Codec::Deflate1;
        let mut b = cvec::CompressedU32Builder::new(parent_pre_codec)?;
        let dfn = rpo_dfs::rpo_dfs_into(
            g.n,
            &g.gc_root_indices,
            &g.fwd_offsets,
            &g.fwd_targets,
            &mut |p| b.push(p),
        )?;
        (
            rpo_dfs::RpoResult {
                parent_pre: Vec::new(),
                dfn,
                vertex: Vec::new(),
            },
            Some(b),
        )
    } else {
        (
            rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets),
            None,
        )
    };
    t_pipe!("rpo done");

    {
        g.unreachable_retained = unreachable_retained::compute_unreachable_retained(
            g.n,
            &rpo.dfn,
            &g.fwd_offsets,
            &g.fwd_targets,
            &shallow_c,
            &class_idx_c,
            g.class_names.len(),
            &g.class_obj_class_idx,
            &g.class_names,
            opts.force_unreachable_dominator,
        )?;
    }
    t_pipe!("unreachable_retained done");

    // Mirror of the early-drop in run(): for large dumps taking the rescan-inbound
    // path that have no features needing the fwd CSR before inbound dispatch, drop
    // it now to remove ~7-8 GB from the compress_parent_pre peak window.
    if !opts.obj_graph && !opts.field_stats && inbound.total_inb > 1_000_000_000 {
        drop(std::mem::take(&mut g.fwd_targets));
        drop(std::mem::take(&mut g.fwd_offsets));
    }

    let mut rpo = rpo;
    let (parent_pre_count, parent_pre_c) = match streamed_parent_pre {
        Some(b) => (b.len(), Some(b.finish()?)),
        None => (rpo.parent_pre.len(), None),
    };

    // Capture type-reference graph (class-pair counts) inline, then per-object
    // edges for the top-500K objects by shallow size (feeds click-through view).
    // g.class_idx is compressed into class_idx_c at this point; restore it
    // transiently for the scan (matching the run() path).
    if opts.obj_graph {
        g.class_idx = class_idx_c.restore()?;
        let (pairs, pair_fields, obj_graph) = crate::pass2::capture_type_ref_and_obj_graph(
            &g,
            &g.class_idx.clone(),
            500_000,
            opts.report_size.edge_cap(),
        );
        crate::trace::drop_vec(std::mem::take(&mut g.class_idx));
        g.type_ref_pairs = Some(pairs);
        g.type_ref_pair_fields = Some(pair_fields);
        g.obj_graph_edges = Some(obj_graph);
        // fwd_field_name_idx and field_name_pool were only needed for the
        // capture above; drop them now to free ~160 MB before inbound.
        g.fwd_field_name_idx = None;
        g.field_name_pool = None;
        crate::trace::probe("main: after capture_type_ref_and_obj_graph");
    }

    // When --field-stats is requested, save the fwd CSR before inbound consumes it.
    // It is restored into g after retained computation so build_field_stats can use it.
    let field_stats_fwd: Option<(Vec<u32>, crate::chunkvec::ChunkU32)> = if opts.field_stats {
        let total_edges = g.fwd_offsets.last().copied().unwrap_or(0) as usize;
        let fwd_off_copy = g.fwd_offsets.clone();
        let mut fwd_tgt_copy = crate::chunkvec::ChunkU32::zeroed(total_edges);
        for i in 0..total_edges {
            fwd_tgt_copy.set(i, g.fwd_targets.get(i));
        }
        Some((fwd_off_copy, fwd_tgt_copy))
    } else {
        None
    };

    // build_from_fwd needs dfn alive; it is cleared afterward (matching run()).
    // Large dumps: drop fwd_targets first and rescan HPROF to avoid the
    // inb_flat+fwd_targets peak (saves ~7-10 GB on 30G+ dumps).
    let (inb_block_off, inb_data) = if inbound.total_inb > 1_000_000_000 {
        drop(std::mem::take(&mut g.fwd_targets));
        drop(std::mem::take(&mut g.fwd_offsets));
        inbound.build_mat_scan(&rpo.dfn, |_src, _fwd| Ok(()))?
    } else {
        inbound.build_from_fwd(
            std::mem::take(&mut g.fwd_offsets),
            std::mem::take(&mut g.fwd_targets),
            &rpo.dfn,
        )?
    };

    // Rebuild vertex while dfn is still live; then free dfn.
    let count = parent_pre_count;
    rpo.vertex = rpo_dfs::rebuild_vertex(&rpo.dfn, count);
    rpo.dfn = Vec::new();

    if let Some(c) = parent_pre_c {
        rpo.parent_pre = c.restore()?;
    }

    g.idom =
        dominator::compute_dominators(g.n, rpo, &g.gc_root_indices, &inb_block_off, &inb_data)?;
    drop(inb_block_off);
    drop(inb_data);

    let (dc_off, dc_tgt) = retained::build_dom_children_csr(g.n, &g.idom);
    let dc = retained::DomChildren::Dense {
        off: dc_off,
        tgt: dc_tgt,
    };

    if compress != cvec::Codec::None {
        g.shallow = shallow_c.restore()?;
        g.class_idx = class_idx_c.restore()?;
    }
    drop(shallow_c);
    drop(class_idx_c);

    let class_count = g.class_names.len();
    let (retained, has_same, depth_counts, loader_retained) =
        retained::compute_retained_with_loaders(
            g.n,
            &g.shallow,
            &g.class_idx,
            class_count,
            &g.class_obj_class_idx,
            g.jlc_idx,
            &dc,
            &g.class_loader_id,
        );
    g.loader_retained = loader_retained;
    g.retained = retained;
    g.has_same_class_ancestor = has_same;

    // Compute field_stats now (while the saved fwd clone is live and retained is populated),
    // then immediately free the clone to avoid carrying it through build_model's allocations.
    let precomputed_field_stats: Option<crate::report::FieldStats> =
        if let Some((fwd_off, fwd_tgt)) = field_stats_fwd {
            g.fwd_offsets = fwd_off;
            g.fwd_targets = fwd_tgt;
            let fs = crate::report::build_field_stats(&g);
            g.fwd_offsets = Vec::new();
            g.fwd_targets = crate::chunkvec::ChunkU32::default();
            Some(fs)
        } else {
            None
        };

    let alloc_sites = if !report::alloc_traces_have_frames(&g) {
        // Only frameless (dummy) traces: nothing to aggregate, skip the stream.
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(report::AllocSites {
            traces_present: false,
            sites: vec![],
        })
    } else if let Some(c) = alloc_serial_c {
        let mut agg = report::AllocAgg::new(&g, opts.alloc_sites_top);
        c.for_each_u32(|serial| agg.push(serial))?;
        let a = agg.finish();
        g.alloc_frames_by_serial = None;
        Some(a)
    } else {
        let a = report::build_alloc_sites(&g, opts.alloc_sites_top);
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(a)
    };

    let mut report = report::build_model(
        &mut g,
        dc,
        opts.leak_children_cap,
        &depth_counts,
        opts,
        alloc_sites,
        precomputed_field_stats,
        redacted,
    );
    // dc_off and dc_tgt were moved into build_model and freed early inside it.
    report.truncated_input = truncated_input;

    // Extract the per-object retained-size array before g is dropped.
    // The caller (analyze_to_report_with_retained) stores this for OQL reuse.
    let retained = std::mem::take(&mut g.retained);

    Ok((report, retained))
}

/// Decide whether `input` should run the analyze pipeline. True when the path
/// has a heap-dump (or container) extension OR the file content sniffs as an
/// HPROF dump (possibly inside a gzip/zip/tar container). `-` (stdin) is never
/// HPROF: a non-seekable pipe of a dump was never supported, and the render
/// path handles `-`.
fn input_is_hprof(input: &str) -> bool {
    if input == "-" {
        return false;
    }
    let lower = input.to_ascii_lowercase();
    // Gzip-compressed report re-render inputs are never dumps — the bare
    // `.gz` catch-all below would otherwise swallow them and route
    // `report.md.gz` / `report.json.gz` into the analyze pipeline.
    if lower.ends_with(".json.gz")
        || lower.ends_with(".md.gz")
        || lower.ends_with(".markdown.gz")
        || lower.ends_with(".html.gz")
        || lower.ends_with(".htm.gz")
    {
        return false;
    }
    if lower.ends_with(".hprof")
        || lower.ends_with(".hprof.gz")
        || lower.ends_with(".hprof.zip")
        || lower.ends_with(".gz")
        || lower.ends_with(".zip")
        || lower.ends_with(".tar")
        || lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
    {
        return true;
    }
    sniff_is_hprof(input)
}

/// True when `path` holds (or plausibly wraps) an HPROF dump. Unlike
/// [`looks_like_hprof`], this is container-aware: gzip streams are
/// decompressed for the head check, zip archives are searched for a
/// `.hprof` (or single) entry, and tar members are detected via the ustar
/// magic. Used both for input routing and for error hints — a gzip/zip/tar
/// input must never be told it "does not start with the HPROF magic" just
/// because the container's raw bytes differ.
fn sniff_is_hprof(path: &str) -> bool {
    use std::io::Read;
    if path == "-" {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    // Gzip: decompress the head (a few hundred bytes) and look for either the
    // HPROF magic or a tar member header. Re-open the file — the magic read
    // above consumed the first bytes, and the gzip header starts at offset 0.
    if magic[..2] == [0x1f, 0x8b] {
        // A .tar.gz / .tgz extension with gzip magic is always a plausible HPROF
        // container — even if truncation prevents decompressing 262 bytes, we must
        // not call it "not HPROF" and show the misleading "does not start with HPROF
        // magic" error. Accept it here and let the reader produce the right message.
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            return true;
        }
        let Ok(f2) = std::fs::File::open(path) else {
            return false;
        };
        // Use lenient decoding so a truncated gz stream still exposes whatever
        // bytes were decompressed.
        let truncated = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut gz = crate::reader::LenientGzDecoder::new(f2, truncated);
        let mut head = vec![0u8; 262];
        let mut filled = 0;
        while filled < head.len() {
            match gz.read(&mut head[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(_) => return false,
            }
        }
        let h = &head[..filled];
        return h.starts_with(b"JAVA PROFILE") || (filled >= 262 && &h[257..262] == b"ustar");
    }
    // Zip: any zip container is routed to the dump path; the zip reader then
    // reports precisely what is wrong (missing .hprof entry, corrupt archive).
    if magic[..2] == [0x50, 0x4b] {
        return true;
    }
    // Plain tar or raw HPROF: read the head and check the magics.
    let Ok(mut f2) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = vec![0u8; 262];
    let mut filled = 0;
    while filled < head.len() {
        match f2.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    let h = &head[..filled];
    h.starts_with(b"JAVA PROFILE") || (filled >= 262 && &h[257..262] == b"ustar")
}

/// Turn an `analyze` pipeline error into an actionable message. A missing input
/// file is the most common mistake, so name the path explicitly — but only when
/// the error is a bare `NotFound` from opening the input. Output-write failures
/// already carry a `cannot write '…'` message (see `run`), so leave those alone.
/// A file routed here on its `.hprof` extension but lacking the HPROF magic is
/// almost certainly a saved report JSON misnamed as a dump — say so.
fn analyze_error_hint(input: &str, e: &io::Error) -> String {
    let msg = e.to_string();
    if e.kind() == io::ErrorKind::NotFound && !msg.starts_with("cannot ") {
        return format!("cannot open '{input}': no such file or directory");
    }
    // A genuine dump (HPROF magic present, possibly inside a gzip/zip/tar
    // container) that hits EOF mid-record is almost always a truncated or
    // partially-copied file. Replace the raw internal reader message with a
    // user-actionable one.
    if e.kind() == io::ErrorKind::UnexpectedEof && sniff_is_hprof(input) {
        return format!(
            "'{input}' appears truncated or corrupt — hit end of file mid-record; \
             re-copy the .hprof dump and retry"
        );
    }
    // A file that neither is an HPROF dump nor sniffs as one inside a
    // gzip/zip/tar container is almost certainly a saved report JSON misnamed
    // as a dump. Suppress the raw IO error string and give a clean actionable
    // message instead.
    if input != "-" && std::fs::metadata(input).is_ok() && !sniff_is_hprof(input) {
        return format!(
            "'{input}' does not start with the HPROF magic; \
             if it is a saved report JSON, rename it without the .hprof \
             extension to re-render it"
        );
    }
    msg
}

/// Turn a `render` error into an actionable message. The most common mistake is
/// feeding the re-render path a *rendered* report (HTML/Markdown) instead of the
/// canonical `.json` it was rendered from; serde then fails with a bare
/// "invalid report JSON" that gives no clue what the file actually is. Sniff the
/// first non-whitespace bytes and name the likely format so the fix is obvious.
fn render_error_hint(input: &str, e: &io::Error) -> String {
    if e.kind() == io::ErrorKind::NotFound {
        return format!("cannot open '{input}': no such file or directory");
    }
    let msg = e.to_string();
    if msg.starts_with("invalid report JSON") && input != "-" {
        match sniff_report_kind(input) {
            Some("html") => {
                return format!(
                    "{msg}\n(hint: '{input}' looks like a rendered HTML report; \
                     re-render from the saved report JSON (.json/.json.gz), not \
                     the .html)"
                );
            }
            Some("markdown") => {
                return format!(
                    "{msg}\n(hint: '{input}' looks like a rendered Markdown report; \
                     re-render from the saved report JSON (.json/.json.gz))"
                );
            }
            _ => {
                return format!(
                    "{msg}\n(hint: expected a saved report JSON (.json/.json.gz); \
                     analyze a .hprof dump to produce one)"
                );
            }
        }
    }
    msg
}

/// Peek at the first non-whitespace bytes of `path` (transparently gunzipping a
/// gzip-magic prefix) to guess whether a non-JSON re-render input is a rendered
/// HTML report (`<`), a Markdown report (`#`/`|`), or unknown. Best-effort: any
/// read error yields `None`, and the caller falls back to a generic hint.
fn sniff_report_kind(path: &str) -> Option<&'static str> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head).ok()?;
    let head = &head[..n];
    // Transparently sniff through a gzip prefix so `.md.gz` / `.html.gz` are
    // classified too (matches how render_report gunzips its input).
    let decoded;
    let bytes: &[u8] = if head.starts_with(&[0x1f, 0x8b]) {
        let mut d = flate2::read::GzDecoder::new(head);
        let mut buf = Vec::new();
        // A short read is fine; we only need the leading bytes.
        let _ = d.read_to_end(&mut buf);
        if buf.is_empty() {
            return None;
        }
        decoded = buf;
        &decoded
    } else {
        head
    };
    let s = String::from_utf8_lossy(bytes);
    let t = s.trim_start();
    let lower = t.to_ascii_lowercase();
    if t.starts_with('<') || lower.contains("<!doctype") || lower.contains("<html") {
        return Some("html");
    }
    if t.starts_with('#') || t.starts_with('|') {
        return Some("markdown");
    }
    None
}

/// Returns true when a file could plausibly be a truncated (or tiny) HPROF dump,
/// .hprof.gz, or .hprof.tar.gz — i.e. `UnexpectedEof` is a truncation symptom
/// rather than a format error.  Excludes files whose first bytes clearly
/// identify them as a different format (e.g. JSON `{`).
fn could_be_truncated_hprof(path: &str) -> bool {
    use std::io::Read;
    if path == "-" {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 4];
    let n = f.read(&mut head).unwrap_or(0);
    if n == 0 {
        // Zero-byte file — could be an empty truncated dump.
        return true;
    }
    let h = &head[..n];
    // Clearly non-HPROF formats: JSON, HTML, XML, plain text
    if matches!(h[0], b'{' | b'[' | b'<' | b'"') {
        return false;
    }
    // gzip magic or HPROF "JAVA" prefix → plausibly truncated
    true
}

/// Read current process RSS from /proc/self/status (Linux only).
/// Returns 0 on any error or non-Linux platform.
fn rss_mb() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/status") {
            for line in s.lines() {
                if let Some(rest) = line.strip_prefix("VmRSS:") {
                    let kb: u64 = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    return kb as f64 / 1024.0;
                }
            }
        }
    }
    0.0
}

/// Log a phase name, elapsed seconds, and (Linux) RSS when `verbose`.
fn log(verbose: bool, phase: &str, elapsed: f64) {
    if verbose {
        let rss = rss_mb();
        if rss > 0.0 {
            eprintln!("{phase}: {elapsed:.2}s  RSS={rss:.0} MB");
        } else {
            eprintln!("{phase}: {elapsed:.2}s");
        }
    }
}

/// Re-render a previously saved canonical Report JSON to the given format.
/// The input may be gzip-compressed (`.json.gz`): decompression is transparent,
/// detected by the gzip magic bytes so it works for files and stdin alike.
fn render_report(path: &str, format: OutputFormat) -> io::Result<String> {
    use std::io::Read;
    let raw = if path == "-" {
        let mut buf = Vec::new();
        io::stdin().read_to_end(&mut buf)?;
        buf
    } else {
        std::fs::read(path)?
    };
    // gzip magic (0x1f 0x8b): decompress transparently, matching how the
    // analyzer already reads `.hprof.gz` dumps.
    let json = if raw.starts_with(&[0x1f, 0x8b]) {
        let mut d = flate2::read::GzDecoder::new(&raw[..]);
        let mut s = String::new();
        d.read_to_string(&mut s)?;
        s
    } else {
        String::from_utf8(raw).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidData, format!("input not UTF-8: {e}"))
        })?
    };
    let report: report::Report = serde_json::from_str(&json).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid report JSON: {e}"),
        )
    })?;
    if report.schema_version > report::SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "report schema_version {} is newer than supported version {}; refusing to render",
                report.schema_version,
                report::SCHEMA_VERSION
            ),
        ));
    }
    Ok(match format {
        OutputFormat::Md => report::render_markdown(&report),
        OutputFormat::MdGraphs => report::render_markdown_graphs(&report),
        OutputFormat::Json => serde_json::to_string(&report).map_err(io::Error::other)?,
        OutputFormat::Html => html::render_html(&report),
    })
}

/// A collected query: its OQL text (with any `-- @viz` directive already
/// stripped), the parsed [`VizSpec`] if one was declared, an optional warning
/// when the directive was malformed (surfaced later as a result note), and an
/// optional display name (config `[[query]]` entries may name themselves).
struct CollectedQuery {
    text: String,
    viz: Option<query::viz::VizSpec>,
    warning: Option<String>,
    name: Option<String>,
    /// Source location for `--query-file` entries: `(filename, 1-based line number)`.
    /// `None` for inline `--query` args and config `[[query]]` entries.
    source: Option<(String, usize)>,
}

/// Collect the OQL queries for a run: inline `--query` flags first, then each
/// non-empty, non-comment (`#`) line of `--query-file`, then any `[[query]]`
/// entries from the config file. A leading `-- @viz` line in a query file
/// attaches to the FOLLOWING query line (queries in files are one-per-line, so
/// the directive is its own physical line). Inline `--query` args and config
/// `oql` strings may embed the directive on their own `\n`-separated line. The
/// directive is stripped from the text before parsing; a malformed one is
/// recorded as a warning and the query still runs as a plain table.
/// A missing or unreadable query file is a hard error naming the path.
fn collect_query_texts(opts: &AnalyzeOptions) -> io::Result<Vec<CollectedQuery>> {
    let mut collected: Vec<CollectedQuery> = opts
        .queries
        .iter()
        .map(|q| {
            let (text, viz, warning) = query::viz::split_directive(q);
            CollectedQuery {
                text,
                viz,
                warning,
                name: None,
                source: None,
            }
        })
        .collect();
    if let Some(ref qf) = opts.query_file {
        let body = std::fs::read_to_string(qf).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot read --query-file '{qf}': {e}"))
        })?;
        // A pending `-- @viz` directive line waits for the next query line.
        let mut pending_directive: Option<String> = None;
        let mut line_num = 0usize;
        for line in body.lines() {
            line_num += 1;
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') {
                continue;
            }
            // A `-- @viz ...` line prefixes the next query; hold it.
            if is_viz_directive_line(t) {
                pending_directive = Some(t.to_string());
                continue;
            }
            let full = match pending_directive.take() {
                Some(dir) => format!("{dir}\n{t}"),
                None => t.to_string(),
            };
            let (text, viz, warning) = query::viz::split_directive(&full);
            // Validate parse eagerly so we can attach the line number.
            if let Err(e) = query::parse::parse(&text) {
                let semi_hint = if e.0.contains(';') || text.contains(';') {
                    " (each line is one query; semicolons are not supported — put each query on its own line)"
                } else {
                    ""
                };
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "--query-file '{qf}': parse error on line {line_num}: {}{semi_hint}",
                        e.0
                    ),
                ));
            }
            collected.push(CollectedQuery {
                text,
                viz,
                warning,
                name: None,
                source: Some((qf.clone(), line_num)),
            });
        }
    }
    // Config `[[query]]` entries run after CLI-supplied queries, keeping their
    // declared names for display.
    for cq in crate::collection_config::load_config_queries(opts.collection_config.as_deref()) {
        let (text, viz, warning) = query::viz::split_directive(&cq.oql);
        collected.push(CollectedQuery {
            text,
            viz,
            warning,
            name: cq.name,
            source: None,
        });
    }
    Ok(collected)
}

/// True if a trimmed line is a `-- @viz ...` directive (case-insensitive on the
/// `@viz` keyword). Mirrors the recognizer in `query::viz::split_directive` so a
/// directive on its own query-file line is attached to the following query
/// rather than being fed to the OQL parser as a stray comment.
fn is_viz_directive_line(t: &str) -> bool {
    t.strip_prefix("--")
        .map(str::trim_start)
        .and_then(|r| r.split_whitespace().next())
        .is_some_and(|w| w.eq_ignore_ascii_case("@viz"))
}

/// Parse and plan each OQL text, failing fast with an actionable message that
/// names the offending query text and includes the parser/planner detail.
/// `sources` is a parallel slice of optional `(filename, line_num)` pairs that
/// are prepended to plan-error messages when present.
fn parse_plan_queries(
    query_texts: &[String],
    sources: &[Option<(String, usize)>],
    depth_cap: usize,
    opts: &opts::AnalyzeOptions,
) -> io::Result<Vec<(query::ast::Query, query::plan::QueryPlan)>> {
    let mut parsed_queries: Vec<(query::ast::Query, query::plan::QueryPlan)> =
        Vec::with_capacity(query_texts.len());
    for (i, text) in query_texts.iter().enumerate() {
        let src = sources.get(i).and_then(|s| s.as_ref());
        let q = query::parse::parse_or_report(text).map_err(|report| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("OQL parse error in `{text}`:\n{report}"),
            )
        })?;
        let plan = query::plan::plan_query_with_opts(&q, depth_cap, opts).map_err(|e| {
            let location = src.map_or_else(
                || format!("`{text}`"),
                |(file, line)| format!("`{text}` (--query-file '{file}' line {line})"),
            );
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("OQL plan error in {location}: {}", e.0),
            )
        })?;
        let plan = query::optimize::optimize(plan, &q, &query::optimize::SchemaStats::default());
        parsed_queries.push((q, plan));
    }
    Ok(parsed_queries)
}

/// Fill in each result's display metadata: the OQL text from the source query
/// (the executor leaves `oql` blank) and a default `q{N}` name when unnamed.
/// Relies on `query_results` already being restored to the caller's input
/// order (pass2 sorts it), so the positional zip against `query_texts` and the
/// 1-based `q{N}` labels line up with the queries the user supplied.
///
/// An unnamed block derives a descriptive default from its FROM target (e.g.
/// `java.lang.String`, `INSTANCEOF java.lang.Thread`, `object 0x10`) via
/// [`query::viz::default_view_name`]; subquery/UNION sources have no single
/// class, so those fall back to the positional `q{N}` label. Derived (and
/// already-set) names are de-duplicated so two identical FROM targets render as
/// `java.lang.String` and `java.lang.String (2)`. Explicit config-/directive
/// names still win: they are applied later in [`attach_viz`].
fn finalize_query_labels(
    results: &mut [query::model::QueryResult],
    query_texts: &[String],
    queries: &[(query::ast::Query, query::plan::QueryPlan)],
) {
    use std::collections::HashSet;
    let mut seen: HashSet<String> = HashSet::new();
    for (i, (r, text)) in results.iter_mut().zip(query_texts.iter()).enumerate() {
        if r.oql.is_empty() {
            r.oql = text.clone();
        }
        if r.name.is_empty() {
            let base = queries
                .get(i)
                .map(|(q, _)| q)
                .and_then(query::viz::default_view_name)
                .unwrap_or_else(|| format!("q{}", i + 1));
            let mut name = base.clone();
            let mut n = 2;
            while seen.contains(&name) {
                name = format!("{base} ({n})");
                n += 1;
            }
            r.name = name.clone();
            seen.insert(name);
        } else {
            // An already-set name still participates in de-dup.
            seen.insert(r.name.clone());
        }
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            curr[j] = if a[i - 1] == b[j - 1] {
                prev[j - 1]
            } else {
                1 + prev[j - 1].min(prev[j]).min(curr[j - 1])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// True when a FROM target is a *plain* class name — a bare dotted identifier,
/// not `INSTANCEOF`, not a double-quoted regex, not a `pkg.*` glob, and not an
/// array (`[]`) target. Only for such a FROM does "zero rows" unambiguously
/// mean "no such class" (a glob/regex/instanceof can legitimately match nothing
/// without any single named class being absent).
#[allow(dead_code)]
fn is_plain_class_from(q: &query::ast::Query) -> Option<&str> {
    let spec = q.from.class_spec()?;
    if spec.instanceof || spec.is_regex {
        return None;
    }
    let name = spec.class_name.as_str();
    if name.contains('*') || name.ends_with("[]") || name.is_empty() {
        return None;
    }
    Some(name)
}

/// Same as `is_plain_class_from` but also matches `FROM INSTANCEOF <class>`,
/// so absent-class annotation works for INSTANCEOF queries too.
fn is_named_class_from(q: &query::ast::Query) -> Option<&str> {
    let spec = q.from.class_spec()?;
    if spec.is_regex {
        return None;
    }
    let name = spec.class_name.as_str();
    if name.contains('*') || name.ends_with("[]") || name.is_empty() {
        return None;
    }
    Some(name)
}

/// Annotate each zero-row result whose query selects `FROM <plain class name>`
/// with a note when that class is absent from the dump, so a typo'd or wrong
/// class name is not silently reported as an empty-but-valid result. The dump's
/// class-name set is resolved lazily (one cheap pass1) and ONLY when at least
/// one result is a zero-row plain-class candidate, so the common (non-empty or
/// non-plain) case pays nothing. Skips UNION-collapsed runs, where result and
/// query indices no longer align one-to-one.
fn annotate_missing_classes(
    input: &str,
    results: &mut [query::model::QueryResult],
    queries: &[(query::ast::Query, query::plan::QueryPlan)],
) {
    // Index alignment (results[i] <-> queries[i]) only holds without UNION
    // collapse, which is exactly when the counts match.
    if results.len() != queries.len() {
        return;
    }
    let has_candidate = results.iter().zip(queries.iter()).any(|(r, (q, _))| {
        r.error.is_none() && r.row_count == 0 && is_named_class_from(q).is_some()
    });
    if !has_candidate {
        return;
    }
    // Resolve the dump's dotted class-name set once (slash-form normalized to
    // dots, matching how FROM names are written and how LiveResolver maps them).
    let Ok(p1) = Pass1::run(&crate::source::HprofSource::from(input), false) else {
        return;
    };
    let names: std::collections::HashSet<String> = p1
        .class_map
        .values()
        .filter_map(|ci| p1.strings.get(&ci.name_id).map(|s| s.replace('/', ".")))
        .collect();
    for (r, (q, _)) in results.iter_mut().zip(queries.iter()) {
        if r.error.is_some() || r.row_count != 0 {
            continue;
        }
        if let Some(name) = is_named_class_from(q) {
            if !names.contains(name) {
                let simple = name.rsplit('.').next().unwrap_or(name);
                let lower = name.to_ascii_lowercase();
                let simple_lower = simple.to_ascii_lowercase();
                // Match by: simple name equality (case-insensitive), or
                // the query name is a substring of a real name, or vice-versa,
                // or the real simple name starts with the query simple name prefix (≥4 chars),
                // or edit distance ≤ 2 on the simple name (catches typos like Stirng→String).
                // Exclude JVM array descriptors (names starting with '[') from suggestions.
                let prefix_len = simple_lower.len().min(6);
                let dist_threshold = if simple_lower.len() <= 4 { 1 } else { 2 };
                let mut candidates: Vec<&str> = names
                    .iter()
                    .filter(|n| {
                        if n.starts_with('[') {
                            return false;
                        }
                        let nl = n.to_ascii_lowercase();
                        let sn = n
                            .rsplit('.')
                            .next()
                            .unwrap_or(n.as_str())
                            .to_ascii_lowercase();
                        sn == simple_lower
                            || nl.contains(&lower)
                            || (prefix_len >= 4 && sn.starts_with(&simple_lower[..prefix_len]))
                            || edit_distance(&sn, &simple_lower) <= dist_threshold
                    })
                    .map(|n| n.as_str())
                    .collect();
                candidates.sort_unstable();
                candidates.dedup();
                candidates.truncate(4);
                let hint = if candidates.is_empty() {
                    format!(
                        "no class named `{name}` in this dump \
                         (check the fully-qualified name, or use a `pkg.*` glob)"
                    )
                } else {
                    format!(
                        "no class named `{name}` in this dump — did you mean: {}?",
                        candidates.join(", ")
                    )
                };
                append_note(r, &hint);
            }
        }
    }
}

/// Attach each collected query's [`VizSpec`] to its result, and fold any
/// directive warning into the result `note`. A well-formed directive whose
/// columns cannot be resolved against the actual result (unknown/non-numeric
/// column, too few columns) is downgraded to a plain table with an explanatory
/// note — charts never hard-fail a query. Results and `collected` are in the
/// same order (executor output is restored to input order before this runs).
fn attach_viz(results: &mut [query::model::QueryResult], collected: &[CollectedQuery]) {
    for (r, c) in results.iter_mut().zip(collected.iter()) {
        // A config-supplied name overrides the positional `q{N}` label.
        if let Some(name) = &c.name {
            if !name.is_empty() {
                r.name = name.clone();
            }
        }
        // A `-- @viz name="..."` directive overrides the label too (inline with
        // the query text, so it wins over the positional/config name).
        if let Some(spec) = &c.viz {
            if let Some(name) = &spec.name {
                if !name.is_empty() {
                    r.name = name.clone();
                }
            }
        }
        // A malformed directive recorded at collection time becomes a note.
        if let Some(w) = &c.warning {
            append_note(r, w);
        }
        // An errored query keeps no chart; the error already explains it.
        if r.error.is_some() {
            continue;
        }
        let Some(spec) = &c.viz else { continue };
        match query::viz::resolve_columns(spec, &r.columns, &r.rows) {
            Ok(_) => r.viz = Some(spec.clone()),
            Err(reason) => append_note(r, &reason),
        }
    }
}

/// Append `msg` to a result's `note`, preserving any existing note.
fn append_note(r: &mut query::model::QueryResult, msg: &str) {
    match &mut r.note {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(msg);
        }
        None => r.note = Some(msg.to_string()),
    }
}

/// Format a single query cell for plain-text table output.
fn fmt_query_value(v: &query::model::QueryValue) -> String {
    use query::model::QueryValue::*;
    match v {
        Null => "null".to_string(),
        Bool(b) => b.to_string(),
        Int(i) => i.to_string(),
        Float(f) => f.to_string(),
        Str(s) => s.clone(),
        ObjRef { index, class, addr } => {
            if let Some(a) = addr {
                format!("{class}@0x{a:x}")
            } else {
                format!("{class}@{index}")
            }
        }
    }
}

/// The `query` subcommand: run pass1+pass2 with the parsed queries and print
/// each result as a simple aligned text table (`json_out = false`) or as a
/// JSON array of QueryResult objects (`json_out = true`). Never writes a file.
fn run_queries(input: &str, opts: AnalyzeOptions, json_out: bool) -> io::Result<()> {
    let collected = collect_query_texts(&opts)?;
    if collected.is_empty() {
        // No `--query`, no `--query-file`, and no config `[[query]]` entries: the
        // run would parse the dump and print nothing (exit 0), which reads as a
        // silent success. Fail with an actionable message naming every OQL source.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no query given. Supply OQL with `--query \"SELECT ...\"` (repeatable), \
             `--query-file <PATH>` (one per line), a `[[query]]` entry in \
             `.hprof-analyzer.toml`, `--repl` (interactive shell), or `--server` \
             (HTTP endpoint). See `hprof-analyzer query --help`.",
        ));
    }
    let query_texts: Vec<String> = collected.iter().map(|c| c.text.clone()).collect();
    let sources: Vec<Option<(String, usize)>> =
        collected.iter().map(|c| c.source.clone()).collect();
    let parsed_all = parse_plan_queries(&query_texts, &sources, opts.query_path_depth, &opts)?;
    // Warm path: with a query-ready disk cache (`heap report --cache`) each query
    // the cache can answer is answered without parsing the dump (see
    // docs/QUERY-CACHE.md); only the rest goes through the scanning pipeline.
    let (mut warm_slots, warm_miss) = run_oql::warm_split(input, &parsed_all, opts.reachable_only)?;
    let rest_idx: Vec<usize> = (0..parsed_all.len())
        .filter(|&i| warm_slots[i].is_none())
        .collect();
    let parsed: Vec<_> = rest_idx.iter().map(|&i| parsed_all[i].clone()).collect();
    let (mut flat, union_groups) = query::run::expand_union_queries(&parsed);

    // Subqueries need a two-phase (inner-then-outer) scan; `run_single_dump`
    // implements that. When any query uses a FROM- or IN-subquery, route through
    // it so the `query` subcommand fully supports subqueries. The inline path
    // below stays for the common no-subquery case (one scan, no re-parse).
    let uses_subqueries = parsed.iter().any(|(_, p)| p.uses_subqueries());

    // Cross-phase queries (retained sizes, dominators, N-hop RefPath, edges,
    // gc-roots) cannot be answered by the query-only fast path — it never builds
    // the dominator tree / retained sizes / edge structures. When any query needs
    // one of those, AUTO-ESCALATE to the full analysis pipeline (`run_oql_escalated`)
    // which builds them and produces real rows, instead of the old "requires the
    // full analysis pipeline" error. RefWalk-only queries also set `ref_walk` and
    // will escalate here; that is harmless (the full pipeline resolves them too).
    // `instance_string` (GROUP BY @displayName) requires `run_oql_escalated` to
    // resolve class names in the late phase — but only when there ARE late ops.
    // Plain `SELECT @displayName LIMIT N` has no late_ops and resolves at scan time,
    // so it must stay in the fast path where LIMIT is respected.
    let needs_full = parsed.iter().any(|(_, p)| {
        !p.late_ops.is_empty()
            || p.needs.retained
            || p.needs.dominator_children
            || p.needs.ref_walk
            || p.needs.gc_roots
            || p.needs.fill_ratio
    });

    // OQL-55: VALUES-only batches and subquery batches both route through
    // run_single_dump so that execute_values_query is called exactly once
    // (calling it here and then collapse_union_results would double-apply
    // OFFSET+LIMIT).
    let values_only = parsed
        .iter()
        .all(|(q, _)| matches!(q.from, crate::query::ast::FromSource::Values { .. }));
    let rest_results = if parsed.is_empty() {
        Vec::new()
    } else if values_only || uses_subqueries {
        query::run::run_single_dump(input, &parsed, opts.reachable_only)?
    } else if needs_full {
        run_oql_escalated(input, &flat, &union_groups, opts.reachable_only, &opts)?
    } else {
        let source_q = crate::source::HprofSource::from(input);
        let p1 = pass1::Pass1::run(&source_q, false)?;
        query::run::refine_flat_with_field_types(&mut flat, &p1.class_map, &p1.strings);
        if p1.class_ids.len() > u32::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "dump has {} objects, exceeding the {} (u32::MAX) limit of the \
                     analyzer's index scheme; cannot analyze",
                    p1.class_ids.len(),
                    u32::MAX
                ),
            ));
        }
        let needs_sv = flat.iter().any(|(_, p)| p.needs.string_values);
        let addr_vec = if needs_sv {
            query::run::id_map_to_addrs(&p1.id_map)
        } else {
            Vec::new()
        };
        let mut no_in_sets = std::collections::HashMap::new();
        let mut no_exists_bools = std::collections::HashMap::new();
        let (
            g,
            _inbound,
            shallow_c,
            class_idx_c,
            _alloc_serial_c,
            query_state,
            refwalk_csr,
            string_values,
            _sv_trunc,
        ) = pass2::Pass2::build(
            &source_q,
            p1,
            cvec::Codec::Deflate9,
            &opts,
            &flat,
            &mut no_in_sets,
            &mut no_exists_bools,
        )?;
        let class_idx: Vec<u32> = class_idx_c.restore().unwrap_or_default();
        let shallow: Vec<u32> = shallow_c.restore().unwrap_or_default();
        let class_names: Vec<String> = g
            .class_names
            .iter()
            .map(|n| crate::report::format::pretty_class_name(n))
            .collect();

        // Query-only path: retained sizes/dominators are not computed, so cross-phase
        // (@retainedHeapSize) queries resolve to actionable errors here.
        // toString(s) queries (finalize_at=P2) use the decoded string_values map.
        // RefPath (`x.field.tail`) queries use the RefWalk CSR captured in the scan.
        // Reachable-only (the query-subcommand default): the scan armed a per-row
        // source-index sidecar; compute GC-reachability now (one rpo_dfs over the
        // forward CSR pass2 already built) and prune each flat result by its
        // captured source index INSIDE resume, before UNION-collapse, so a
        // projected `@objectAddress` (a raw heap address) prunes by the EXACT
        // source dense index rather than a lossy re-read. Skipped under --all.
        let rpo = opts.reachable_only.then(|| {
            crate::rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets)
        });
        // OQL-1: HistogramOnly queries were deferred by Pass2 under reachable_only.
        // Run them now using a class histogram filtered to GC-reachable objects only.
        // This makes COUNT(*) and SUM(@usedHeapSize) respect the reachability filter,
        // consistent with per-object projection queries on the same population.
        let mut query_state = query_state;
        if opts.reachable_only {
            if let Some(dfn) = rpo.as_ref().map(|r| r.dfn.as_slice()) {
                let reachable_summaries = query::histogram::build_reachable_summaries(
                    &class_idx,
                    dfn,
                    Some(&shallow),
                    &class_names,
                );
                for (slot, r) in query::histogram::run_histogram_batch(&flat, &reachable_summaries)
                {
                    query_state.push_finished(slot, r);
                }
            }
        }
        let flat_results = query::run::resume_with_string_values(
            /*DBG*/
            query_state,
            &flat,
            string_values,
            refwalk_csr,
            rpo.as_ref().map(|r| r.dfn.as_slice()),
            &addr_vec,
            Some(&shallow),
            &class_idx,
            &class_names,
        );
        let mut flat_results = flat_results;
        query::run::resolve_unknown_classes(&mut flat_results, &class_idx, &class_names);

        // Apply JOIN clauses to each flat result, then re-project to the query's
        // SELECT list (the scan path cannot apply JOINs inline; RHS columns are
        // appended by apply_joins_to_result; projection restores the expected shape).
        let flat_results: Vec<_> = flat_results
            .into_iter()
            .enumerate()
            .map(|(slot, result)| {
                if let Some((q, plan)) = flat.get(slot) {
                    if let Some(r) = query::run::values_slot_result(q, plan, slot, &union_groups) {
                        return r;
                    }
                    if !plan.join_plans.is_empty() {
                        return query::run::apply_joins_and_project(
                            result,
                            q,
                            &plan.join_plans,
                            Some(&g),
                        );
                    }
                }
                result
            })
            .collect();

        query::run::collapse_union_results(flat_results, &union_groups)
    };
    // Put the scanned results back next to the ones the cache answered.
    let mut rest_iter = rest_results.into_iter();
    for &i in &rest_idx {
        warm_slots[i] = rest_iter.next();
    }
    let mut query_results: Vec<query::model::QueryResult> =
        warm_slots.into_iter().flatten().collect();
    debug_assert_eq!(query_results.len(), parsed_all.len());
    // Say why a query parsed the dump when a disk cache could have served it.
    match &warm_miss {
        Some(run_oql::WarmMiss::NoCache(why))
            if std::fs::metadata(input).is_ok_and(|m| m.len() >= 64 << 20) =>
        {
            eprintln!("note: query parsed the whole dump: {why}");
        }
        Some(run_oql::WarmMiss::QueryShape) => {
            eprintln!(
                "note: query parsed the whole dump: its shape (dominators, edges, subqueries, \
                 array FROM, a FROM class covering most of the heap, or reference paths / \
                 toString too wide to seek) is not served from the cache"
            );
        }
        _ => {}
    }

    // Fill in blank oql text and default names (from-target-derived, else
    // `q{N}`) for the printed tables.
    finalize_query_labels(&mut query_results, &query_texts, &parsed_all);
    annotate_missing_classes(input, &mut query_results, &parsed_all);
    attach_viz(&mut query_results, &collected);

    if json_out {
        // JSON output: emit a JSON array of QueryResult objects to stdout.
        // Errors are represented inline via the `error` field; always exit 0
        // so the caller can parse the JSON regardless.
        match serde_json::to_string_pretty(&query_results) {
            Ok(j) => println!("{j}"),
            Err(e) => {
                return Err(io::Error::other(format!(
                    "failed to serialize query results as JSON: {e}"
                )));
            }
        }
        return Ok(());
    }

    let mut out = String::new();
    let mut had_error = false;
    for r in query_results.iter() {
        out.push_str(&format!("== {} ==\n", r.name));
        if !r.oql.is_empty() {
            out.push_str(&format!("  {}\n", r.oql));
        }
        if let Some(err) = &r.error {
            had_error = true;
            out.push_str(&format!("error: {err}\n\n"));
            continue;
        }
        let headers: Vec<String> = r.columns.iter().map(|c| c.name.clone()).collect();
        let body: Vec<Vec<String>> = r
            .rows
            .iter()
            .map(|row| row.iter().map(fmt_query_value).collect())
            .collect();
        let ncols = headers.len();
        // Numeric columns (all non-null values are Int or Float) get right-aligned.
        let is_numeric: Vec<bool> = (0..ncols)
            .map(|col| {
                r.rows.iter().all(|row| {
                    matches!(
                        row.get(col),
                        Some(query::model::QueryValue::Int(_))
                            | Some(query::model::QueryValue::Float(_))
                            | Some(query::model::QueryValue::Null)
                            | None
                    )
                }) && r.rows.iter().any(|row| {
                    matches!(
                        row.get(col),
                        Some(query::model::QueryValue::Int(_))
                            | Some(query::model::QueryValue::Float(_))
                    )
                })
            })
            .collect();
        // Compute per-column widths (header width vs max cell width).
        let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
        for row in &body {
            for (i, cell) in row.iter().enumerate() {
                if i < ncols {
                    widths[i] = widths[i].max(cell.chars().count());
                }
            }
        }
        let pad_left = |s: &str, w: usize| -> String {
            let n = s.chars().count();
            if n >= w {
                s.to_string()
            } else {
                format!("{s}{}", " ".repeat(w - n))
            }
        };
        let pad_right = |s: &str, w: usize| -> String {
            let n = s.chars().count();
            if n >= w {
                s.to_string()
            } else {
                format!("{}{s}", " ".repeat(w - n))
            }
        };
        // Header row — left-aligned (even for numeric columns, conventional).
        let hdr_cells: Vec<String> = headers
            .iter()
            .enumerate()
            .map(|(i, h)| {
                if i + 1 < ncols {
                    pad_left(h, widths[i])
                } else {
                    h.clone()
                }
            })
            .collect();
        out.push_str(&hdr_cells.join(" | "));
        out.push('\n');
        // Separator.
        let sep: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
        out.push_str(&sep.join("-+-"));
        out.push('\n');
        // Data rows — numeric columns right-aligned, others left-aligned.
        for row in &body {
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, cell)| {
                    if i + 1 < ncols {
                        if i < ncols && is_numeric[i] {
                            pad_right(cell, widths[i])
                        } else {
                            pad_left(cell, widths[i])
                        }
                    } else {
                        cell.clone()
                    }
                })
                .collect();
            out.push_str(&cells.join(" | "));
            out.push('\n');
        }
        let plural = if r.row_count == 1 { "row" } else { "rows" };
        let trunc = if r.truncated { ", truncated" } else { "" };
        out.push_str(&format!("({} {}{})\n", r.row_count, plural, trunc));
        if let Some(note) = &r.note {
            out.push_str(&format!("note: {note}\n"));
        }
        out.push('\n');
    }
    print!("{out}");
    if had_error {
        return Err(io::Error::other(
            "one or more queries returned an error (see output above)",
        ));
    }
    Ok(())
}

/// Produce a minimal empty report with `truncated_input=true` and write it to
/// `output` in the requested `format`.  Used when the file is too small to
/// contain even the HPROF magic / header, so no heap objects can be recovered.
fn emit_truncated_header_report(
    input: &str,
    output: Option<&str>,
    format: OutputFormat,
) -> io::Result<()> {
    use report::{Report, SCHEMA_VERSION, SystemOverview};
    let source_name = std::path::Path::new(input)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(input)
        .to_string();
    let r = Report {
        schema_version: SCHEMA_VERSION,
        generated: report::format::now_iso8601(),
        truncated_input: true,
        overview: SystemOverview {
            file_path: input.to_string(),
            source_name,
            ..Default::default()
        },
        ..Default::default()
    };
    let text = match format {
        OutputFormat::Md => report::render_markdown(&r),
        OutputFormat::MdGraphs => report::render_markdown_graphs(&r),
        OutputFormat::Json => serde_json::to_string_pretty(&r).map_err(io::Error::other)?,
        OutputFormat::Html => html::render_html(&r),
    };
    progress::done();
    write_output(output, &text)
}

/// Run the full `analyze` pipeline end-to-end and write the report.
/// Phase order and the interleaved allocation/free/compress steps are tuned
/// for the peak-RSS budget; the inline comments flag the load-bearing points.
/// Analyze `input` and write the report. If the dump changes while it is
/// being analyzed (still being written by the JVM), wait until it is stable
/// and restart; see `source::FileGuard`.
fn run(
    input: &str,
    output: Option<&str>,
    format: OutputFormat,
    verbose: bool,
    compress: cvec::Codec,
    opts: AnalyzeOptions,
    mat: Option<mat::MatEmitter>,
) -> io::Result<()> {
    crate::source::with_stable_dump(&crate::source::HprofSource::from(input), |source| {
        run_once(
            source,
            input,
            output,
            format,
            verbose,
            compress,
            opts.clone(),
            mat.clone(),
        )
    })
}

#[allow(clippy::too_many_arguments)]
/// Codec for the RPO `parent_pre` array while it waits for the dominator stage.
fn parent_pre_codec() -> cvec::Codec {
    #[cfg(feature = "native")]
    {
        cvec::Codec::Zstd1
    }
    #[cfg(not(feature = "native"))]
    {
        cvec::Codec::Deflate1
    }
}

fn run_once(
    source: &crate::source::HprofSource,
    input: &str,
    output: Option<&str>,
    format: OutputFormat,
    verbose: bool,
    compress: cvec::Codec,
    opts: AnalyzeOptions,
    mat: Option<mat::MatEmitter>,
) -> io::Result<()> {
    let t_total = Instant::now();
    // Wall-clock markers for the post-2b "dark phase" (build_dom_children_csr,
    // compute_retained, build_model, render). The pass2 t_phase! markers reset at
    // Pass2::build start, so "2b scan done" is pass2-relative; these are relative
    // to run() start (~wall). Gated on HPROF_TIMING like the pass2 markers.
    macro_rules! t_dark {
        ($label:expr) => {
            if trace::perf_enabled() {
                trace::mark(&format!("pipeline/{}", $label));
            }
            if std::env::var_os("HPROF_TIMING").is_some() {
                eprintln!(
                    "[timing] {}: {:.3}s",
                    $label,
                    t_total.elapsed().as_secs_f64()
                );
            }
        };
    }

    let t = Instant::now();
    progress::phase("scanning dump (pass 1)");
    let p1 = match pass1::Pass1::run(source, mat.is_some()) {
        Ok(p1) => p1,
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && could_be_truncated_hprof(input) => {
            // File ended before or during the HPROF header — too truncated to
            // parse any objects. Emit a minimal report with truncated_input=true
            // so callers see exit 0 + a valid report with the warning rather than
            // a hard error.
            return emit_truncated_header_report(input, output, format);
        }
        Err(e) => return Err(e),
    };
    let truncated_input = p1.truncated_input;
    let redacted = p1.redacted;
    let id_size = p1.id_size as usize;
    log(verbose, "pass1", t.elapsed().as_secs_f64());

    // The entire analysis works in u32 pre-order / node-index space (dfn,
    // vertex, forward/inbound CSR, idom). A dump with more than u32::MAX
    // objects would silently overflow every index, so refuse it up front with
    // a clear message rather than emit corrupt results.
    if p1.class_ids.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "dump has {} objects, exceeding the {} (u32::MAX) limit of the \
                 analyzer's index scheme; cannot analyze",
                p1.class_ids.len(),
                u32::MAX
            ),
        ));
    }

    // A valid HPROF header with zero objects means the file was truncated before
    // the heap dump segment. Warn on stderr but continue — the report will be
    // empty, which is still more useful than a hard failure.
    if p1.class_ids.is_empty() {
        eprintln!(
            "warning: '{input}' contains no heap objects — \
             the file may be truncated before the heap dump segment"
        );
    }

    // fast (before the expensive graph build) with a message naming the query.
    let collected = collect_query_texts(&opts)?;
    let query_texts: Vec<String> = collected.iter().map(|c| c.text.clone()).collect();
    let sources: Vec<Option<(String, usize)>> =
        collected.iter().map(|c| c.source.clone()).collect();
    let parsed_queries = parse_plan_queries(&query_texts, &sources, opts.query_path_depth, &opts)?;
    // Subqueries require a two-phase (inner-then-outer) scan of the dump. The
    // full-report pipeline scans once and immediately builds the graph +
    // dominators atop that scan, so it cannot run the inner pass here without an
    // invasive restructure. Per the task's accepted fallback, subqueries are
    // supported only via the `query` subcommand (`run_single_dump`), which
    // re-scans; surface an actionable error rather than silently wrong rows.
    if parsed_queries
        .iter()
        .any(|(_, p)| p.from_subplan.is_some() || !p.in_subplans.is_empty())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "subqueries (FROM (...) / IN (...)) are only supported via the `query` \
             subcommand, which re-scans the dump; they are not available in the \
             full report. Run the query with `hprof-analyzer query <dump> -e '<oql>'`.",
        ));
    }
    // MEMORY-CRITICAL: decide edge retention BEFORE pass2 so a run with no
    // edge-using query (@inbounds / @outbounds / path()) stays byte-for-byte and
    // RSS-identical to today — every new branch below is gated on `run_flags`.
    //
    // `plan_run` needs a `ClassIndexResolver` only to fill `retain_rows` (dense
    // class bits). The dense class universe is built INSIDE pass2 and is not
    // available yet, so here we pass a trivial resolver: this yields the correct
    // BOOLEAN flags (which are computed purely by query inspection). Row-level
    // filtering (L1) is done AFTER pass2 by matching each source row's class name
    // against the edge queries' FROM patterns, so `retain_rows` is not consulted.
    let run_flags = {
        let queries: Vec<query::ast::Query> =
            parsed_queries.iter().map(|(q, _)| q.clone()).collect();
        query::runflags::plan_run(&queries, &NoClassIndex, opts.query_path_depth).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("OQL edge planning error: {}", e.0),
            )
        })?
    };

    let (flat_queries, union_groups) = query::run::expand_union_queries(&parsed_queries);

    let t = Instant::now();
    progress::phase("building object graph (pass 2)");
    // Capture MAT class metadata from p1 before it is consumed by Pass2::build.
    let mut mat_class_meta: Option<mat::MatClassMeta> = if mat.is_some() {
        Some(mat::MatClassMeta::from_pass1(&p1))
    } else {
        None
    };
    // Capture hprof file offsets for o2hprof emission. Store as raw LE bytes
    // (CompressedBytes) to avoid a 2x peak during restoration — iterating as
    // u64 chunks avoids the bytes→Vec<u64> copy at emit time.
    let mat_hprof_offsets_c: Option<cvec::CompressedBytes> = if mat.is_some() {
        let bytes: Vec<u8> = {
            let v = &p1.hprof_offsets;
            let mut b = Vec::with_capacity(v.len() * 8);
            for &off in v {
                b.extend_from_slice(&off.to_le_bytes());
            }
            b
        };
        Some(cvec::CompressedBytes::compress(bytes, compress)?)
    } else {
        None
    };
    let mut no_in_sets = std::collections::HashMap::new();
    let mut no_exists_bools = std::collections::HashMap::new();
    let (
        mut g,
        mut inbound,
        shallow_c,
        class_idx_c,
        alloc_serial_c,
        mut query_state,
        refwalk_csr,
        string_values,
        string_values_truncated,
    ) = pass2::Pass2::build(
        source,
        p1,
        compress,
        &opts,
        &flat_queries,
        &mut no_in_sets,
        &mut no_exists_bools,
    )?;
    log(
        verbose,
        &format!("pass2 n={}", g.n),
        t.elapsed().as_secs_f64(),
    );
    t_dark!("pass2 done");

    // Take the per-slot source-index sidecar out of the query state now, before it
    // is consumed by `resume` far below. It is populated only when the scan armed
    // reachability capture (`opts.reachable_only`); otherwise it is empty and this
    // is a cheap no-op, keeping the DEFAULT analyze run byte/RSS-identical.
    let row_src_by_slot = query_state.take_row_src_by_slot();

    // Compress the three cold arrays (shallow, class_idx, id_map) that sit idle
    // across the rpo -> inbound -> dominator peak window, freeing their dense
    // Vecs and holding only small blobs. Restored just before each consumer.
    let t = Instant::now();
    // Compress id_map FIRST: it is the largest cold array (~4.1GB dense u64)
    // and sits dense atop the ~6GB fwd CSR while shallow/class_idx compress.
    // The compress-cold RSS max is during shallow's compression, so freeing
    // id_map's 4.1GB before that removes it from the binding peak. id_map is
    // delta-vbyte+deflate (sorted addrs, fast), not a slow permutation deflate.
    //
    // MAT: emit the `idx` LongIndex (dense id -> object address) here, while the
    // id_map is still live inside the InboundBuilder (addresses are lost once it
    // is compressed just below). Also precompute the histogram-row ->
    // class-object-id inverse table once; it feeds both o2c and the outbound
    // pseudo class element downstream.
    // MAT id-space remapping: addresses are only available now (before compress).
    // We snapshot all g.n addresses so MatIdMap::build can sort reachable ones by
    // address after idom is known (post compute_dominators). The snapshot is a
    // Vec<u64> of length g.n; compress immediately so it doesn't sit uncompressed
    // through the inbound + dominator peak window (~90 MB for 11M objects).
    let (mat_coc_snapshot, mat_addrs_c): (
        Option<std::collections::HashMap<u32, u32>>,
        Option<cvec::CompressedU64>,
    ) = if mat.is_some() {
        let id_map = inbound
            .id_map
            .as_ref()
            .expect("id_map must be live before compress_id_map for MAT idx emit");
        let addrs: Vec<u64> = (0..g.n).map(|i| id_map.addr_at(i)).collect();
        let coc_snap = g.class_obj_class_idx.clone();
        let addrs_c = cvec::CompressedU64::compress(&addrs, compress)?;
        (Some(coc_snap), Some(addrs_c))
    } else {
        (None, None)
    };
    inbound.compress_id_map(compress)?;
    // shallow/class_idx were already compressed inside pass2 (before the
    // fwd_targets alloc) to keep their ~4GB dense forms off the binding peak;
    // shallow_c/class_idx_c hold the blobs, g.shallow/g.class_idx are empty.
    log(verbose, "compress-cold", t.elapsed().as_secs_f64());
    t_dark!("compress_id_map done");

    crate::trace::probe("main: after compress_id_map (before rpo_dfs)");
    let t = Instant::now();
    progress::phase("ordering objects (reverse post-order)");
    // parent_pre (~2 GB dense at 514M objects) is compressed as the DFS emits it,
    // so it never coexists uncompressed with the forward CSR + dfn — the
    // binding RSS window here and in unreachable_retained. Same codec as the
    // former compress-after-RPO step; restores to the identical array.
    let (rpo, streamed_parent_pre) = if compress != cvec::Codec::None {
        let mut b = cvec::CompressedU32Builder::new(parent_pre_codec())?;
        let dfn = rpo_dfs::rpo_dfs_into(
            g.n,
            &g.gc_root_indices,
            &g.fwd_offsets,
            &g.fwd_targets,
            &mut |p| b.push(p),
        )?;
        let rpo = rpo_dfs::RpoResult {
            parent_pre: Vec::new(),
            dfn,
            vertex: Vec::new(),
        };
        (rpo, Some(b))
    } else {
        (
            rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets),
            None,
        )
    };
    crate::trace::probe("main: after rpo_dfs (before compress parent_pre)");
    log(verbose, "rpo", t.elapsed().as_secs_f64());
    t_dark!("rpo_dfs done");

    crate::trace::trim();

    // Retained size within the unreachable forest. This is the ONLY point where
    // both the forward CSR (out-edges) and reachability (rpo.dfn) are alive: the
    // forward CSR is moved into the inbound transpose just below. We extract the
    // unreachable subgraph here, run a self-contained dominator + retained pass
    // on it, and keep only a bounded per-class aggregate on `g` for the report
    // phase. shallow/class_idx are streamed out of their compressed blobs (never
    // re-inflated dense), and the node→dense-id map is a binary search over the
    // sorted unreachable-id list (no n-sized array), so this adds no allocation
    // proportional to the whole heap — it is always on.
    {
        let t = Instant::now();
        progress::phase("retained size (unreachable forest)");
        g.unreachable_retained = unreachable_retained::compute_unreachable_retained(
            g.n,
            &rpo.dfn,
            &g.fwd_offsets,
            &g.fwd_targets,
            &shallow_c,
            &class_idx_c,
            g.class_names.len(),
            &g.class_obj_class_idx,
            &g.class_names,
            opts.force_unreachable_dominator,
        )?;
        crate::trace::probe("main: after unreachable_retained (fwd CSR + dfn still alive)");
        log(verbose, "unreachable-retained", t.elapsed().as_secs_f64());
        crate::trace::trim();
    }
    t_dark!("unreachable_retained done");

    // Early fwd CSR drop: for large dumps that will take the rescan-inbound path
    // AND have no features that need the fwd CSR between here and inbound dispatch
    // (obj_graph, field_stats, OQL edge queries), drop fwd_targets + fwd_offsets
    // NOW — right after unreachable_retained, before compress_parent_pre.
    // This removes ~7-8 GB from the peak window at compress_parent_pre, cutting
    // the direct-path basic RSS from ~15 GB to ~7 GB on 34GB dumps.
    // The rescan-inbound dispatch below (total_inb > 1B) would drop them anyway;
    // this just does it ~10 seconds earlier so they are absent during the
    // compress_parent_pre coexistence window.
    let can_early_drop_fwd = mat.is_none()
        && !opts.obj_graph
        && !opts.field_stats
        && !run_flags.retain_forward
        && !run_flags.outbounds_by_rescan
        && !run_flags.retain_inbound
        && inbound.total_inb > 1_000_000_000;
    if can_early_drop_fwd {
        drop(std::mem::take(&mut g.fwd_targets));
        drop(std::mem::take(&mut g.fwd_offsets));
        crate::trace::probe("main: early drop fwd CSR (before compress parent_pre)");
    }

    // Compress parent_pre (~2 GB dense) between RPO and inbound to reduce
    // the peak during the transpose loop. parent_pre is not needed until
    // compute_dominators; holding it compressed saves ~1.5 GB at inb_flat alloc
    // and at the transpose peak. Decompressed just before compute_dominators.
    let mut rpo = rpo;
    let (parent_pre_count, parent_pre_c) = match streamed_parent_pre {
        // Streamed during the DFS (compress != None): just seal the blob.
        Some(b) => (b.len(), Some(b.finish()?)),
        None => (rpo.parent_pre.len(), None),
    };
    t_dark!("compress_parent_pre done");
    crate::trace::probe("main: after compress parent_pre (before inbound)");

    // Build the inbound CSR by transposing the forward CSR, avoiding a third
    // full-file scan. The fwd CSR and rpo.dfn are both still alive here:
    // dfn is needed for node→pre-order translation in Phase 4 of the encode.
    // After the transpose the fwd CSR and id_map (inside InboundBuilder) are
    // freed; vertex is rebuilt once inb_flat encoding is done so it never
    // coexists with the large inb_flat intermediate.
    let t = Instant::now();
    progress::phase("building inbound references");

    // MEMORY-CRITICAL edge-retention hook. This is the ONLY point where
    // the forward CSR (`g.fwd_offsets`/`g.fwd_targets`) is still alive — it is
    // consumed by `build_from_fwd` just below. When (and ONLY when) an edge query
    // is armed, we build the two bounded, class-filtered edge structures the
    // resume window needs, both from the live forward CSR:
    //
    //   * `retained_edges` (@outbounds / path): a delta+vbyte store keyed by
    //     SOURCE dense index, retaining only rows whose SOURCE object's class
    //     matches an edge query's FROM pattern (L1). Never expands to a flat
    //     Vec<u32> of all edges (L2 — see retained_edges.rs).
    //
    //   * `retained_inbound` (@inbounds): a bounded transpose of the matched-class
    //     forward edges into a plain (in_off,in_tgt) CSR. This is NOT a survival of
    //     the full ~7.5 GB block-encoded inbound CSR (that is freed at its normal
    //     drop below); it is a small index whose target lists are populated only
    //     for nodes whose class matches an @inbounds query's FROM pattern. `in_off`
    //     is full length (n+1) so the executor can index any node safely; only
    //     matched targets carry referrers.
    //
    // Restoring the dense class_idx here costs ~4 GB, so it is guarded INSIDE the
    // `if` — a no-edge run never restores it and the teardown is byte/RSS-identical
    // to today. `CompressedU32::restore(&self)` takes `&self`, so the later restore
    // at the shallow/class_idx window is unaffected.
    let want_forward = run_flags.retain_forward || run_flags.outbounds_by_rescan;
    let want_inbound = run_flags.retain_inbound;
    let (retained_edges, retained_inbound): RetainedEdgeStructs = if want_forward || want_inbound {
        // Collect the FROM (pattern, instanceof) of every query that actually uses
        // an edge feature; class rows are retained only for these (L1).
        let edge_froms: Vec<(String, bool)> = flat_queries
            .iter()
            .filter(|(q, _)| query_uses_edges(q))
            .map(|(q, _)| (q.from.class_name().to_string(), q.from.instanceof()))
            .collect();

        // Dense class index for each node. In the compressed path we restore it
        // locally (~4 GB, freed at block end) since `restore(&self)` is idempotent
        // and the later shallow/class_idx restore is unaffected. In the (rare)
        // no-compress path `g.class_idx` is already dense — borrow it in place so
        // it survives for the later `compute_retained` read.
        let class_idx_restored: Option<Vec<u32>> = if compress != cvec::Codec::None {
            Some(class_idx_c.restore()?)
        } else {
            None
        };
        let class_idx_ref: &[u32] = class_idx_restored
            .as_deref()
            .unwrap_or(g.class_idx.as_slice());
        // A node's class matches when its class name matches any edge query's FROM
        // pattern. `class_name_matches` is glob-aware and separator-normalizing;
        // INSTANCEOF-inclusive matching is not modeled here (bounded superset would
        // require the subclass table), so a plain glob match against the written
        // FROM pattern is used — over-matching only adds retained rows, never drops.
        let node_matches = |s: usize| -> bool {
            let cn = &g.class_names[class_idx_ref[s] as usize];
            edge_froms
                .iter()
                .any(|(pat, _inst)| query::execute::class_name_matches(cn, pat))
        };

        let n = g.n;
        let fwd_off = &g.fwd_offsets;
        let fwd_tgt = &g.fwd_targets;

        // Forward store (@outbounds / path): rows whose SOURCE matches. The
        // forward targets are chunked (`ChunkU32`); `copy_range` gathers one row's
        // out-edges into a scratch Vec (handles chunk-boundary straddles).
        let retained_edges = if want_forward {
            let mut builder = crate::query::retained_edges::RetainedEdgesBuilder::new();
            let mut scratch: Vec<u32> = Vec::new();
            for s in 0..n {
                if !node_matches(s) {
                    continue;
                }
                let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
                fwd_tgt.copy_range(lo, hi, &mut scratch);
                scratch.sort_unstable();
                builder.push_row(s as u32, &scratch);
            }
            Some(builder.finish())
        } else {
            None
        };

        // Bounded inbound transpose (@inbounds): for each forward edge s -> t whose
        // TARGET t matches, record s as a referrer of t. Two-pass counting build so
        // in_tgt is sized exactly; in_off is full length (n+1). Each source row's
        // targets are gathered via `copy_range` (chunked store).
        let retained_inbound = if want_inbound {
            let mut in_off = vec![0u32; n + 1];
            let mut row: Vec<u32> = Vec::new();
            // Pass 1: count referrers per matched target.
            for s in 0..n {
                let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
                fwd_tgt.copy_range(lo, hi, &mut row);
                for &t in &row {
                    if node_matches(t as usize) {
                        in_off[t as usize + 1] += 1;
                    }
                }
            }
            // Prefix sum -> offsets.
            for i in 0..n {
                in_off[i + 1] += in_off[i];
            }
            let total = in_off[n] as usize;
            let mut in_tgt = vec![0u32; total];
            let mut cursor = in_off.clone();
            // Pass 2: scatter sources into matched targets' slots.
            for s in 0..n {
                let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
                fwd_tgt.copy_range(lo, hi, &mut row);
                for &t in &row {
                    if node_matches(t as usize) {
                        let slot = &mut cursor[t as usize];
                        in_tgt[*slot as usize] = s as u32;
                        *slot += 1;
                    }
                }
            }
            Some((in_off, in_tgt))
        } else {
            None
        };

        // Drop the dense class_idx we restored just for filtering (compress path).
        drop(class_idx_restored);
        (retained_edges, retained_inbound)
    } else {
        // No edge query -> zero allocation; forward CSR teardown identical to today.
        (None, None)
    };

    // fwd_offsets and fwd_targets are moved into build_from_fwd so they can be
    // freed INSIDE the call, before Phase 4 allocates inb_data.
    // MAT: snapshot fwd_off (prefix-sum offsets) and class_idx before the
    // inbound scan consumes InboundBuilder. We do NOT snapshot fwd_tgt here —
    // instead we do a post-inbound HPROF rescan to scatter-fill fwd_tgt from
    // scratch using fwd_off as per-object write cursors. This avoids keeping
    // the ~8 GB fwd_targets ChunkU32 alive across the inb_flat allocation and
    // the ~2.5 GB compressed fwd_tgt_c blob from inflating the outbound window.
    let mat_fwd_snap: Option<(cvec::CompressedU32, cvec::CompressedU32)> = if mat.is_some() {
        let class_idx: Vec<u32> = class_idx_c.restore()?;
        let fwd_off_c = cvec::CompressedU32::compress(&g.fwd_offsets, compress)?;
        let class_idx_c2 = cvec::CompressedU32::compress(&class_idx, compress)?;
        drop(class_idx);
        Some((fwd_off_c, class_idx_c2))
    } else {
        None
    };
    // Save the data needed for the later outbound rescan (id_map, class info,
    // field plans) BEFORE InboundBuilder is consumed. class_addr_to_hist and
    // field_plans_dense are moved out (cheap; small data). id_map_c is cloned
    // (~0.5 GB blob). Must be called after compress_id_map.
    let mat_outbound_rescan_ctx: Option<crate::pass2::MatOutboundRescanCtx> = if mat.is_some() {
        Some(inbound.take_for_outbound_rescan())
    } else {
        None
    };

    // Capture the type-reference graph (class-pair edge counts) inline from the
    // live fwd-CSR before it is consumed by inbound construction. This replaces
    // the old approach of iterating all per-object edges in build_type_ref_graph
    // (which required keeping the full 20 GB ObjGraphCapture alive). The inline
    // scan builds only a HashMap of class-pair counts, costing ~200-500 MB peak.
    // NOTE: g.class_idx was compressed inside Pass2 (to cut the binding peak);
    // restore it transiently here for the scan, then drop it again immediately.
    // Fused capture: one O(n×edges) pass covers both type-ref pair counting and
    // inbound-edge accumulation for the top-OBJ_GRAPH_TOP_N captured nodes,
    // replacing two separate O(n×edges) passes.
    const OBJ_GRAPH_TOP_N: usize = 500_000;
    if opts.obj_graph {
        g.class_idx = class_idx_c.restore()?;
        let class_idx_snap = g.class_idx.clone();
        crate::trace::drop_vec(std::mem::take(&mut g.class_idx));
        let (pairs, pair_fields, obj_graph) = crate::pass2::capture_type_ref_and_obj_graph(
            &g,
            &class_idx_snap,
            OBJ_GRAPH_TOP_N,
            opts.report_size.edge_cap(),
        );
        drop(class_idx_snap);
        g.type_ref_pairs = Some(pairs);
        g.type_ref_pair_fields = Some(pair_fields);
        g.obj_graph_edges = Some(obj_graph);
        // fwd_field_name_idx and field_name_pool were only needed for the
        // capture above; drop them now to free ~160 MB before inbound.
        g.fwd_field_name_idx = None;
        g.field_name_pool = None;
        crate::trace::probe("main: after capture_type_ref_and_obj_graph");
        t_dark!("capture_type_ref_and_obj_graph done");
    }

    // When --field-stats is requested, save the fwd CSR before inbound consumes it.
    // It is restored after retained computation so build_field_stats can use it.
    let field_stats_fwd_main: Option<(Vec<u32>, crate::chunkvec::ChunkU32)> = if opts.field_stats {
        let total_edges = g.fwd_offsets.last().copied().unwrap_or(0) as usize;
        let fwd_off_copy = g.fwd_offsets.clone();
        let mut fwd_tgt_copy = crate::chunkvec::ChunkU32::zeroed(total_edges);
        for i in 0..total_edges {
            fwd_tgt_copy.set(i, g.fwd_targets.get(i));
        }
        Some((fwd_off_copy, fwd_tgt_copy))
    } else {
        None
    };

    let (inb_block_off, inb_data) = if mat.is_some() {
        // Drop fwd_targets BEFORE calling build_mat_scan so that inb_flat
        // allocation (6 GB) does not coexist with fwd_targets (8 GB).
        // build_mat_scan rescans the HPROF file to reconstruct inbound without
        // needing fwd_targets. Inbound peak drops from ~25 GB to ~12 GB.
        drop(std::mem::take(&mut g.fwd_targets));
        drop(std::mem::take(&mut g.fwd_offsets)); // no longer needed; InboundBuilder has in_cursors
        t_dark!("fwd_targets dropped (mat path)");
        inbound.build_mat_scan(
            &rpo.dfn,
            |_src, _fwd| Ok(()), // outbound collected later via HPROF rescan
        )?
    } else if inbound.total_inb > 1_000_000_000 {
        // Large dump: drop fwd_targets before inb_flat alloc so both ~N×4B
        // arrays never coexist. Costs one extra HPROF rescan but cuts the
        // inbound peak by ~7-10 GB on 30G+ production dumps.
        progress::phase("building inbound references (rescan path)");
        drop(std::mem::take(&mut g.fwd_targets));
        drop(std::mem::take(&mut g.fwd_offsets));
        crate::trace::trim();
        t_dark!("fwd_targets dropped (rescan path)");
        crate::trace::probe("main: fwd dropped (rescan-inbound path, before inb_flat alloc)");
        inbound.build_mat_scan(&rpo.dfn, |_src, _fwd| Ok(()))?
    } else {
        crate::trace::probe("main: before build_from_fwd call");
        inbound.build_from_fwd(
            std::mem::take(&mut g.fwd_offsets),
            std::mem::take(&mut g.fwd_targets),
            &rpo.dfn,
        )?
    };
    log(verbose, "inbound", t.elapsed().as_secs_f64());
    t_dark!("inbound done");

    crate::trace::trim();

    // Rebuild vertex: dfn is still live and the inbound encode has returned,
    // so the ~2 GB vertex never coexists with inb_flat. vertex = invert(dfn)
    // is a pure O(n) pass; the dominator reads it next.
    let count = parent_pre_count;
    rpo.vertex = rpo_dfs::rebuild_vertex(&rpo.dfn, count);
    crate::trace::probe("main: after rebuild_vertex (post-inbound, dfn live)");
    // Snapshot GC-reachability for `--reachable-only` OQL pruning BEFORE dfn is
    // freed (it is emptied on the next line, then `rpo` is moved into the
    // dominator stage). Guarded on the flag so the DEFAULT analyze run pays no
    // clone and stays byte/RSS-identical. `None` = raw-heap (the analyze default).
    let reach_dfn: Option<Vec<u32>> = if opts.reachable_only {
        Some(rpo.dfn.clone())
    } else {
        None
    };
    // Cross-phase (carry) pruning: a carry result's rows are projected from the
    // carried dense indices, so prune the SEEDS here, before `resume` runs the
    // late stage. A post-hoc row filter (below) cannot cover them: the late stage
    // may drop (deferred WHERE), reorder (ORDER BY) or cap (LIMIT) rows, which
    // would break any positional alignment. Row-expanding late ops are left
    // untouched, matching the row-mode rule. `None` under the raw-heap default.
    if let Some(dfn) = &reach_dfn {
        query_state.prune_cross_phase_reachable(dfn);
    }
    // MAT inbound decode needs dfn (dense→pre-order) to build the per-pre-order
    // offset table into inb_data. Save it compressed before clearing; restore
    // just before use so it doesn't inflate the emit_outbound peak (~40 MB win).
    let mat_dfn_save_c: Option<cvec::CompressedU32> = if mat.is_some() {
        let v = std::mem::take(&mut rpo.dfn);
        Some(cvec::CompressedU32::compress(&v, compress)?)
    } else {
        crate::trace::drop_vec(std::mem::take(&mut rpo.dfn));
        None
    };
    crate::trace::trim();

    // Restore parent_pre from compressed blob before the dominator stage.
    if let Some(c) = parent_pre_c {
        rpo.parent_pre = c.restore()?;
        crate::trace::probe("main: after restore parent_pre (before dominator)");
    }

    // rpo is consumed by compute_dominators. We already saved dfn above.
    // Also save vertex (pre→dense) compressed so it doesn't inflate the
    // emit_outbound peak (~40 MB win).
    let mat_vertex_save_c: Option<cvec::CompressedU32> = if mat.is_some() {
        Some(cvec::CompressedU32::compress(&rpo.vertex, compress)?)
    } else {
        None
    };

    let t = Instant::now();
    progress::phase("computing dominators");
    // rpo moved by value; vertex/parent_pre owned through translation. dfn
    // already freed above. No separate drop(rpo).
    g.idom =
        dominator::compute_dominators(g.n, rpo, &g.gc_root_indices, &inb_block_off, &inb_data)?;
    log(verbose, "dominator", t.elapsed().as_secs_f64());
    t_dark!("dominator done");
    crate::trace::probe("main: after dominator");
    // inb_block_off is only needed by compute_dominators; free it now.
    drop(inb_block_off);
    // Compress g.idom (~2 GB for 514M objects) immediately after dominator so it
    // doesn't inflate the MatIdMap::build + idx/o2hprof emission window. We restore
    // it just before MatIdMap::build, drop it again after, then restore once more
    // before domIn emission. This is a single compress/decompress pair per GB saved.
    let mat_idom_c: Option<cvec::CompressedU32> = if mat.is_some() {
        let c = cvec::CompressedU32::compress(&g.idom, compress)?;
        g.idom = Vec::new();
        crate::trace::trim();
        Some(c)
    } else {
        None
    };
    crate::trace::probe("main: after compress idom (before inb_data compress)");
    // inb_data (vbyte-encoded inbound edges, ~87 MB for vscode) is only needed
    // after emit_outbound (for inb_pre_off build + emit_inbound). Compress it
    // across the emit_outbound peak window to free ~80 MB.
    let inb_data_c: cvec::CompressedBytes = if mat.is_some() {
        cvec::CompressedBytes::compress(inb_data, compress)?
    } else {
        cvec::CompressedBytes::compress(inb_data, cvec::Codec::None)?
    };
    crate::trace::trim();
    // MAT id-space remapping: now that idom is set we can build the mapping from
    // our dense-id space to MAT's (reachable-only, address-sorted, id-0=synthetic).
    // Restore mat_addrs_c here (just before use) so it's uncompressed for the
    // minimum possible window. Restore idom for MatIdMap::build, then drop it again.
    let mat_map: Option<mat::MatIdMap> = if let Some(addrs_c) = mat_addrs_c {
        // Restore idom only for MatIdMap::build, then drop immediately after.
        if let Some(ref c) = mat_idom_c {
            g.idom = c.restore()?;
        }
        let addrs = addrs_c.restore()?;
        let mm = mat::MatIdMap::build(g.n, &g.idom, |i| addrs[i]);
        // GC roots → MAT ids for the `.index` roots table (needs the addresses,
        // which are dropped below).
        if let Some(meta) = mat_class_meta.as_mut() {
            meta.resolve_ids(
                &mm,
                |o| addrs[o as usize],
                g.class_obj_class_idx.keys().copied(),
            );
        }
        // Drop idom immediately after build; mm.sorted holds old-ids in addr order.
        g.idom = Vec::new();
        crate::trace::trim();
        crate::trace::probe("main: after MatIdMap::build + drop(idom)");
        // emit idx: mat-id 0 = address 0x0 (synthetic root), then in mat-id order.
        // Stream addresses from addrs[sorted[i]] — no extra Vec<i64> needed.
        if let Some(ref m) = mat {
            m.emit_long_index_iter(
                "idx",
                std::iter::once(0i64).chain(
                    mm.sorted()
                        .iter()
                        .map(|&old_id| addrs[old_id as usize] as i64),
                ),
            )?;
            drop(addrs); // free ~4 GB after idx emission
            crate::trace::probe("main: after emit idx + drop(addrs) (before o2hprof)");
        } else {
            drop(addrs);
        }
        Some(mm)
    } else {
        None
    };
    // o2hprof: emit after mat_map block so we can move mat_hprof_offsets_c out
    // (freeing the compressed blob before decompressing, avoiding coexistence of
    // the ~2 GB blob and the ~4 GB decompressed bytes).
    if let (Some(m), Some(mm)) = (mat.as_ref(), mat_map.as_ref()) {
        if let Some(off_c) = mat_hprof_offsets_c {
            // offsets_bytes: flat LE u64 bytes (8 bytes per object). CompressedBytes
            // restore() consumes self — the compressed blob is freed when the method
            // takes ownership, before the output Vec<u8> is fully allocated.
            let offsets_bytes = off_c.restore()?;
            m.emit_long_index_iter(
                "o2hprof",
                std::iter::once(0i64).chain(mm.sorted().iter().map(|&old_id| {
                    let lo = old_id as usize * 8;
                    offsets_bytes
                        .get(lo..lo + 8)
                        .and_then(|s| s.try_into().ok())
                        .map(i64::from_le_bytes)
                        .unwrap_or(0)
                })),
            )?;
            drop(offsets_bytes);
        }
    } else {
        drop(mat_hprof_offsets_c);
    }
    crate::trace::probe("main: after emit o2hprof");
    crate::trace::probe("main: before mat_inv (free_addrs done at idx emission)");
    // Build the row→class-object id inverse table now that mm is available, so
    // we can prefer reachable class-objects when multiple map to the same row.
    let mut mat_inv: Option<Vec<i32>> =
        if let (Some(mm), Some(coc)) = (mat_map.as_ref(), mat_coc_snapshot.as_ref()) {
            Some(mat::build_row_to_classobj_id(coc, g.class_names.len(), mm))
        } else {
            None
        };
    // Patch alias rows: some class names have two histogram rows — a canonical row
    // (JLC_KEY or PRIM_KEY) where the class-object is registered, and an addr-based
    // row where instances are counted. Only the canonical row has inv[row] != -1.
    // For the MAT o2c table, alias rows (same name, inv==-1) must map to the same
    // class-object as the canonical row.
    if let (Some(ref mut inv), Some(ref mm)) = (mat_inv.as_mut(), mat_map.as_ref()) {
        // Build: name → canonical class-object mat-id (first row with inv[row]!=-1)
        let mut name_to_coid: std::collections::HashMap<&str, i32> =
            std::collections::HashMap::new();
        for (row, name) in g.class_names.iter().enumerate() {
            if inv[row] >= 0 {
                name_to_coid.entry(name.as_str()).or_insert(inv[row]);
            }
        }
        // Fill alias rows that have inv==-1 but a canonical entry for the same name exists.
        for (row, name) in g.class_names.iter().enumerate() {
            if inv[row] < 0 {
                if let Some(&coid) = name_to_coid.get(name.as_str()) {
                    inv[row] = coid;
                }
            }
        }
        let _ = mm; // mm borrow ends here
    };
    // Resolve class_obj_ids from the raw class_idx rows now that mat_inv is ready.
    // mat_fwd_snap.1 holds the compressed class_idx; restore, map through inv,
    // then re-compress so the 45 MB array doesn't inflate the emit_outbound peak.
    let mat_class_obj_ids_c: Option<cvec::CompressedU32> =
        if let (Some(inv), Some(fwd_snap)) = (mat_inv.as_ref(), mat_fwd_snap.as_ref()) {
            let class_idx_rows = fwd_snap.1.restore()?;
            let result: Vec<u32> = class_idx_rows
                .iter()
                .map(|&row| {
                    let coid = inv[row as usize];
                    if coid < 0 { u32::MAX } else { coid as u32 }
                })
                .collect();
            Some(cvec::CompressedU32::compress(&result, compress)?)
        } else {
            None
        };
    crate::trace::trim();
    crate::trace::probe("main: before emit_outbound");
    // g.idom was compressed earlier (after dominator) and dropped during MatIdMap::build.
    // It remains compressed in mat_idom_c; no re-compression needed here.
    // MAT: emit `outbound` IntArray1N in MAT id order.
    // We rebuild the forward CSR by rescanning the HPROF file using
    // mat_outbound_rescan_ctx (id_map + class info). fwd_off is restored from
    // mat_fwd_snap.0 and used as per-object write cursors (modified in-place):
    // after scatter, fwd_off[d] = end position; start[d] = fwd_off[d-1].
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        if let (Some((fwd_off_c, _class_idx_c)), Some(rescan_ctx)) =
            (mat_fwd_snap.as_ref(), mat_outbound_rescan_ctx.as_ref())
        {
            // Restore fwd_off (prefix-sum offsets), drop compressed blob.
            let mut fwd_off = fwd_off_c.restore()?;
            let total_edges = if !fwd_off.is_empty() {
                fwd_off[fwd_off.len() - 1] as usize
            } else {
                0
            };
            // Pre-allocate fwd_tgt and scatter-fill via HPROF rescan.
            let mut fwd_tgt: Vec<u32> = vec![0u32; total_edges];
            crate::trace::probe("main: before outbound rescan (fwd_off+fwd_tgt allocated)");
            crate::pass2::rescan_outbound(rescan_ctx, &mut fwd_off, &mut fwd_tgt)?;
            crate::trace::probe("main: after outbound rescan");
            // id_map was live during rescan (2 GB) and is now freed; trim to return
            // freed pages before restoring class_obj_ids, saving ~2 GB from emit peak.
            crate::trace::trim();
            // Restore class_obj_ids AFTER the rescan to avoid inflating the rescan peak by 2 GB.
            let class_obj_ids = mat_class_obj_ids_c
                .as_ref()
                .expect("mat_class_obj_ids_c built when mat present")
                .restore()?;
            // Emit outbound in MAT id order. After scatter, fwd_off[d] = end pos;
            // start[d] = fwd_off[d-1] (or 0 for d==0).
            // Translate fwd_tgt entries (dense ids) to MAT ids in-place to avoid
            // a large per-object scratch Vec that can inflate peak RSS by 1-2 GB
            // for objects with high out-degree (large arrays, class objects).
            let n_entries = mm.mat_count();
            let sorted = mm.sorted();
            let mut idx = 0usize;
            m.emit_outbound_cb(n_entries, |push| {
                if idx == 0 {
                    idx += 1;
                    return Ok(());
                }
                let old_id = sorted[idx - 1];
                idx += 1;
                let lo = if old_id == 0 {
                    0
                } else {
                    fwd_off[old_id as usize - 1] as usize
                };
                let hi = fwd_off[old_id as usize] as usize;
                let coid = class_obj_ids[old_id as usize];
                let class_mat = if coid == u32::MAX {
                    0i32
                } else {
                    mm.translate(coid as i32).max(0)
                };
                // Translate dense ids to MAT ids in-place; compact reachable ones to front.
                let mut count = 0usize;
                for i in lo..hi {
                    let mid = mm.translate(fwd_tgt[i] as i32);
                    if mid >= 0 {
                        fwd_tgt[lo + count] = mid as u32;
                        count += 1;
                    }
                }
                fwd_tgt[lo..lo + count].sort_unstable();
                // Emit class_mat first, then remaining edges (dedup, skip class_mat).
                let class_u = class_mat as u32;
                push(class_mat)?;
                let mut prev = u32::MAX;
                for &v in &fwd_tgt[lo..lo + count] {
                    if v != class_u && v != prev {
                        push(v as i32)?;
                        prev = v;
                    }
                }
                Ok(())
            })?;
            crate::trace::probe("main: after emit_outbound_cb (before drops)");
            drop(fwd_tgt);
            drop(fwd_off);
            drop(class_obj_ids);
            crate::trace::trim();
        }
    }
    drop(mat_outbound_rescan_ctx);
    drop(mat_fwd_snap);
    drop(mat_class_obj_ids_c);
    crate::trace::probe(
        "main: after drop(mat_fwd_snap) — restore inb_data + build inb offset table",
    );
    // Restore inb_data now (was compressed across emit_outbound to save ~80 MB).
    let inb_data = inb_data_c.restore()?;
    // MAT inbound: build a block-sampled byte-offset table into inb_data.
    // Stores one u64 offset per INB_BLOCK_MAT pre-orders (~256 MB for 513M nodes).
    // Using u64 avoids overflow when inb_data exceeds 4 GB on large dumps.
    // dfn[dense] = pre_order; vertex[pre_order] = dense_id.
    const INB_BLOCK_MAT: usize = 16;
    let mat_inb_ctx: Option<(Vec<u32>, Vec<u64>, Vec<u32>)> =
        if let (Some(dfn_c), Some(vertex_c)) = (mat_dfn_save_c, mat_vertex_save_c) {
            let dfn = dfn_c.restore()?;
            let vertex = vertex_c.restore()?;
            let n = g.n;
            let mut off: Vec<u64> = Vec::with_capacity(n / INB_BLOCK_MAT + 2);
            let mut pos = 0usize;
            for pre in 0..n {
                if pre % INB_BLOCK_MAT == 0 {
                    off.push(pos as u64);
                }
                let (count, c0) = vbyte::decode_one(&inb_data[pos..]);
                pos += c0;
                for _ in 0..count {
                    let (_, c1) = vbyte::decode_one(&inb_data[pos..]);
                    pos += c1;
                }
            }
            crate::trace::probe("main: after inb_pre_off build");
            Some((dfn, off, vertex))
        } else {
            None
        };
    // MAT: object → class (o2c, mat ids) and class → its reachable instances.
    // MAT finds a class's instances (ClassImpl.getObjectIds) as a run at the
    // start of the class object's inbound list, addressed by the class's
    // cacheEntry {start, count}; the inbound lists below put them there.
    let mat_o2c: Option<Vec<i32>> = if mat.is_some() {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        let inv = mat_inv.as_ref().expect("mat_inv built when mat present");
        let class_idx_vec: Vec<u32> = class_idx_c.restore()?;
        Some(mat::object_classes(mm, inv, &class_idx_vec, &g.class_names))
    } else {
        None
    };
    let mat_c2o: Option<(Vec<u32>, Vec<i32>)> = mat_o2c.as_ref().map(|o2c| {
        // CSR over class mat ids: off[c]..off[c+1] are c's instances, sorted.
        let mut off = vec![0u32; o2c.len() + 1];
        for &c in o2c {
            off[c as usize + 1] += 1;
        }
        for i in 0..o2c.len() {
            off[i + 1] += off[i];
        }
        let mut next = off.clone();
        let mut ids = vec![0i32; o2c.len()];
        for (id, &c) in o2c.iter().enumerate() {
            ids[next[c as usize] as usize] = id as i32;
            next[c as usize] += 1;
        }
        (off, ids)
    });
    // class mat id → (start in the inbound body, instance count)
    let mut mat_cache_entries: std::collections::HashMap<i32, (i32, i32)> =
        std::collections::HashMap::new();
    // MAT: emit `inbound` IntArray1N in MAT id order. Decode each object's
    // referrers on demand from inb_data using the block-offset table.
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        if let Some((dfn, inb_pre_off, vertex)) = mat_inb_ctx.as_ref() {
            let o2c = mat_o2c.as_deref().expect("o2c computed with mat");
            let (c2o_off, c2o_ids) = mat_c2o.as_ref().expect("c2o computed with mat");
            let mut body_len: u64 = 0;
            let cache_entries = &mut mat_cache_entries;
            let iter = std::iter::once(Vec::new()) // entry 0 = synthetic root
                .chain(mm.sorted().iter().enumerate().map(|(idx, &old_id)| {
                    let mat_id = idx + 1;
                    let pre = dfn[old_id as usize] as usize;
                    // Seek to block start, then skip (pre % INB_BLOCK_MAT) entries.
                    let block_start = pre - (pre % INB_BLOCK_MAT);
                    let mut pos = inb_pre_off[block_start / INB_BLOCK_MAT] as usize;
                    for _skip in block_start..pre {
                        let (skip_count, c0) = vbyte::decode_one(&inb_data[pos..]);
                        pos += c0;
                        for _ in 0..skip_count {
                            let (_, c1) = vbyte::decode_one(&inb_data[pos..]);
                            pos += c1;
                        }
                    }
                    let (count, c0) = vbyte::decode_one(&inb_data[pos..]);
                    pos += c0;
                    let mut e: Vec<i32> = Vec::with_capacity(count as usize);
                    let mut prev: u32 = 0;
                    for _ in 0..count {
                        let (delta, c1) = vbyte::decode_one(&inb_data[pos..]);
                        pos += c1;
                        prev += delta;
                        if prev > 0 {
                            let dense = vertex[prev as usize] as i32;
                            let mid = mm.translate(dense);
                            if mid >= 0 {
                                e.push(mid);
                            }
                        }
                    }
                    e.sort_unstable();
                    // A class object's list starts with its instances (MAT's
                    // object → class reference), then its other referrers.
                    let inst = &c2o_ids[c2o_off[mat_id] as usize..c2o_off[mat_id + 1] as usize];
                    if !inst.is_empty() {
                        e.retain(|&r| o2c[r as usize] as usize != mat_id);
                        let mut list = Vec::with_capacity(inst.len() + e.len());
                        list.extend_from_slice(inst);
                        list.extend_from_slice(&e);
                        e = list;
                        cache_entries.insert(mat_id as i32, (body_len as i32, inst.len() as i32));
                    }
                    body_len += e.len() as u64;
                    e
                }));
            m.emit_inbound_iter(iter)?;
            crate::trace::trim();
        }
    }
    drop(mat_inb_ctx);
    drop(mat_c2o);
    if let Some(meta) = mat_class_meta.as_mut() {
        meta.cache_entries = std::mem::take(&mut mat_cache_entries);
    }
    // Restore g.idom from compressed blob (it was compressed before emit_outbound
    // to save ~1.3 GB of RSS during the outbound + inbound emission window).
    if let Some(c) = mat_idom_c {
        g.idom = c.restore()?;
    }
    // MAT: emit the `domIn` IntIndex in MAT id order. mat-id 0 (synthetic root)
    // has no dominator (superroot = -1, stored as 1). For mat-ids 1..N look up
    // the old dense-id, translate idom[old] to a mat-id, then add 2 per MAT's
    // convention (superroot stored as 1, id 0 → 2, etc.).
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        let n_u = g.n as u32;
        let mc = mm.mat_count();
        let mut domin: Vec<i32> = Vec::with_capacity(mc);
        // id-0 = synthetic superroot, its own dominator is the superroot (-1+2=1)
        domin.push(1i32);
        for &old_id in mm.sorted() {
            let d = g.idom[old_id as usize];
            let mat_idom = if d == n_u || d == u32::MAX {
                // dominated by virtual root = MAT superroot (-1), stored +2 = 1
                1i32
            } else {
                // translate old idom to mat-id (+2 per MAT convention)
                let mid = mm.translate(d as i32);
                if mid < 0 { 1i32 } else { mid + 2 }
            };
            domin.push(mat_idom);
        }
        m.emit_dom_in(&domin)?;
    }
    // inb_data is consumed by emit_inbound (for MAT) and then no longer needed.
    // inb_block_off was already freed right after compute_dominators above.
    drop(inb_data);
    crate::trace::trim();

    // Build the dominator-children CSR ONCE and share it across compute_retained
    // (hasSame DFS) and report::leak_suspects (both previously rebuilt it, ~6GB
    // redundant @514M). Built BEFORE restoring shallow/class_idx: the build's
    // transient (child_deg+child_off+child_tgt ~8GB, child_deg freed inside)
    // must not coexist with the 4GB dense shallow+class_idx -> that stacking
    // was the ~22GB global peak. It reads only idom.
    crate::trace::probe("main: before build_dom_children_csr");
    let (dc_off, dc_tgt) = retained::build_dom_children_csr(g.n, &g.idom);
    crate::trace::probe("main: after build_dom_children_csr");
    t_dark!("dom_children_csr done");

    // g.idom is kept live (uncompressed) across compute_retained + build_model.
    // A prior version Deflate9-compressed it here (~2 GB) and restored it before
    // build_model to save ~1.7 GB in this window — but profiling showed the global
    // peak RSS is set much earlier (inbound CSR build), so this window is nowhere
    // near the peak; the compress cost ~208s for zero peak-RSS benefit. Removed.
    // MAT: emit the `domOut` IntArray1N (unsorted) in MAT id order.
    // Layout: entry[0] = vroot's dom-children (= MAT GC roots), entry[1] = dom-
    // children of mat-id 0 (synthetic root, always empty), entries[2..mc+1] =
    // dom-children of mat-ids 1..mc-1 (real objects). Streaming to avoid a
    // large Vec<Vec<i32>> materialisation.
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        let n = g.n;
        // entry 0: vroot's dom-children
        let lo0 = dc_off[n] as usize;
        let hi0 = dc_off[n + 1] as usize;
        let vroot_children: Vec<i32> = dc_tgt[lo0..hi0]
            .iter()
            .filter_map(|&v| {
                let mid = mm.translate(v as i32);
                if mid >= 0 { Some(mid) } else { None }
            })
            .collect();
        let iter = std::iter::once(vroot_children)
            .chain(std::iter::once(Vec::new())) // entry 1: mat-id 0 synthetic root
            .chain(mm.sorted().iter().map(|&old_id| {
                let lo = dc_off[old_id as usize] as usize;
                let hi = dc_off[old_id as usize + 1] as usize;
                dc_tgt[lo..hi]
                    .iter()
                    .filter_map(|&v| {
                        let mid = mm.translate(v as i32);
                        if mid >= 0 { Some(mid) } else { None }
                    })
                    .collect::<Vec<i32>>()
            }));
        m.emit_dom_out_iter(iter)?;
        crate::trace::trim();
    }

    // MAT: emit o2c (mat-id -> class-object mat-id) and a2s (mat-id -> shallow
    // size) in MAT id order. Restore the compressed blobs transiently for random
    // access by old dense-id; the restore below will do it again for the report
    // phase (restoring a compressed blob is idempotent and cheap).
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        let shallow_vec: Vec<u32> = shallow_c.restore()?;
        let mc = mm.mat_count();

        // Computed before the inbound index, which needed it too.
        let o2c_vals = mat_o2c.expect("o2c computed with mat");
        m.emit_int_index("o2c", &o2c_vals)?;
        drop(o2c_vals);

        // a2s: mat-id 0 → size 0; others from shallow in old-id order
        let mut a2s_vals: Vec<i32> = Vec::with_capacity(mc);
        a2s_vals.push(0i32);
        for &old_id in mm.sorted() {
            let sz = shallow_vec[old_id as usize] as i64;
            a2s_vals.push(mat::size_compress(sz));
        }
        drop(shallow_vec);
        m.emit_int_index("a2s", &a2s_vals)?;
    }

    // Restore shallow/class_idx now that the CSR-build transient has freed
    // child_deg (dominator already freed the inbound CSR too).
    if compress != cvec::Codec::None {
        g.shallow = shallow_c.restore()?;
        g.class_idx = class_idx_c.restore()?;
    }
    drop(shallow_c);
    drop(class_idx_c);
    crate::trace::probe("main: after restore shallow/class_idx");
    t_dark!("restore shallow/class_idx done");
    let t = Instant::now();
    progress::phase("computing retained sizes");
    let class_count = g.class_names.len();
    // Most objects dominate nothing: for a plain analysis (no OQL query and no
    // MAT emission, which read the dense CSR) keep offsets only for nodes with
    // children. Frees ~1.5 GB at 514 M objects before the retained array is
    // allocated — this window (retained → build_model) was the binding RSS
    // peak of basic analysis on the 34 GB reference dump.
    let dc = if flat_queries.is_empty() && mat.is_none() {
        let dc = retained::DomChildren::compact(dc_off, dc_tgt);
        crate::trace::trim();
        crate::trace::probe("main: after compacting dominator-children CSR");
        dc
    } else {
        retained::DomChildren::Dense {
            off: dc_off,
            tgt: dc_tgt,
        }
    };
    let (retained, has_same, depth_counts, loader_retained) =
        retained::compute_retained_with_loaders(
            g.n,
            &g.shallow,
            &g.class_idx,
            class_count,
            &g.class_obj_class_idx,
            g.jlc_idx,
            &dc,
            &g.class_loader_id,
        );
    g.loader_retained = loader_retained;
    g.retained = retained;
    g.has_same_class_ancestor = has_same;
    log(verbose, "retained", t.elapsed().as_secs_f64());
    t_dark!("compute_retained done");

    // Compute field_stats now (while the saved fwd clone is live and retained is populated),
    // then immediately free the clone to avoid carrying it through build_model's allocations.
    let precomputed_field_stats_main: Option<crate::report::FieldStats> =
        if let Some((fwd_off, fwd_tgt)) = field_stats_fwd_main {
            g.fwd_offsets = fwd_off;
            g.fwd_targets = fwd_tgt;
            let fs = crate::report::build_field_stats(&g);
            g.fwd_offsets = Vec::new();
            g.fwd_targets = crate::chunkvec::ChunkU32::default();
            Some(fs)
        } else {
            None
        };
    t_dark!("field_stats done");

    // Finalize cross-phase (@retainedHeapSize) queries now that retained sizes
    // exist. Phase-1 results pass through; carried indices are joined against
    // g.retained, then all results reassemble in original query order.
    let query_asts: Vec<query::ast::Query> = flat_queries.iter().map(|(q, _)| q.clone()).collect();
    // Dominator stages read idom + the dominator-children CSR (dc_off/dc_tgt),
    // both live in this window. The IdMap is built empty: the dense address
    // table was compressed away at ~L973 (its 4.1GB dense form must not rejoin
    // the RSS peak), and dominator result rows assert on dense indices, not
    // addresses. A later stage that genuinely needs addresses will thread them.
    let id_map = query::stage_runner::IdMap::new(&[]);
    // Thread the query-gated RefWalk CSR into the resume window. Built only when
    // a RefWalk query ran; otherwise the borrowed slices are empty and the shared
    // empty tail map is used, keeping non-RefWalk runs byte/RSS-identical.
    let rw_off: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_off);
    let rw_tgt: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_tgt);
    let rw_field: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_field);
    let rw_names: &[String] = refwalk_csr.as_ref().map_or(&[], |c| &c.field_names);
    let rw_tails = refwalk_csr
        .as_ref()
        .map_or(&*query::stage_runner::EMPTY_REFWALK_TAILS, |c| &c.tails);
    let rw_trunc = refwalk_csr.as_ref().is_some_and(|c| c.truncated);
    // Thread the query-gated edge structures (built at the forward-CSR hook above)
    // into the resume window. Both are `None`/empty on a no-edge run, so the
    // borrowed slices stay empty and behavior is identical to today.
    let in_off: &[u32] = retained_inbound.as_ref().map_or(&[], |(o, _)| o);
    let in_tgt: &[u32] = retained_inbound.as_ref().map_or(&[], |(_, t)| t);
    // Thread the query-gated toString(s) string values into the resume window.
    // Built only when a toString(s) query ran; empty otherwise — non-toString
    // runs keep the shared EMPTY_STRING_VALUES borrow, byte/RSS-identical.
    let sv_ref: &std::collections::HashMap<u32, String> = if string_values.is_empty() {
        &query::stage_runner::EMPTY_STRING_VALUES
    } else {
        &string_values
    };
    // Build the query-gated GC-root-tags lookup (`dense_idx → heap::ROOT_*`) for
    // `@GCRoots`/`@GCRootInfo`/`@info`, ONLY when some plan armed `needs.gc_roots`.
    // Source: zip `g.gc_root_indices` with `g.gc_root_types`, which are aligned
    // 1:1 by construction (both emitted together from the sorted root set in
    // `pass2::mod`; the same pairing `report::build` trusts) — so no fragile
    // address→dense re-derivation is needed and root types can't be mispaired.
    // When no gcroot query ran, the empty static keeps this run byte/RSS-identical.
    let gc_root_tags: std::collections::HashMap<u32, u8> =
        if flat_queries.iter().any(|(_, p)| p.needs.gc_roots) {
            g.gc_root_indices
                .iter()
                .zip(g.gc_root_types.iter())
                .map(|(&idx, &ty)| (idx, ty))
                .collect()
        } else {
            std::collections::HashMap::new()
        };
    let gc_root_tags_ref: &std::collections::HashMap<u32, u8> = if gc_root_tags.is_empty() {
        &query::stage_runner::EMPTY_GC_ROOT_TAGS
    } else {
        &gc_root_tags
    };
    // Build category slice for @category OQL attribute
    let classifier = crate::classify::build_classifier(opts.categories.clone());
    let class_categories: Vec<String> = g
        .class_names
        .iter()
        .map(|n| {
            classifier
                .classify(&crate::report::format::pretty_class_name(n))
                .to_string()
        })
        .collect();
    let flat_results = query::stage_runner::resume(
        query_state,
        &query_asts,
        &query::stage_runner::LateCtx {
            retained: &g.retained,
            idom: &g.idom,
            dc_off: dc.dense_parts().0,
            dc_tgt: dc.dense_parts().1,
            shallow: &g.shallow,
            id_map: &id_map,
            fwd_off: rw_off,
            fwd_tgt: rw_tgt,
            fwd_field: rw_field,
            field_names: rw_names,
            refwalk_tails: rw_tails,
            refwalk_truncated: rw_trunc,
            in_off,
            in_tgt,
            retained_edges: retained_edges.as_ref(),
            string_values: sv_ref,
            string_values_truncated,
            gc_root_tags: gc_root_tags_ref,
            class_idx: &g.class_idx,
            class_names: &g.class_names,
            class_categories: &class_categories,
            class_super_idx: &g.class_super_idx,
            coll_sizes: &g.coll_sizes,
            coll_descs: &opts.coll_descs,
            dump_path: Some(std::path::PathBuf::from(input)),
            offsets: &[],
            id_size,
        },
    );

    // `--reachable-only` OQL pruning (opt-in for the analyze command; the default
    // is raw heap, kept byte-identical by the `None` guard). `resume` returns
    // results in slot order (1:1 with `flat_queries`), so `flat_results[i]` is
    // slot `i`. Prune each slot's rows by its scan-captured SOURCE dense index
    // BEFORE UNION-collapse — the same exact-index approach the `query` subcommand
    // uses, so a projected `@objectAddress` (a raw heap address) prunes correctly
    // instead of being mis-read as a dense index. Row-EXPANDING late ops
    // (dominators / AS RETAINED SET / edges) emit rows that are not the original
    // matched objects, so the source sidecar does not align — those slots are left
    // unpruned.
    let mut flat_results = flat_results;
    if let Some(dfn) = &reach_dfn {
        for (slot, r) in flat_results.iter_mut().enumerate() {
            let row_expanding = flat_queries.get(slot).is_some_and(|(_, p)| {
                p.late_ops.iter().any(|op| {
                    matches!(
                        op,
                        query::plan::StageOp::RetainedSet { .. }
                            | query::plan::StageOp::DominatorChildren { .. }
                            | query::plan::StageOp::DominatorOf
                            | query::plan::StageOp::EdgeLookup { .. }
                            | query::plan::StageOp::BoundedPath { .. }
                    )
                })
            });
            if row_expanding {
                continue;
            }
            if let Some(src) = row_src_by_slot.get(&slot) {
                query::run::filter_result_by_src(r, src, dfn);
            }
        }
    }

    let mut query_results = query::run::collapse_union_results(flat_results, &union_groups);

    // Step D: surface the edge-retention note on edge-using result rows. Only
    // present when an edge feature is armed; attaching it to edge-using result
    // rows keeps a no-edge run's JSON byte-identical (`note` is skipped when
    // `None`). After `collapse_union_results`, `query_results` is one row per
    // ORIGINAL top-level query, in `parsed_queries` order — zip against that (a
    // UNION branch's edge use is detected because `plan_run` scans branches too).
    debug_assert_eq!(query_results.len(), parsed_queries.len());
    if let Some(note) = run_flags.retention_note() {
        for (r, (q, _)) in query_results.iter_mut().zip(parsed_queries.iter()) {
            if query_uses_edges(q) && r.note.is_none() {
                r.note = Some(note.clone());
            }
        }
    }

    // MAT: emit the `o2ret` LongIndex in MAT id order.
    // mat-id 0 (synthetic root) gets 0 retained size.
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        let mc = mm.mat_count();
        let mut o2ret_vals: Vec<i64> = Vec::with_capacity(mc);
        o2ret_vals.push(0i64); // synthetic root
        for &old_id in mm.sorted() {
            o2ret_vals.push(g.retained[old_id as usize] as i64);
        }
        m.emit_long_index("o2ret", &o2ret_vals)?;
    }

    // MAT: emit i2sv2 (per-class retained-size cache) and .threads.
    // Both depend on g.retained (just computed above) and mm (mat id map).
    if let Some(ref m) = mat {
        let mm = mat_map.as_ref().expect("mat_map built with mat");
        let inv = mat_inv.as_ref().expect("mat_inv built when mat present");

        // i2sv2: sum retained sizes by class (in mat-id order of the class object).
        // inv[row] = old_class_obj_dense_id; mm.translate → class mat-id.
        // Accumulate per-row retained sums, then emit (class_mat_id, sum) pairs.
        let num_rows = g.class_names.len();
        let mut per_class_retained: Vec<i64> = vec![0i64; num_rows];
        for i in 0..g.n {
            if g.idom[i] != u32::MAX {
                let row = g.class_idx[i] as usize;
                if row < num_rows {
                    per_class_retained[row] += g.retained[i] as i64;
                }
            }
        }
        let class_iter = (0..num_rows).filter_map(|row| {
            let old_cobj = inv[row];
            if old_cobj < 0 {
                return None;
            }
            let mat_cid = mm.translate(old_cobj);
            if mat_cid <= 0 {
                return None;
            }
            Some((mat_cid, per_class_retained[row]))
        });
        m.emit_i2sv2(class_iter)?;

        // .threads: thread stacks (addresses from mm).
        m.emit_threads(&g.thread_stacks, mm, &g.thread_local_frame_samples)?;

        // .index: master Java serialization stream.
        if let Some(ref meta) = mat_class_meta {
            m.emit_dot_index(
                meta,
                &g.class_names,
                &g.class_loader_id,
                &g.class_obj_class_idx,
                inv,
                mm,
                g.n,
                &g.shallow,
                &g.class_idx,
            )?;
        }
    }

    // Restore + aggregate + free the alloc stack serials in a bounded window
    // right after compute_retained (needs g.shallow + g.retained, both live
    // now). Skipped entirely when skip_report is set (mat caches mode).
    let alloc_sites = if opts.skip_report {
        None
    } else if !report::alloc_traces_have_frames(&g) {
        // Only frameless (dummy) traces: nothing to aggregate, skip the stream.
        Some(report::AllocSites {
            traces_present: false,
            sites: vec![],
        })
    } else if let Some(c) = alloc_serial_c {
        // Stream the deflate blob through a 64 KiB scratch buffer, feeding each
        // serial into the accumulator in index order. Never materialises the
        // ~2GB decompressed byte buffer OR a collected Vec<u32> — the transient
        // is O(64 KiB), well under the binding rpo peak.
        let mut agg = report::AllocAgg::new(&g, opts.alloc_sites_top);
        c.for_each_u32(|serial| agg.push(serial))?;
        let a = agg.finish();
        g.alloc_frames_by_serial = None;
        crate::trace::trim();
        Some(a)
    } else {
        // Codec::None path (never taken on the big dump): aggregate directly.
        let a = report::build_alloc_sites(&g, opts.alloc_sites_top);
        g.alloc_stack_serial = Vec::new();
        g.alloc_frames_by_serial = None;
        Some(a)
    };

    if opts.skip_report {
        // mat caches mode: no report needed, skip build_model + render entirely.
        drop(dc);
        log(verbose, "total", t_total.elapsed().as_secs_f64());
        return Ok(());
    }

    let t = Instant::now();
    progress::phase("building report");
    crate::trace::probe("report: before build_model");
    // build_model reads has_same_class_ancestor (system-overview group) and
    // dc_off/dc_tgt (leak-suspect group) and stores only bounded aggregates,
    // so both can be freed immediately after it returns. depth_counts is the
    // B2 dominator-depth histogram tallied during compute_retained's DFS (no
    // separate ~2GB per-object memo scan).
    let mut report = report::build_model(
        &mut g,
        dc,
        opts.leak_children_cap,
        &depth_counts,
        &opts,
        alloc_sites,
        precomputed_field_stats_main,
        redacted,
    );
    crate::trace::probe("report: after build_model");
    t_dark!("build_model done");
    g.has_same_class_ancestor = crate::bitset::Bitset::default(); // consumed by build_model
    // dc_off and dc_tgt were moved into build_model and freed early inside it.
    crate::trace::trim();
    // Fill in blank oql text and default names (from-target-derived, else
    // `q{N}`) for the printed tables.
    finalize_query_labels(&mut query_results, &query_texts, &parsed_queries);
    attach_viz(&mut query_results, &collected);
    report.queries = std::mem::take(&mut query_results);
    report.truncated_input = truncated_input;

    let out_text = match format {
        OutputFormat::Md => {
            let md = report::render_markdown(&report);
            crate::trace::probe("report: after render_markdown");
            md
        }
        OutputFormat::MdGraphs => {
            let md = report::render_markdown_graphs(&report);
            crate::trace::probe("report: after render_markdown_graphs");
            md
        }
        OutputFormat::Json => {
            // serde_json over a struct preserves field declaration order, so
            // output is deterministic. Compact (not pretty): indentation was
            // ~27% of the bytes on a 34 GB dump's report; pipe through `jq .`
            // to read it.
            let js = serde_json::to_string(&report).map_err(io::Error::other)?;
            crate::trace::probe("report: after serialize_json");
            js
        }
        OutputFormat::Html => {
            let h = if opts.dev_report {
                html::render_html_dev(&report, opts.bundle_path.as_deref())
            } else {
                html::render_html(&report)
            };
            crate::trace::probe("report: after render_html");
            h
        }
    };
    log(verbose, "report", t.elapsed().as_secs_f64());
    t_dark!("render done");

    // Never write a report built from a dump that changed underneath us
    // (still being written): with_stable_dump waits and restarts instead.
    source.verify_unchanged()?;

    // Clear the progress line before emitting output, so it does not linger on
    // stderr next to the report (or leak into a piped tail).
    progress::done();
    write_output(output, &out_text).map_err(|e| {
        // Name the OUTPUT path here so the analyze error hint does not later
        // re-attribute an output-write failure to the input file.
        let target = output.unwrap_or("<stdout>");
        io::Error::new(e.kind(), format!("cannot write '{target}': {e}"))
    })?;

    log(verbose, "total", t_total.elapsed().as_secs_f64());
    t_dark!("write+total done");
    Ok(())
}

struct CachedParts {
    report: report::Report,
    cache: hprof_analyzer::cache::CacheDir,
}

impl From<hprof_analyzer::cache::CachedSession> for CachedParts {
    fn from(s: hprof_analyzer::cache::CachedSession) -> Self {
        CachedParts {
            report: s.report,
            cache: s.cache,
        }
    }
}

/// Top-level report with `--cache`: one parse through the cached pipeline
/// (`analyze_with_cache`, as `heap report`), which writes the query-ready disk
/// cache, then the report is rendered and any `--query` results are embedded.
/// Queries run from the cache just written when their shape allows, else by a
/// scan (the same fallbacks as the `query` subcommand).
fn run_cached(
    input: &str,
    output: Option<&str>,
    format: OutputFormat,
    mut opts: AnalyzeOptions,
) -> io::Result<()> {
    opts.query_cache = true;
    let path = std::path::Path::new(input);
    let show_progress = io::stderr().is_terminal();
    let sess = hprof_analyzer::analyze_with_cache(
        path,
        &opts,
        hprof_analyzer::cache::CacheMode::Full,
        |stage| {
            if show_progress {
                eprint!("\r\x1b[K[hprof] {stage}...");
            }
        },
    )?;
    if show_progress {
        eprint!("\r\x1b[K");
    }
    let CachedParts { mut report, cache } = CachedParts::from(sess);

    let collected = collect_query_texts(&opts)?;
    if !collected.is_empty() {
        let query_texts: Vec<String> = collected.iter().map(|c| c.text.clone()).collect();
        let sources: Vec<Option<(String, usize)>> =
            collected.iter().map(|c| c.source.clone()).collect();
        let parsed = parse_plan_queries(&query_texts, &sources, opts.query_path_depth, &opts)?;
        // Each query the fresh cache can answer is answered from it; the rest is scanned.
        let (mut slots, _miss) = run_oql::warm_split(input, &parsed, opts.reachable_only)?;
        let rest_idx: Vec<usize> = (0..parsed.len()).filter(|&i| slots[i].is_none()).collect();
        if !rest_idx.is_empty() {
            let rest: Vec<_> = rest_idx.iter().map(|&i| parsed[i].clone()).collect();
            let (flat, union_groups) = query::run::expand_union_queries(&rest);
            let uses_subqueries = rest.iter().any(|(_, p)| p.uses_subqueries());
            let values_only = rest
                .iter()
                .all(|(q, _)| matches!(q.from, crate::query::ast::FromSource::Values { .. }));
            let scanned = if values_only || uses_subqueries {
                query::run::run_single_dump(input, &rest, opts.reachable_only)?
            } else {
                run_oql_escalated(input, &flat, &union_groups, opts.reachable_only, &opts)?
            };
            for (&i, r) in rest_idx.iter().zip(scanned) {
                slots[i] = Some(r);
            }
        }
        let mut results: Vec<query::model::QueryResult> = slots.into_iter().flatten().collect();
        finalize_query_labels(&mut results, &query_texts, &parsed);
        attach_viz(&mut results, &collected);
        report.queries = results;
        // Keep the results with the cached report too (MCP / `heap report` read it).
        if let Err(e) = cache.write_report(&report) {
            eprintln!("hprof-cache: could not store the query results in the cached report: {e}");
        }
    }

    let out_text = match format {
        OutputFormat::Md => report::render_markdown(&report),
        OutputFormat::MdGraphs => report::render_markdown_graphs(&report),
        OutputFormat::Json => serde_json::to_string(&report).map_err(io::Error::other)?,
        OutputFormat::Html => html::render_html(&report),
    };
    write_output(output, &out_text).map_err(|e| {
        let target = output.unwrap_or("<stdout>");
        io::Error::new(e.kind(), format!("cannot write '{target}': {e}"))
    })?;
    // Machine-readable and Markdown copies of the query results beside the report.
    if let (Some(out), false) = (output, report.queries.is_empty()) {
        let json = serde_json::to_string_pretty(&report.queries).map_err(io::Error::other)?;
        std::fs::write(format!("{out}.queries.json"), json)?;
        let mut md = String::new();
        report::render_custom_queries(&report.queries, &mut md);
        std::fs::write(format!("{out}.queries.md"), md)?;
    }
    Ok(())
}

fn inspect_field_value_to_json(fv: &hprof_analyzer::objread::FieldValue) -> serde_json::Value {
    match fv {
        hprof_analyzer::objread::FieldValue::Prim(v) => v.clone(),
        hprof_analyzer::objread::FieldValue::Ref(addr) => {
            serde_json::json!({"address": format!("0x{addr:x}")})
        }
        hprof_analyzer::objread::FieldValue::Null => serde_json::Value::Null,
    }
}

#[allow(dead_code)]
fn inspect_field_display(fv: &hprof_analyzer::objread::FieldValue) -> String {
    match fv {
        hprof_analyzer::objread::FieldValue::Prim(v) => v.to_string(),
        hprof_analyzer::objread::FieldValue::Ref(addr) => format!("0x{addr:x}"),
        hprof_analyzer::objread::FieldValue::Null => "null".to_string(),
    }
}

/// Emit pass-1 parse stats (counts + class histogram) as JSON to stdout.
fn dump_pass1_json(path: &str) -> io::Result<()> {
    let p = Pass1::run(&crate::source::HprofSource::from(path), false)?;

    let mut class_hist: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for (i, &cidx) in p.class_ids.iter().enumerate() {
        // class_ids holds interned indices; resolve to addr for kinds that
        // reference a class object (0=instance, 3=class-obj). arrays skip.
        if p.kind[i] != 0 && p.kind[i] != 3 {
            continue;
        }
        let addr = p.class_addr_table[cidx as usize];
        if let Some(ci) = p.class_map.get(&addr) {
            let name = p
                .strings
                .get(&ci.name_id)
                .cloned()
                .unwrap_or_else(|| format!("unknown@{addr:#x}"));
            *class_hist.entry(name).or_insert(0) += 1;
        }
    }

    let mut unique_roots: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for &a in &p.gc_root_addrs {
        unique_roots.insert(a);
    }

    print!("{{");
    print!(r#""id_size":{}"#, p.id_size);
    print!(r#","format":"{}""#, p.format);
    print!(r#","instances":{}"#, p.instance_count);
    print!(r#","obj_arrays":{}"#, p.obj_array_count);
    print!(r#","prim_arrays":{}"#, p.prim_array_count);
    print!(r#","classes":{}"#, p.class_dump_count);
    print!(r#","gc_roots_total":{}"#, p.gc_root_addrs.len());
    print!(r#","strings":{}"#, p.strings.len());

    print!(r#","class_histogram":{{"#);
    let mut first = true;
    for (name, count) in &class_hist {
        if !first {
            print!(",");
        }
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        print!(r#""{escaped}":{count}"#);
        first = false;
    }
    print!("}}");

    println!("}}");
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn query_path_depth_default_is_5() {
        let cli = Cli::try_parse_from(["hprof-analyzer", "heap.hprof"]).unwrap();
        assert_eq!(cli.query_path_depth, DEFAULT_QUERY_PATH_DEPTH);
        assert_eq!(cli.query_path_depth, 5);
    }

    #[test]
    fn query_path_depth_custom() {
        let cli = Cli::try_parse_from(["hprof-analyzer", "heap.hprof", "--query-path-depth", "3"])
            .unwrap();
        assert_eq!(cli.query_path_depth, 3);
    }

    #[test]
    fn query_path_depth_zero_errors() {
        let err = Cli::try_parse_from(["hprof-analyzer", "heap.hprof", "--query-path-depth", "0"])
            .err()
            .expect("zero depth must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("must be > 0"),
            "zero depth must error actionably, got: {msg}"
        );
    }

    #[test]
    fn query_path_depth_non_numeric_errors() {
        let err =
            Cli::try_parse_from(["hprof-analyzer", "heap.hprof", "--query-path-depth", "abc"])
                .err()
                .expect("non-numeric depth must be rejected");
        // clap rejects the non-numeric value at parse time.
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn query_subcommand_query_path_depth_zero_errors() {
        let err = Cli::try_parse_from([
            "hprof-analyzer",
            "query",
            "heap.hprof",
            "--query-path-depth",
            "0",
        ])
        .err()
        .expect("query subcommand zero depth must be rejected");
        assert!(
            err.to_string().contains("must be > 0"),
            "query subcommand zero depth must error actionably: {err}"
        );
    }

    #[test]
    fn parse_query_path_depth_helper() {
        assert_eq!(parse_query_path_depth("5").unwrap(), 5);
        let zero = parse_query_path_depth("0").unwrap_err();
        assert!(zero.contains("must be > 0"), "0 message: {zero}");
        assert!(
            parse_query_path_depth("abc").is_err(),
            "non-numeric must error"
        );
    }
}

#[cfg(test)]
mod completions_tests {
    use super::*;
    use clap::CommandFactory;
    use clap_complete::Shell;

    fn zsh_script() -> String {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        clap_complete::generate(Shell::Zsh, &mut cmd, "hprof-analyzer", &mut buf);
        let raw = String::from_utf8(buf).unwrap();
        patch_zsh_completions(&raw)
    }

    fn files_actions(script: &str) -> Vec<String> {
        script
            .lines()
            .filter(|l| l.contains(":_files"))
            .map(|l| l.trim().to_owned())
            .collect()
    }

    #[test]
    fn hprof_inputs_use_extension_filter() {
        let script = zsh_script();
        // Every positional/named arg that accepts a dump path must use the glob filter.
        let hprof_glob = r#"_files -g "*.hprof *.hprof.gz *.hprof.zip *.tgz *.tar.gz""#;
        for line in files_actions(&script) {
            let is_hprof_arg = line.contains(":input -- ")
                || line.contains(":input:_files")
                || line.contains(":dump -- ")
                || line.contains(":path -- Path to the .hprof")
                || line.contains("::path -- Path to the .hprof")
                || line.contains("--dump=[")
                || line.contains(":output -- Output path (.hprof")
                || line.contains(":input -- Path to the heap dump");
            if is_hprof_arg {
                assert!(
                    line.contains(hprof_glob),
                    "hprof arg missing extension filter:\n  {line}"
                );
            }
        }
    }

    #[test]
    fn json_inputs_use_extension_filter() {
        let script = zsh_script();
        let json_glob = r#"_files -g "*.json *.json.gz""#;
        for line in files_actions(&script) {
            let is_json_arg =
                line.contains(":ours -- ") || line.contains("::reports -- Report JSON");
            if is_json_arg {
                assert!(
                    line.contains(json_glob),
                    "json arg missing extension filter:\n  {line}"
                );
            }
        }
    }

    #[test]
    fn output_paths_and_other_args_are_unrestricted() {
        let script = zsh_script();
        // These args must NOT have an extension filter — the user picks the extension.
        let unrestricted = [
            "::output -- Output path; writes to stdout",
            ":OUTPUT:_files",
            ":OUTPUT:_files",
            "--query-file=",
            "--collection-config=",
            "--bundle-path=",
            "--mat-binary=",
        ];
        for line in files_actions(&script) {
            let is_unrestricted = unrestricted.iter().any(|pat| line.contains(pat));
            if is_unrestricted {
                assert!(
                    !line.contains("_files -g"),
                    "output/other arg should not have extension filter:\n  {line}"
                );
            }
        }
    }

    #[test]
    fn no_bare_files_on_hprof_args() {
        // Inverse of hprof_inputs_use_extension_filter: no hprof-description line
        // should end with bare `:_files'` (without a -g glob).
        let script = zsh_script();
        for line in script.lines() {
            if !line.contains(":_files'") {
                continue;
            }
            // bare _files = ends with `:_files'` not followed by ` -g`
            let is_hprof_arg = line.contains(":input -- ")
                || line.contains(":input:_files'")
                || line.contains(":dump -- ")
                || line.contains(":path -- Path to the .hprof")
                || line.contains("::path -- Path to the .hprof")
                || line.contains("--dump=[")
                || line.contains(":output -- Output path (.hprof")
                || line.contains(":input -- Path to the heap dump");
            if is_hprof_arg {
                assert!(
                    !line.contains(":_files'"),
                    "hprof arg still has bare _files (not filtered):\n  {line}"
                );
            }
        }
    }

    #[test]
    fn script_is_valid_zsh_compdef() {
        let script = zsh_script();
        assert!(
            script.starts_with("#compdef hprof-analyzer"),
            "script must start with #compdef"
        );
        assert!(
            script.contains("_hprof-analyzer()"),
            "must define completion fn"
        );
    }

    #[test]
    fn subcommand_spec_precedes_input_positional() {
        // The subcommand position must come before ::input/::output in the top-level
        // _arguments block so that typing "heap <TAB>" completes heap's subcommands
        // rather than file paths.  Also verify $line[1] (not $line[3]) is used in the
        // state dispatcher after the reorder.
        let script = zsh_script();
        let cmd_pos = script
            .find(r#"":: :_hprof-analyzer_commands""#)
            .expect("subcommand spec not found");
        let input_pos = script
            .find("'::input -- A ")
            .expect("input positional not found");
        assert!(
            cmd_pos < input_pos,
            "subcommand spec must appear before ::input positional in _arguments"
        );
        assert!(
            !script.contains("$line[3]"),
            "top-level state dispatcher must use $line[1] after reorder, not $line[3]"
        );
        // $line[1] must appear in the top-level state dispatcher context string
        assert!(
            script.contains("hprof-analyzer-command-$line[1]"),
            "curcontext must reference $line[1]"
        );
    }

    #[test]
    fn section_arg_has_value_completions() {
        let script = zsh_script();
        // Key sections should appear as named completions, not _default
        for section in ["triage", "leaks", "overview", "threads", "waste"] {
            assert!(
                script.contains(&format!("{section}\\:")),
                "--section is missing completion for '{section}'"
            );
        }
        // Must not fall back to _default for --section
        assert!(
            !script.contains(":SECTION:_default"),
            "--section must not use _default"
        );
    }

    #[test]
    fn topic_arg_has_value_completions() {
        let script = zsh_script();
        for topic in ["syntax", "attributes", "examples", "workflow"] {
            assert!(
                script.contains(&format!("{topic}\\:")),
                "--topic is missing completion for '{topic}'"
            );
        }
        assert!(
            !script.contains(":TOPIC:_default"),
            "--topic must not use _default"
        );
    }

    #[test]
    fn obj_graph_tier_has_value_completions() {
        let script = zsh_script();
        for tier in ["small", "medium", "large"] {
            // tiers appear in the TIER completions block
            assert!(
                script.contains(&format!("{tier}\\:")),
                "--obj-graph is missing completion for tier '{tier}'"
            );
        }
        assert!(
            !script.contains(":TIER:_default"),
            "--obj-graph must not use _default"
        );
    }

    #[test]
    fn size_arg_has_value_completions() {
        let script = zsh_script();
        for size in ["small", "default", "large", "max"] {
            assert!(
                script.contains(&format!("{size}\\:")),
                "--size is missing completion for '{size}'"
            );
        }
        assert!(
            !script.contains(":SIZE:_default"),
            "--size must not use _default"
        );
    }

    fn bash_script() -> String {
        let mut cmd = Cli::command();
        let mut buf = Vec::new();
        clap_complete::generate(Shell::Bash, &mut cmd, "hprof-analyzer", &mut buf);
        let raw = String::from_utf8(buf).unwrap();
        let cmd2 = Cli::command();
        let flags = classify_bash_flags(&cmd2);
        patch_bash_completions(&raw, &flags)
    }

    fn bash_compgen_lines(script: &str) -> Vec<String> {
        script
            .lines()
            .filter(|l| l.contains("compgen -f") || l.contains("grep -E"))
            .map(|l| l.trim().to_owned())
            .collect()
    }

    #[test]
    fn bash_hprof_flags_use_extension_filter() {
        let script = bash_script();
        // Verify the script contains extension-filtered completion for hprof files.
        let has_filter = script
            .lines()
            .any(|l| l.contains("grep -E") && l.contains("hprof"));
        assert!(
            has_filter,
            "bash completions must contain hprof extension filter (grep -E line)"
        );
    }

    #[test]
    fn bash_unfiltered_flags_stay_unfiltered() {
        let script = bash_script();
        // --collection-config, --query-file, --bundle-path, --mat-binary, --port
        // have no hprof/json hint in their help text — they should NOT be filtered.
        // At least one unfiltered compgen -f must remain.
        let unfiltered = bash_compgen_lines(&script)
            .into_iter()
            .filter(|l| {
                // An unfiltered line uses bare compgen -f, not our grep wrapper
                l.contains("compgen -f") && !l.contains("grep -E")
            })
            .count();
        assert!(
            unfiltered > 0,
            "expected some unfiltered compgen -f lines to remain for output/config args"
        );
    }

    #[test]
    fn bash_script_defines_completion_function() {
        let script = bash_script();
        assert!(
            script.contains("_hprof__analyzer()"),
            "bash completion script must define the _hprof__analyzer function"
        );
        assert!(
            script.contains("complete -F _hprof__analyzer"),
            "bash completion script must register the completion function"
        );
    }
}

/// The panic hook prints location, message, thread, a forced backtrace and the
/// "analyzer bug" note — even with `RUST_BACKTRACE=0`. The hook writes to
/// stderr, so the parent test re-executes this test binary and reads it.
#[cfg(test)]
mod panic_hook_tests {
    use super::*;

    const CHILD_ENV: &str = "HPA_PANIC_HOOK_CHILD";

    /// Child half: only does anything when re-executed by the parent test.
    #[test]
    fn panic_hook_child_panics() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        install_panic_hook();
        panic!("synthetic-hook-test-message");
    }

    #[test]
    fn panic_hook_prints_location_message_backtrace_and_bug_note() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "panic_hook_tests::panic_hook_child_panics",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .env("RUST_BACKTRACE", "0")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "child should fail:\n{err}");
        assert!(err.contains("hprof-analyzer"), "{err}");
        assert!(err.contains("internal error"), "{err}");
        assert!(
            err.contains("panicked at src/main.rs:"),
            "no panic location:\n{err}"
        );
        assert!(err.contains("synthetic-hook-test-message"), "{err}");
        assert!(err.contains("thread '"), "no thread name:\n{err}");
        assert!(err.contains("stack backtrace:"), "{err}");
        // Forced backtrace: real frames even though RUST_BACKTRACE=0.
        assert!(
            err.contains("panic_hook_child_panics"),
            "backtrace has no frames from the panicking function:\n{err}"
        );
        assert!(
            err.contains(
                "This is a bug in hprof-analyzer, not necessarily a problem with the heap dump."
            ),
            "{err}"
        );
    }
}
