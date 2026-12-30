//! Expectation-free OQL oracles over generated queries (layer 2 of
//! `bug-hunt/adversarial/REGIMEN.md`; see `docs/OQL-TESTING.md`).
//!
//! For each spec dump a deterministic generator builds ~1k queries; every query runs
//! under the five strategies (scan, cached, batched/escalated, scan --all, cached
//! --all; many `--query` flags per process) and a family of oracles judges the
//! results: strategy differential, ternary-logic partitioning, NoREC, aggregate
//! decomposition, pagination, set algebra, predicate algebra, windows, projection /
//! subquery / CTE / join rewrites, paths, reachability, text, batch invariance,
//! shuffled heap order, and absolute ground truth computed from the JSON spec.
//!
//! KNOWN BUGS are baselined in `tests/fixtures/oql_oracles_known.txt`
//! (`<spec>::<oracle>::<query>` per line): the test passes on known failures and
//! FAILS when a new failure appears or an allowlisted line starts passing.
//! Regenerate the list with `ORACLE_REGEN=1 cargo test --test oql_oracles -- --nocapture`
//! (prints `ALLOW|<key>` lines); `ORACLE_SCALE=n` multiplies the query volume.

use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/oracle_checks.rs"]
mod oracle_checks;
#[allow(dead_code)]
#[path = "common/oracle_model.rs"]
mod oracle_model;
#[allow(dead_code)]
#[path = "common/oracle_run.rs"]
mod oracle_run;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

use oracle_model::Model;
use oracle_run::*;

const ALLOW: &str = "oql_oracles_known.txt";

fn spec_items() -> Value {
    let j: Value = serde_json::from_str(include_str!("fixtures/oql_cases/items.json")).unwrap();
    j["spec"].clone()
}
fn spec_reach() -> Value {
    let j: Value =
        serde_json::from_str(include_str!("fixtures/oql_cases/reachability.json")).unwrap();
    j["spec"].clone()
}
fn spec_rich() -> Value {
    serde_json::from_str(include_str!("fixtures/oql_oracles/rich.json")).unwrap()
}
fn spec_rich8() -> Value {
    let mut v = spec_rich();
    v["jdk8"] = Value::Bool(true);
    v
}

