//! Oracle support, part 2: dump building, batched multi-strategy query execution,
//! the check registry / result environment, the baseline allowlist and reporting.
//! Used by `oql_oracles` and `oql_sqlite_diff`. The including crate must declare
//! `mod heap_builder; mod llm_dump; mod table_matcher; mod oracle_model;`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use serde_json::Value;

use crate::table_matcher::{Table, table_from_output_at};

pub const SIBLING: &str = "SELECT x.@retainedHeapSize FROM java.lang.String x LIMIT 1";

/// Strategy indices: 0 scan, 1 cached, 2 batched (escalated), 3 scan --all, 4 cached --all.
pub const STRAT_NAMES: [&str; 5] = ["scan", "cached", "batched", "scan-all", "cached-all"];

// ---------------------------------------------------------------- dumps

pub struct Dumps {
    _dir: tempfile::TempDir,
    pub plain: PathBuf,
    pub cached: PathBuf,
    pub gz: PathBuf,
}

impl Dumps {
    pub fn new(spec: &Value) -> Dumps {
        Self::from_built(crate::llm_dump::build_dump(spec).path(), true)
    }

    pub fn shuffled(spec: &Value, seed: u64) -> Dumps {
        Self::from_built(
            crate::llm_dump::build_dump_shuffled(spec, seed).path(),
            false,
        )
    }

    fn from_built(built: &Path, make_cache: bool) -> Dumps {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.hprof");
        let cached = dir.path().join("cached.hprof");
        let gz = dir.path().join("plain.hprof.gz");
        std::fs::copy(built, &plain).unwrap();
        std::fs::copy(built, &cached).unwrap();
        if make_cache {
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
        }
        Dumps {
            _dir: dir,
            plain,
            cached,
            gz,
        }
    }

    /// `(path, --all, with retained-size sibling)` of a strategy index.
    fn target(&self, s: usize) -> (&Path, bool, bool) {
        match s {
            0 => (&self.plain, false, false),
            1 => (&self.cached, false, false),
            2 => (&self.plain, false, true),
            3 => (&self.plain, true, false),
            _ => (&self.cached, true, false),
        }
    }
}

// ---------------------------------------------------------------- running

#[derive(Clone, Debug)]
pub enum Out {
    /// Ran; the table may still carry an inline `error`.
    Rows(Table),
    /// Rejected cleanly (parse / plan error, non-zero exit).
    Rejected(String),
    /// Panic ("internal error"), hang or malformed output.
    Crash(String),
}

impl Out {
    pub fn table(&self) -> Option<&Table> {
        match self {
            Out::Rows(t) if t.error.is_none() => Some(t),
            _ => None,
        }
    }
    pub fn is_rejected(&self) -> bool {
        matches!(self, Out::Rejected(_)) || matches!(self, Out::Rows(t) if t.error.is_some())
    }
}

struct ProcErr {
    crash: bool,
    msg: String,
}

fn kill(pid: u32) {
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
}

fn run_proc(path: &Path, all: bool, sibling: bool, qs: &[&str]) -> Result<Vec<Table>, ProcErr> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"));
    cmd.arg("query").arg(path);
    if all {
        cmd.arg("--all");
    }
    for q in qs {
        cmd.args(["--query", q]);
    }
    if sibling {
        cmd.args(["--query", SIBLING]);
    }
    cmd.args(["--format", "json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|e| ProcErr {
        crash: true,
        msg: format!("spawn failed: {e}"),
    })?;
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(Duration::from_secs(120)) {
        Ok(Ok(o)) => o,
        _ => {
            kill(pid);
            return Err(ProcErr {
                crash: true,
                msg: "timeout (>120 s)".into(),
            });
        }
    };
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if stderr.contains("internal error") || stderr.contains("This is a bug in hprof-analyzer") {
        return Err(ProcErr {
            crash: true,
            msg: format!(
                "CRASH: {}",
                stderr.lines().take(3).collect::<Vec<_>>().join(" | ")
            ),
        });
    }
    if !out.status.success() {
        return Err(ProcErr {
            crash: false,
            msg: stderr
                .lines()
                .map(str::trim)
                .find(|l| l.contains("rror"))
                .unwrap_or("non-zero exit")
                .chars()
                .take(300)
                .collect(),
        });
    }
    let want = qs.len() + sibling as usize;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match serde_json::from_str::<Value>(&stdout) {
        Ok(Value::Array(a)) if a.len() == want => {}
        Ok(_) => {
            return Err(ProcErr {
                crash: true,
                msg: format!("unexpected result count (wanted {want})"),
            });
        }
        Err(e) => {
            return Err(ProcErr {
                crash: true,
                msg: format!("bad JSON: {e}"),
            });
        }
    }
    Ok((0..qs.len())
        .map(|i| table_from_output_at(&out, qs[i], i, want))
        .collect())
}

