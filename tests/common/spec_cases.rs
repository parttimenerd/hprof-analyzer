//! JSON-driven OQL regression cases that run under every execution strategy.
//!
//! A case file (`tests/fixtures/oql_cases/*.json`) holds a dump spec (the format of
//! `tests/fixtures/llm/datasets.json`, built by `llm_dump::build_dump`) and a list
//! of queries with hand-computed expected rows:
//!
//! ```json
//! { "name": "items",
//!   "spec": { "classes": [...], "objects": [...] },     // or "dataset": "ds4"
//!   "cases": [
//!     { "id": "count", "query": "SELECT COUNT(*) AS n FROM app.Item i", "rows": [["4"]] },
//!     { "id": "grp",   "query": "...", "rows": [["1","a"],["2","b"]], "unordered": true },
//!     { "id": "err",   "query": "SELECT i.q FROM app.Item", "error": "unknown alias" },
//!     { "id": "bug",   "query": "...", "rows": [["*", "7"]], "xfail": "why it fails today" },
//!     { "id": "lim",   "query": "... LIMIT 2", "rows": [["1"],["2"]], "truncated": true }
//!   ] }
//! ```
//! Cells are the display strings of `table_matcher` (`null`, ints, floats, text);
//! `"*"` matches any value. Every object in a spec is reachable, so the default and
//! `--all` runs must agree unless the spec has `"unreachable": true` objects, in which
//! case `rows_all` gives the expected rows of the `--all` strategies. Each query runs under all five [`Strategy`]s and every
//! one must produce the expected rows. `xfail` marks a known bug: it is reported,
//! and the run FAILS when an xfail case starts passing (remove the marker then).
//!
//! The including test crate must declare `mod heap_builder; mod llm_dump;
//! mod table_matcher;` (see `tests/oql_spec_cases.rs`).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::table_matcher::{Table, table_from_output_at};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    /// Plain dump, no cache: the scan pipeline.
    Scan,
    /// Dump with a query-ready cache (`heap load --cache`): the warm path.
    Cached,
    /// Scan, batched with a retained-size query: forces the escalated pipeline.
    Batched,
    /// Scan including unreachable objects.
    ScanAll,
    /// Cached path including unreachable objects.
    CachedAll,
}

pub const STRATEGIES: [Strategy; 5] = [
    Strategy::Scan,
    Strategy::Cached,
    Strategy::Batched,
    Strategy::ScanAll,
    Strategy::CachedAll,
];

const SIBLING: &str = "SELECT x.@retainedHeapSize FROM java.lang.String x LIMIT 1";

/// One spec built into a plain dump and a copy with a query-ready cache.
pub struct SpecDump {
    _dir: tempfile::TempDir,
    plain: PathBuf,
    cached: PathBuf,
}