fn scale() -> usize {
    std::env::var("ORACLE_SCALE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1)
}

fn outs_same(a: &Out, b: &Out, ordered: bool) -> bool {
    if a.is_rejected() && b.is_rejected() {
        return true;
    }
    match (a, b) {
        (Out::Rows(x), Out::Rows(y)) if x.error.is_none() && y.error.is_none() => {
            x.columns == y.columns && rows_eq(&x.rows, &y.rows, ordered)
        }
        _ => false,
    }
}

fn has_obj_ref(o: &Out) -> bool {
    matches!(o, Out::Rows(t) if t.rows.iter().any(|r| r.iter().any(|c| c.contains('@'))))
}

#[derive(Default)]
struct Stat {
    pass: usize,
    skip: usize,
    fail: usize,
}

fn run_spec(name: &str, spec: &Value, seed: u64) {
    let t0 = Instant::now();
    let model = Model::from_spec(spec);
    let reg = oracle_checks::build(&model, seed, scale());
    let qs: Vec<String> = reg.ordered.keys().cloned().collect();
    let dumps = Dumps::new(spec);
    let mut rep = Report::new();

    // ---- strategy runs
    let rr = run_all(&dumps, &qs, 80, &[0, 1, 2, 3, 4]);
    let t_run = t0.elapsed();
    for (q, why) in &rr.interactions {
        rep.fail(
            name,
            "batch_interaction",
            q,
            format!(
                "a batch process failed ({why}) but every query passes when the batch is split"
            ),
        );
    }

    // ---- oracle: strategy differential (+ crash detection)
    let unreachable = model.has_unreachable();
    let groups: Vec<Vec<usize>> = if unreachable {
        vec![vec![0, 1, 2], vec![3, 4]]
    } else {
        vec![vec![0, 1, 2, 3, 4]]
    };
    let mut rejected = 0;
    let mut diff_fail = Vec::new();
    for q in &qs {
        let outs = &rr.res[q];
        let ordered = reg.ordered[q];
        if outs[0].is_rejected() && outs[3].is_rejected() {
            rejected += 1;
        }
        let crash = outs.iter().position(|o| matches!(o, Out::Crash(_)));
        let mut bad = crash.is_some();
        for g in &groups {
            for &s in &g[1..] {
                if !outs_same(&outs[g[0]], &outs[s], ordered) {
                    bad = true;
                }
            }
        }
        if bad {
            diff_fail.push(q.clone());
        }
    }
    // why queries are rejected (most frequent reasons, with one example)
    let mut reasons: HashMap<String, (usize, String)> = HashMap::new();
    for q in &qs {
        let why = match &rr.res[q][0] {
            Out::Rejected(m) => m.clone(),
            Out::Rows(t) if t.error.is_some() => {
                format!("soft error: {}", t.error.clone().unwrap())
            }
            _ => continue,
        };
        let key: String = why.chars().take(110).collect();
        let e = reasons.entry(key).or_insert((0, q.clone()));
        e.0 += 1;
    }
    let mut rv: Vec<_> = reasons.into_iter().collect();
    rv.sort_by_key(|x| std::cmp::Reverse(x.1.0));
    for (why, (n, ex)) in rv.iter().take(8) {
        eprintln!("[{name}] rejected x{n}: {why}\n[{name}]     e.g. {ex}");
    }
    let mut verified = 0;
    for q in &diff_fail {
        let outs = &rr.res[q];
        let mut d = String::new();
        for (i, o) in outs.iter().enumerate() {
            d.push_str(&format!("\n    {:>10}: {}", STRAT_NAMES[i], show_out(o)));
        }
        if verified < 12 {
            verified += 1;
            d.push_str("\n    -- the same query run ALONE (batch of one):");
            for s in 0..5 {
                d.push_str(&format!(
                    "\n    {:>10}: {}",
                    STRAT_NAMES[s],
                    show_out(&run_single(&dumps, s, q))
                ));
            }
        }
        rep.fail(name, "diff", q, d);
    }

    // ---- named oracles
    let env = Env {
        res: &rr.res,
        has_unreachable: unreachable,
    };
    let mut stats: BTreeMap<&'static str, Stat> = BTreeMap::new();
    for c in &reg.checks {
        let st = stats.entry(c.oracle).or_default();
        match catch_unwind(AssertUnwindSafe(|| (c.f)(&env))) {
            Ok(Ok(())) => st.pass += 1,
            Ok(Err(Stop::Skip)) => st.skip += 1,
            Ok(Err(Stop::Fail(m))) => {
                st.fail += 1;
                let mut d = m;
                for q in c.queries.iter().take(3) {
                    d.push_str(&format!("\n    query: {q}"));
                }
                rep.fail(name, c.oracle, &c.key, d);
            }
            Err(_) => {
                st.fail += 1;
                rep.fail(
                    name,
                    c.oracle,
                    &c.key,
                    "the oracle itself panicked on this result shape".into(),
                );
            }
        }
    }

    // ---- oracle: batch invariance (other batch composition / order / retained-size mates)
    let mates = [
        "SELECT i.price AS k, @retainedHeapSize AS r FROM app.Item i ORDER BY i.price",
        "SELECT COUNT(*) AS n, SUM(@retainedHeapSize) AS r FROM app.Item i",
        SIBLING,
    ];
    let mut order: Vec<String> = qs.iter().rev().cloned().collect();
    for (n, pos) in (0..order.len()).step_by(23).enumerate() {
        order.insert(
            (pos + n).min(order.len()),
            mates[n % mates.len()].to_string(),
        );
    }
    let r2 = run_all(&dumps, &order, 29, &[0]);
    let mut inv_checked = 0;
    for q in &qs {
        inv_checked += 1;
        if !outs_same(&rr.res[q][0], &r2.res[q][0], reg.ordered[q]) {
            rep.fail(
                name,
                "batch_inv",
                q,
                format!(
                    "result differs with other batch mates:\n    original batch: {}\n    shuffled batch: {}",
                    show_out(&rr.res[q][0]),
                    show_out(&r2.res[q][0])
                ),
            );
        }
    }
    let step = (qs.len() / 25).max(1);
    for q in qs.iter().step_by(step) {
        let alone = run_single(&dumps, 0, q);
        if !outs_same(&rr.res[q][0], &alone, reg.ordered[q]) {
            rep.fail(
                name,
                "batch_inv",
                q,
                format!(
                    "batched result differs from the same query alone:\n    batch: {}\n    alone: {}",
                    show_out(&rr.res[q][0]),
                    show_out(&alone)
                ),
            );
        }
    }

    // ---- oracle: heap order independence (shuffled dump, scan strategy)
    let shuffled = Dumps::shuffled(spec, 7);
    let sq: Vec<String> = qs
        .iter()
        .filter(|q| {
            // @objectId / object refs depend on heap order; @retainedHeapSize needs a retained-size batch mate
            !q.contains("@object")
                && !q.contains("@retainedHeapSize")
                && !has_obj_ref(&rr.res[*q][0])
        })
        .cloned()
        .collect();
    let r3 = run_all(&shuffled, &sq, 80, &[0]);
    for q in &sq {
        if !outs_same(&rr.res[q][0], &r3.res[q][0], reg.ordered[q]) {
            rep.fail(
                name,
                "shuffle_det",
                q,
                format!(
                    "result depends on heap object order:\n    original: {}\n    shuffled: {}",
                    show_out(&rr.res[q][0]),
                    show_out(&r3.res[q][0])
                ),
            );
        }
    }

    // ---- report
    eprintln!(
        "[{name}] {} unique queries ({} rejected cleanly under scan and scan-all), {} checks, {} batch-invariance comparisons, {} shuffled-heap comparisons; run {:.1}s, total {:.1}s",
        qs.len(),
        rejected,
        reg.checks.len(),
        inv_checked,
        sq.len(),
        t_run.as_secs_f64(),
        t0.elapsed().as_secs_f64()
    );
    eprintln!("[{name}]   {:<22} pass skip fail", "oracle");
    eprintln!(
        "[{name}]   {:<22} {:>4} {:>4} {:>4}",
        "diff (5 strategies)",
        qs.len().saturating_sub(diff_fail.len() + rejected),
        rejected,
        diff_fail.len()
    );
    for (o, s) in &stats {
        eprintln!(
            "[{name}]   {:<22} {:>4} {:>4} {:>4}",
            o, s.pass, s.skip, s.fail
        );
    }
    let mut by_oracle: HashMap<String, usize> = HashMap::new();
    for k in rep.failures.keys() {
        *by_oracle
            .entry(k.split("::").nth(1).unwrap_or("?").to_string())
            .or_default() += 1;
    }
    let mut v: Vec<_> = by_oracle.into_iter().collect();
    v.sort();
    eprintln!("[{name}] failing keys per oracle: {v:?}");
    finish(ALLOW, name, &rep);
}

#[test]
fn oracles_items() {
    run_spec("items", &spec_items(), 11);
}

#[test]
fn oracles_reachability() {
    run_spec("reachability", &spec_reach(), 12);
}

#[test]
fn oracles_rich() {
    run_spec("rich", &spec_rich(), 13);
}

#[test]
fn oracles_rich_jdk8() {
    run_spec("rich8", &spec_rich8(), 14);
}

// ====================================================================================
// Extra strategies: gzip dump, MCP `query` tool over stdio JSON-RPC, `heap report --query`.
// A fixed list of representative queries; each must agree with the plain `scan` result.
// ====================================================================================

const REPRESENTATIVE: &[&str] = &[
    "SELECT COUNT(*) AS n FROM app.Item i",
    "SELECT i.price AS k, i.qty AS q, toString(i.name) AS n FROM app.Item i ORDER BY k",
    "SELECT i.price AS k FROM app.Item i WHERE i.qty > 5 AND i.next IS NOT NULL ORDER BY k",
    "SELECT i.qty AS q, COUNT(*) AS c, SUM(i.price) AS s FROM app.Item i GROUP BY i.qty ORDER BY q",
    "SELECT i.qty AS q, COUNT(*) AS c FROM app.Item i GROUP BY i.qty HAVING COUNT(*) > 1 ORDER BY q",
    "SELECT DISTINCT toString(i.name) AS n FROM app.Item i ORDER BY n",
    "SELECT i.price AS k, i.next.qty AS nq, i.next.next.price AS p2 FROM app.Item i ORDER BY k",
    "SELECT i.price AS k, ROW_NUMBER() OVER (ORDER BY i.qty, i.price) AS rn, RANK() OVER (ORDER BY i.qty) AS rk FROM app.Item i ORDER BY i.price",
    "SELECT i.price AS k, LAG(i.qty) OVER (PARTITION BY i.qty ORDER BY i.price) AS lg FROM app.Item i ORDER BY i.price",
    "SELECT i.price AS k FROM app.Item i ORDER BY i.qty DESC, i.price LIMIT 4 OFFSET 2",
    "SELECT i.qty AS a FROM app.Item i WHERE i.qty > 5 UNION SELECT i.qty AS a FROM app.Item i WHERE i.qty < 5",
    "SELECT i.qty AS a FROM app.Item i WHERE i.qty > 5 INTERSECT SELECT i.qty AS a FROM app.Item i WHERE i.price > 50",
    "SELECT i.qty AS a FROM app.Item i EXCEPT SELECT i.qty AS a FROM app.Item i WHERE i.price > 50",
    "SELECT i.qty AS a FROM app.Item i WHERE i.qty > 5 UNION ALL SELECT i.qty AS a FROM app.Item i WHERE i.qty < 5",
    "WITH c AS (SELECT * FROM app.Item i WHERE i.qty > 5) SELECT x.price AS k FROM c x ORDER BY k",
    "SELECT t.price AS k FROM (SELECT * FROM app.Item i WHERE i.qty > 5) t ORDER BY k",
    "SELECT COUNT(*) AS n FROM app.Item i WHERE EXISTS (SELECT * FROM app.Item j WHERE j.qty > 50)",
    "SELECT i.price AS k, t.l AS l FROM app.Item i JOIN (VALUES (10, \"ten\"), (5, \"five\")) AS t(n, l) ON i.qty = t.n ORDER BY k",
    "SELECT i.price AS k, t.l AS l FROM app.Item i LEFT JOIN (VALUES (10, \"ten\")) AS t(n, l) ON i.qty = t.n ORDER BY k",
    "SELECT CASE WHEN i.qty > 5 THEN 1 ELSE 0 END AS c, COALESCE(i.next.qty, 99) AS d, NULLIF(i.qty, 10) AS e FROM app.Item i ORDER BY i.price",
    "SELECT i.price AS k, @usedHeapSize AS u, i.qty AS q FROM app.Item i ORDER BY k",
    "SELECT toString(i.name) AS n, length(toString(i.name)) AS l, upper(toString(i.name)) AS u FROM app.Item i ORDER BY i.price",
    "SELECT COUNT(*) FILTER (WHERE i.qty > 5) AS a, COUNT(DISTINCT i.qty) AS b, AVG(i.price) AS c FROM app.Item i",
    "SELECT i.price AS k FROM app.Item i WHERE toString(i.name) LIKE \"a%\" OR i.qty BETWEEN 1 AND 3 ORDER BY k",
    "SELECT i.price AS k FROM app.Item i WHERE i.qty IN (1, 2, 3) ORDER BY k",
    "SELECT COUNT(*) AS n FROM java.lang.String s",
    "SELECT toString(s) AS t FROM java.lang.String s ORDER BY t",
    "SELECT i.price AS k FROM app.Item i WHERE i.qty IN (SELECT j.qty FROM app.Item j WHERE j.price > 50) ORDER BY k",
    "SELECT i.price AS k FROM app.Item i WHERE @objectAddress IN (SELECT @objectAddress FROM app.Item j WHERE j.qty > 5) ORDER BY k",
    "SELECT SUM(i.qty) AS s, MIN(i.price) AS mn, MAX(i.next.price) AS mx FROM app.Item i",
    "SELECT i.price AS k FROM app.Item i WHERE NOT (i.qty > 5 OR i.next IS NULL) ORDER BY k",
];

fn json_cell(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => n
                .as_f64()
                .map(|f| f.to_string())
                .unwrap_or_else(|| n.to_string()),
        },
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Minimal MCP stdio client (newline-delimited JSON-RPC).
struct Mcp {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<String>,
    id: u64,
}

impl Mcp {
    fn start(dump: &std::path::Path) -> Result<Mcp, String> {
        use std::io::BufRead;
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
            .arg("mcp")
            .arg("--dump")
            .arg(dump)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn failed: {e}"))?;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut m = Mcp {
            child,
            stdin,
            rx,
            id: 0,
        };
        m.request(
            "initialize",
            serde_json::json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "oracles", "version": "0"}}),
        )?;
        m.send(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(m)
    }

    fn send(&mut self, v: &Value) -> Result<(), String> {
        use std::io::Write;
        writeln!(self.stdin, "{v}").map_err(|e| format!("write failed: {e}"))?;
        self.stdin.flush().map_err(|e| e.to_string())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let id = self.id;
        self.send(
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let line = self
                .rx
                .recv_timeout(left)
                .map_err(|_| format!("no response to {method} (server exited or timed out)"))?;
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v["id"] == serde_json::json!(id) {
                if let Some(e) = v.get("error") {
                    return Err(format!("JSON-RPC error: {e}"));
                }
                return Ok(v["result"].clone());
            }
        }
    }

    /// Run the `query` tool; `Ok(None)` when the tool reports an error (rejected).
    fn query(&mut self, oql: &str, all: bool) -> Result<Option<Vec<Vec<String>>>, String> {
        let r = self.request(
            "tools/call",
            serde_json::json!({"name": "query", "arguments": {"oql": oql, "all": all}}),
        )?;
        let text = r["content"][0]["text"].as_str().ok_or("no text content")?;
        let v: Value = serde_json::from_str(text)
            .map_err(|e| format!("tool result is not JSON ({e}): {text}"))?;
        if r["isError"].as_bool() == Some(true) || v["error"].is_string() {
            return Ok(None);
        }
        let rows = v["rows"]
            .as_array()
            .ok_or("no rows array")?
            .iter()
            .map(|row| {
                row.as_array()
                    .map(|c| c.iter().map(json_cell).collect())
                    .unwrap_or_default()
            })
            .collect();
        Ok(Some(rows))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Rows of the i-th `query --format json` style result in a parsed JSON array.
fn table_rows(r: &Value) -> Option<Vec<Vec<String>>> {
    if r["error"].is_string() {
        return None;
    }
    let cell = |c: &Value| match c["kind"].as_str() {
        Some("null") => "null".to_string(),
        Some("bool") => c["v"].as_bool().unwrap_or(false).to_string(),
        Some("int") => c["v"].as_i64().unwrap_or(0).to_string(),
        Some("float") => c["v"]
            .as_f64()
            .map(|f| f.to_string())
            .unwrap_or_else(|| c["v"].to_string()),
        Some("str") => c["v"].as_str().unwrap_or("").to_string(),
        _ => c.to_string(),
    };
    Some(
        r["rows"]
            .as_array()?
            .iter()
            .map(|row| {
                row.as_array()
                    .map(|cs| cs.iter().map(&cell).collect())
                    .unwrap_or_default()
            })
            .collect(),
    )
}

#[test]
fn extra_strategies_agree_with_scan() {
    use std::io::Write;
    let t0 = Instant::now();
    let spec = spec_rich();
    let dumps = Dumps::new(&spec);
    let qs: Vec<String> = REPRESENTATIVE.iter().map(|s| s.to_string()).collect();
    let rr = run_all(&dumps, &qs, 80, &[0, 3]);
    let mut rep = Report::new();
    // only queries the scan strategy accepts take part
    let ok: Vec<&String> = qs
        .iter()
        .filter(|q| rr.res[*q][0].table().is_some() && rr.res[*q][3].table().is_some())
        .collect();
    for q in &qs {
        if !ok.contains(&q) {
            rep.fail(
                "extra",
                "scan_rejects",
                q,
                format!(
                    "representative query is not accepted by scan: {}",
                    show_out(&rr.res[q][0])
                ),
            );
        }
    }
    let ordered = |q: &str| q.contains("ORDER BY");
    let mut compared = 0;
    let mut check = |rep: &mut Report,
                     oracle: &'static str,
                     q: &String,
                     all: bool,
                     got: Option<Vec<Vec<String>>>| {
        let want = rr.res[q][if all { 3 } else { 0 }].table().unwrap();
        compared += 1;
        match got {
            Some(rows) if rows_eq(&rows, &want.rows, ordered(q)) => {}
            other => rep.fail(
                "extra",
                oracle,
                q,
                format!(
                    "[{}] scan {} but {oracle} {}",
                    if all { "--all" } else { "default" },
                    show_table(want),
                    match other {
                        Some(r) => show_rows(&r),
                        None => "rejected / failed".into(),
                    }
                ),
            ),
        }
    };

    // ---- gzip-compressed copy of the dump
    let dir = tempfile::tempdir().unwrap();
    let gz = dir.path().join("dump.hprof.gz");
    {
        let mut e = flate2::write::GzEncoder::new(
            std::fs::File::create(&gz).unwrap(),
            flate2::Compression::fast(),
        );
        e.write_all(&std::fs::read(&dumps.plain).unwrap()).unwrap();
        e.finish().unwrap();
    }
    let okq: Vec<String> = ok.iter().map(|s| s.to_string()).collect();
    for all in [false, true] {
        let outs = run_path(&gz, all, &okq);
        for (q, o) in okq.iter().zip(outs) {
            check(&mut rep, "gzip", q, all, o.table().map(|t| t.rows.clone()));
        }
    }

    // ---- MCP `query` tool (plain dump = scan path, cached dump = warm path)
    for (label, path) in [("mcp_plain", &dumps.plain), ("mcp_cached", &dumps.cached)] {
        let oracle: &'static str = if label == "mcp_plain" {
            "mcp_plain"
        } else {
            "mcp_cached"
        };
        match Mcp::start(path) {
            Err(e) => rep.fail(
                "extra",
                oracle,
                "<start>",
                format!("could not start/handshake the MCP server: {e}"),
            ),
            Ok(mut mcp) => {
                for all in [false, true] {
                    for q in &okq {
                        match mcp.query(q, all) {
                            Ok(rows) => check(&mut rep, oracle, q, all, rows),
                            Err(e) => {
                                rep.fail("extra", oracle, q, format!("MCP transport error: {e}"));
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- `heap report --query` (reachable-only, queries run after the report from the cache it wrote)
    let rp = dir.path().join("report.hprof");
    std::fs::copy(&dumps.plain, &rp).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"));
    cmd.args(["heap", "report"])
        .arg(&rp)
        .args(["--section", "overview", "--json"]);
    for q in &okq {
        cmd.args(["--query", q]);
    }
    let out = cmd.output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let docs: Vec<Value> = serde_json::Deserializer::from_str(&text)
        .into_iter::<Value>()
        .filter_map(Result::ok)
        .collect();
    match docs.iter().find(|d| d.as_array().map(|a| a.len() == okq.len()).unwrap_or(false)) {
        None => rep.notes.push(format!(
            "heap report --query: output not parseable as a result array (exit {:?}, {} JSON documents, stderr: {})",
            out.status.code(),
            docs.len(),
            String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("")
        )),
        Some(arr) => {
            for (q, r) in okq.iter().zip(arr.as_array().unwrap()) {
                check(&mut rep, "report_query", q, false, table_rows(r));
            }
        }
    }
    if rep.notes.is_empty() {
        eprintln!("[extra] heap report --query parsed");
    }
    eprintln!(
        "[extra] {} representative queries, {compared} comparisons (gzip, MCP plain/cached, report --query); notes: {:?}; {:.1}s",
        okq.len(),
        rep.notes,
        t0.elapsed().as_secs_f64()
    );
    finish(ALLOW, "extra", &rep);
}