/// Run `qs` in one process; on failure bisect to attribute it. A failure that
/// disappears when the batch is split is recorded in `inter` (a batch-interaction bug).
fn run_group(
    path: &Path,
    all: bool,
    sibling: bool,
    qs: &[&str],
    inter: &Mutex<Vec<(String, String)>>,
) -> Vec<Out> {
    match run_proc(path, all, sibling, qs) {
        Ok(ts) => ts.into_iter().map(Out::Rows).collect(),
        Err(e) => {
            if qs.len() == 1 {
                return vec![if e.crash {
                    Out::Crash(e.msg)
                } else {
                    Out::Rejected(e.msg)
                }];
            }
            let mid = qs.len() / 2;
            let mut a = run_group(path, all, sibling, &qs[..mid], inter);
            a.extend(run_group(path, all, sibling, &qs[mid..], inter));
            if e.crash && a.iter().all(|o| matches!(o, Out::Rows(_))) {
                inter.lock().unwrap().push((
                    qs[0].to_string(),
                    format!("{} queries together: {}", qs.len(), e.msg),
                ));
            }
            a
        }
    }
}

pub struct RunResult {
    pub res: HashMap<String, Vec<Out>>,
    pub interactions: Vec<(String, String)>,
}

/// Run every query under the strategies in `strats`, `batch` queries per process.
pub fn run_all(d: &Dumps, qs: &[String], batch: usize, strats: &[usize]) -> RunResult {
    let chunks: Vec<&[String]> = qs.chunks(batch).collect();
    let jobs: Vec<(usize, usize)> = strats
        .iter()
        .flat_map(|&s| (0..chunks.len()).map(move |c| (s, c)))
        .collect();
    let next = AtomicUsize::new(0);
    let done: Mutex<HashMap<(usize, usize), Vec<Out>>> = Mutex::new(HashMap::new());
    let inter = Mutex::new(Vec::new());
    let workers = jobs.len().clamp(1, 10);
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| {
                loop {
                    let j = next.fetch_add(1, Ordering::SeqCst);
                    if j >= jobs.len() {
                        break;
                    }
                    let (s, c) = jobs[j];
                    let (path, all, sib) = d.target(s);
                    let refs: Vec<&str> = chunks[c].iter().map(String::as_str).collect();
                    let outs = run_group(path, all, sib, &refs, &inter);
                    done.lock().unwrap().insert((s, c), outs);
                }
            });
        }
    });
    let done = done.into_inner().unwrap();
    let mut res: HashMap<String, Vec<Out>> = HashMap::new();
    for (qi, q) in qs.iter().enumerate() {
        let (c, off) = (qi / batch, qi % batch);
        let mut v = vec![Out::Rejected("not run".into()); 5];
        for &s in strats {
            v[s] = done[&(s, c)][off].clone();
        }
        res.insert(q.clone(), v);
    }
    RunResult {
        res,
        interactions: inter.into_inner().unwrap(),
    }
}

/// A batch of queries on an arbitrary dump file (e.g. a gzip copy), default or `--all`.
pub fn run_path(path: &Path, all: bool, qs: &[String]) -> Vec<Out> {
    let refs: Vec<&str> = qs.iter().map(String::as_str).collect();
    let inter = Mutex::new(Vec::new());
    run_group(path, all, false, &refs, &inter)
}

/// One query alone under one strategy (batch of one).
pub fn run_single(d: &Dumps, s: usize, q: &str) -> Out {
    let (path, all, sib) = d.target(s);
    let inter = Mutex::new(Vec::new());
    run_group(path, all, sib, &[q], &inter).remove(0)
}

// ---------------------------------------------------------------- environment & checks

pub enum Stop {
    Skip,
    Fail(String),
}
pub type CR = Result<(), Stop>;

pub fn fail<T>(msg: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Fail(msg.into()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Def,
    All,
}

pub struct Env<'a> {
    pub res: &'a HashMap<String, Vec<Out>>,
    pub has_unreachable: bool,
}