impl SpecDump {
    pub fn from_spec(spec: &Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let built = crate::llm_dump::build_dump(spec);
        let plain = dir.path().join("plain.hprof");
        let cached = dir.path().join("cached.hprof");
        std::fs::copy(built.path(), &plain).unwrap();
        std::fs::copy(built.path(), &cached).unwrap();
        // Debug aid: SPEC_DUMP_KEEP=<dir> keeps a copy of every spec dump there
        // (`<pid>-<n>.hprof`) so a failing case can be rerun by hand.
        if let Some(dir) = std::env::var_os("SPEC_DUMP_KEEP") {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "{}-{}.hprof",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            );
            let _ = std::fs::copy(built.path(), Path::new(&dir).join(name));
        }
        let out = Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
            .args(["heap", "load", "--cache"])
            .arg(&cached)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "heap load --cache failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        SpecDump {
            _dir: dir,
            plain,
            cached,
        }
    }

    /// Run `oql` under `strategy`. `Err` is a hard failure (rejected / crash).
    pub fn run(&self, strategy: Strategy, oql: &str) -> Result<Table, String> {
        let (path, all, batched): (&Path, bool, bool) = match strategy {
            Strategy::Scan => (&self.plain, false, false),
            Strategy::Cached => (&self.cached, false, false),
            Strategy::Batched => (&self.plain, false, true),
            Strategy::ScanAll => (&self.plain, true, false),
            Strategy::CachedAll => (&self.cached, true, false),
        };
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"));
        cmd.arg("query").arg(path);
        if all {
            cmd.arg("--all");
        }
        if batched {
            cmd.args(["--query", oql, "--query", SIBLING]);
        } else {
            cmd.args(["--query", oql]);
        }
        let out = cmd.args(["--format", "json"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("internal error") || stderr.contains("This is a bug in hprof-analyzer") {
            return Err(format!(
                "CRASH: {}",
                stderr.lines().take(3).collect::<Vec<_>>().join(" | ")
            ));
        }
        if !out.status.success() {
            // A parse error prints its message on the lines after the
            // `OQL parse error in ..:` header: keep them all.
            let msg = stderr.lines().take(12).collect::<Vec<_>>().join(" | ");
            return Err(format!(
                "rejected: {}",
                if msg.contains("rror") {
                    msg.as_str()
                } else {
                    "non-zero exit"
                }
            ));
        }
        let n = if batched { 2 } else { 1 };
        Ok(table_from_output_at(&out, oql, 0, n))
    }
}

pub struct Case {
    pub id: String,
    pub query: String,
    pub rows: Option<Vec<Vec<String>>>,
    /// Expected rows for the `--all` strategies when they differ from `rows`
    /// (specs with `"unreachable": true` objects).
    pub rows_all: Option<Vec<Vec<String>>>,
    pub error: Option<String>,
    pub unordered: bool,
    pub xfail: Option<String>,
    /// Expected `truncated` flag of the result (checked under every strategy
    /// when given): true when a LIMIT cut rows off.
    pub truncated: Option<bool>,
}

pub struct CaseFile {
    pub name: String,
    pub spec: Value,
    pub cases: Vec<Case>,
}

pub fn load_case_files(dir: &Path, datasets: &[Value]) -> Vec<CaseFile> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|p| {
            let j: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap())
                .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            let spec = match j["dataset"].as_str() {
                Some(d) => datasets
                    .iter()
                    .find(|x| x["name"] == d)
                    .unwrap_or_else(|| panic!("{}: no dataset {d}", p.display()))
                    .clone(),
                None => j["spec"].clone(),
            };
            let cases = j["cases"]
                .as_array()
                .unwrap_or_else(|| panic!("{}: no cases", p.display()))
                .iter()
                .map(|c| Case {
                    id: c["id"].as_str().unwrap().to_string(),
                    query: c["query"].as_str().unwrap().to_string(),
                    rows: parse_rows(&c["rows"]),
                    rows_all: parse_rows(&c["rows_all"]),
                    error: c["error"].as_str().map(str::to_string),
                    unordered: c["unordered"].as_bool().unwrap_or(false),
                    xfail: c["xfail"].as_str().map(str::to_string),
                    truncated: c["truncated"].as_bool(),
                })
                .collect();
            CaseFile {
                name: j["name"].as_str().unwrap_or("?").to_string(),
                spec,
                cases,
            }
        })
        .collect()
}

fn parse_rows(v: &Value) -> Option<Vec<Vec<String>>> {
    v.as_array().map(|rs| {
        rs.iter()
            .map(|r| {
                r.as_array()
                    .unwrap()
                    .iter()
                    .map(|c| match c {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .collect()
    })
}

fn rows_match(expected: &[Vec<String>], got: &[Vec<String>], unordered: bool) -> bool {
    let cell = |e: &str, g: &str| e == "*" || e == g;
    let row = |e: &Vec<String>, g: &Vec<String>| {
        e.len() == g.len() && e.iter().zip(g).all(|(a, b)| cell(a, b))
    };
    if expected.len() != got.len() {
        return false;
    }
    if !unordered {
        return expected.iter().zip(got).all(|(e, g)| row(e, g));
    }
    let mut used = vec![false; got.len()];
    expected.iter().all(
        |e| match (0..got.len()).find(|&i| !used[i] && row(e, &got[i])) {
            Some(i) => {
                used[i] = true;
                true
            }
            None => false,
        },
    )
}

/// Check one case under every strategy; returns one message per failing strategy.
pub fn check_case(dump: &SpecDump, case: &Case) -> Vec<String> {
    let mut bad = Vec::new();
    for s in STRATEGIES {
        let r = dump.run(s, &case.query);
        let problem = match (&case.error, &case.rows, r) {
            (Some(want), _, Ok(t)) => match &t.error {
                Some(e) if e.contains(want.as_str()) => None,
                other => Some(format!(
                    "expected error `{want}`, got rows {:?} / error {other:?}",
                    t.rows
                )),
            },
            (Some(want), _, Err(e)) => {
                (!e.contains(want.as_str())).then(|| format!("expected error `{want}`, got `{e}`"))
            }
            (None, _, Err(e)) => Some(e),
            (None, Some(rows), Ok(t)) => match &t.error {
                Some(e) => Some(format!("query error: {e}")),
                None => {
                    let want = match (s, &case.rows_all) {
                        (Strategy::ScanAll | Strategy::CachedAll, Some(r)) => r,
                        _ => rows,
                    };
                    if !rows_match(want, &t.rows, case.unordered) {
                        Some(format!("expected {want:?}, got {:?}", t.rows))
                    } else {
                        case.truncated.and_then(|w| {
                            (t.truncated != w)
                                .then(|| format!("expected truncated={w}, got {}", t.truncated))
                        })
                    }
                }
            },
            (None, None, Ok(_)) => Some("case has neither rows nor error".to_string()),
        };
        if let Some(p) = problem {
            bad.push(format!("[{s:?}] {p}"));
        }
    }
    bad
}