impl<'a> Env<'a> {
    /// Table of `q` in `mode` (scan / scan --all). Rejected queries skip the check.
    pub fn t(&self, mode: Mode, q: &str) -> Result<&'a Table, Stop> {
        let outs = self
            .res
            .get(q)
            .ok_or_else(|| Stop::Fail(format!("query not run: {q}")))?;
        let o = &outs[if mode == Mode::Def { 0 } else { 3 }];
        match o {
            Out::Rows(t) if t.error.is_none() => Ok(t),
            _ => Err(Stop::Skip),
        }
    }
    pub fn modes(&self) -> Vec<Mode> {
        if self.has_unreachable {
            vec![Mode::Def, Mode::All]
        } else {
            vec![Mode::Def]
        }
    }
}

pub struct Check {
    pub oracle: &'static str,
    pub key: String,
    pub queries: Vec<String>,
    pub f: Box<dyn Fn(&Env) -> CR>,
}

#[derive(Default)]
pub struct Reg {
    pub ordered: BTreeMap<String, bool>,
    pub checks: Vec<Check>,
}

impl Reg {
    /// Register a query; `ordered` = its row order is fully determined (total ORDER BY).
    pub fn q(&mut self, s: impl Into<String>, ordered: bool) -> String {
        let s = s.into();
        let e = self.ordered.entry(s.clone()).or_insert(ordered);
        *e = *e || ordered;
        s
    }
    pub fn add(
        &mut self,
        oracle: &'static str,
        key: &str,
        queries: Vec<String>,
        f: impl Fn(&Env) -> CR + 'static,
    ) {
        for q in &queries {
            self.ordered.entry(q.clone()).or_insert(false);
        }
        self.checks.push(Check {
            oracle,
            key: key.to_string(),
            queries,
            f: Box::new(f),
        });
    }
}

// ---------------------------------------------------------------- table helpers

pub fn cell_eq(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => (x - y).abs() <= 1e-9 * x.abs().max(y.abs()).max(1.0),
        _ => false,
    }
}

pub fn row_eq(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| cell_eq(x, y))
}

pub fn sorted(rows: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut v = rows.to_vec();
    v.sort();
    v
}

pub fn rows_eq(a: &[Vec<String>], b: &[Vec<String>], ordered: bool) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if ordered {
        a.iter().zip(b).all(|(x, y)| row_eq(x, y))
    } else {
        sorted(a)
            .iter()
            .zip(sorted(b).iter())
            .all(|(x, y)| row_eq(x, y))
    }
}

pub fn set_of(rows: &[Vec<String>]) -> BTreeSet<Vec<String>> {
    rows.iter().cloned().collect()
}

pub fn cell_i(s: &str) -> Result<Option<i64>, Stop> {
    if s == "null" {
        return Ok(None);
    }
    if let Ok(v) = s.parse::<i64>() {
        return Ok(Some(v));
    }
    match s.parse::<f64>() {
        Ok(f) if f.fract() == 0.0 && f.abs() < 9e15 => Ok(Some(f as i64)),
        _ => fail(format!("non-integer cell `{s}`")),
    }
}

pub fn col_i(t: &Table, c: usize) -> Result<Vec<Option<i64>>, Stop> {
    t.rows
        .iter()
        .map(|r| match r.get(c) {
            Some(x) => cell_i(x),
            None => fail(format!("missing column {c} in {:?}", t.columns)),
        })
        .collect()
}

pub fn one_i(t: &Table) -> Result<Option<i64>, Stop> {
    if t.rows.len() != 1 || t.rows[0].is_empty() {
        return fail(format!(
            "expected one row, got {} rows {:?}",
            t.rows.len(),
            t.rows
        ));
    }
    cell_i(&t.rows[0][0])
}

pub fn si(v: Option<i64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "null".into())
}

pub fn show_rows(rows: &[Vec<String>]) -> String {
    let mut s = String::new();
    for r in rows.iter().take(12) {
        s.push_str(&format!("{r:?} "));
    }
    if rows.len() > 12 {
        s.push_str(&format!("... ({} rows)", rows.len()));
    }
    s
}

pub fn show_table(t: &Table) -> String {
    format!(
        "cols={:?} rows[{}]= {}",
        t.columns,
        t.rows.len(),
        show_rows(&t.rows)
    )
}

pub fn show_out(o: &Out) -> String {
    match o {
        Out::Rows(t) => match &t.error {
            Some(e) => format!("soft error: {e}"),
            None => show_table(t),
        },
        Out::Rejected(m) => format!("rejected: {m}"),
        Out::Crash(m) => format!("CRASH: {m}"),
    }
}

/// Compare `got` against `want` rows (display strings). `Err` carries a message.
pub fn expect_rows(got: &Table, want: &[Vec<String>], ordered: bool, what: &str) -> CR {
    if rows_eq(&got.rows, want, ordered) {
        Ok(())
    } else {
        fail(format!(
            "{what}: expected {} rows {} but got {} rows {}",
            want.len(),
            show_rows(&if ordered { want.to_vec() } else { sorted(want) }),
            got.rows.len(),
            show_rows(&if ordered {
                got.rows.clone()
            } else {
                sorted(&got.rows)
            }),
        ))
    }
}

pub fn expect_eq<T: PartialEq + std::fmt::Debug>(a: T, b: T, what: &str) -> CR {
    if a == b {
        Ok(())
    } else {
        fail(format!("{what}: {a:?} != {b:?}"))
    }
}

/// Order-insensitive comparison of two result tables (first `cols` columns when given).
pub fn same_rows(a: &Table, b: &Table, ordered: bool, what: &str) -> CR {
    if rows_eq(&a.rows, &b.rows, ordered) {
        Ok(())
    } else {
        fail(format!("{what}: {} vs {}", show_table(a), show_table(b)))
    }
}

// ---------------------------------------------------------------- allowlist

pub fn allowlist_path(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(file)
}

pub fn load_allowlist(file: &str, prefix: &str) -> BTreeSet<String> {
    let text = std::fs::read_to_string(allowlist_path(file)).unwrap_or_default();
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| l.starts_with(prefix))
        .map(String::from)
        .collect()
}

pub struct Report {
    pub failures: BTreeMap<String, String>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn new() -> Report {
        Report {
            failures: BTreeMap::new(),
            notes: Vec::new(),
        }
    }
    pub fn fail(&mut self, spec: &str, oracle: &str, query: &str, detail: String) {
        let key = format!("{spec}::{oracle}::{query}");
        self.failures
            .entry(key)
            .and_modify(|d| {
                if d.len() < 4000 {
                    d.push_str("\n  ALSO: ");
                    d.push_str(&detail);
                }
            })
            .or_insert(detail);
    }
}

/// Compare the failures with the baseline allowlist file and assert. With
/// `ORACLE_REGEN=1` print the current failures as `ALLOW|<key>` lines instead.
pub fn finish(file: &str, spec: &str, rep: &Report) {
    let prefix = format!("{spec}::");
    let allow = load_allowlist(file, &prefix);
    if std::env::var_os("ORACLE_REGEN").is_some() {
        for (k, d) in &rep.failures {
            println!("ALLOW|{k}");
            println!(
                "DETAIL|{k} => {}",
                d.replace('\n', " ").chars().take(900).collect::<String>()
            );
        }
        for n in &rep.notes {
            println!("NOTE|{n}");
        }
        return;
    }
    let new: Vec<&String> = rep
        .failures
        .keys()
        .filter(|k| !allow.contains(*k))
        .collect();
    let stale: Vec<&String> = allow
        .iter()
        .filter(|k| !rep.failures.contains_key(*k))
        .collect();
    eprintln!(
        "[{spec}] {} failing keys, {} allowlisted, {} new, {} now passing",
        rep.failures.len(),
        allow.len(),
        new.len(),
        stale.len()
    );
    let mut msg = String::new();
    if !new.is_empty() {
        msg.push_str(&format!("{} NEW failure(s) (not in {file}):\n", new.len()));
        for k in new.iter().take(80) {
            msg.push_str(&format!(
                "--- {k}\n  {}\n",
                rep.failures[*k].replace('\n', "\n  ")
            ));
        }
        if new.len() > 80 {
            msg.push_str(&format!("... and {} more\n", new.len() - 80));
        }
    }
    if !stale.is_empty() {
        msg.push_str(&format!(
            "{} allowlisted line(s) now PASS (or are skipped) - remove them from {file}:\n",
            stale.len()
        ));
        for k in stale.iter().take(80) {
            msg.push_str(&format!("  {k}\n"));
        }
    }
    assert!(msg.is_empty(), "\n{msg}");
}
