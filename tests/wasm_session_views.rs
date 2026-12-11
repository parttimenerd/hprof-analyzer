//! Every built-in OQL view, and the queries users have reported, must work in
//! the WASM shell's session — the browser OQL shell at the GitHub Pages site.
//!
//! The WASM crate runs queries through `query::run::run_session_query` with a
//! `ReplCache` built from an in-memory dump (`HprofSource::Bytes`) and, after
//! the full analysis, the cached retained sizes. This test drives exactly that
//! path natively and compares each result with the CLI's full query path
//! (`run_oql_escalated`, what `hprof-analyzer query` and MCP use), so a view
//! that errors, comes back empty, or differs in the browser fails here.

use hprof_analyzer::named_queries::NAMED_QUERIES;
use hprof_analyzer::query::model::QueryResult;
use hprof_analyzer::query::{optimize, parse, plan, run};
use hprof_analyzer::{AnalyzeOptions, HprofSource};

const FIXTURE: &str = "tests/fixtures/dump_4_philosophers.hprof";

/// User-reported shell queries (beyond the named views).
const EXTRA: &[(&str, &str)] = &[
    (
        "thread-names",
        "SELECT @objectId AS idx, @name AS name FROM java.lang.Thread",
    ),
    (
        "collections-by-class",
        "SELECT classof(x) AS class, COUNT(*) AS n, SUM(@usedHeapSize) AS total_shallow, \
         SUM(@retainedHeapSize) AS total_retained FROM INSTANCEOF java.util.Collection x \
         GROUP BY classof(x) ORDER BY total_retained DESC LIMIT 30",
    ),
    (
        "example-abstract-collection",
        "SELECT * FROM INSTANCEOF java.util.AbstractCollection LIMIT 20",
    ),
    (
        "example-long-strings",
        "SELECT toString(s) AS value, s.value.@length AS length FROM java.lang.String s \
         WHERE s.value.@length > 100 ORDER BY length DESC LIMIT 20",
    ),
    (
        "closeables-by-class",
        "SELECT classof(x) AS class, COUNT(*) AS n, SUM(@usedHeapSize) AS total_shallow \
         FROM INSTANCEOF java.io.Closeable x GROUP BY classof(x) ORDER BY n DESC LIMIT 30",
    ),
];

fn fixture() -> Option<String> {
    let p = format!("{}/{FIXTURE}", env!("CARGO_MANIFEST_DIR"));
    match std::fs::metadata(&p) {
        Ok(m) if m.len() >= 1024 => Some(p),
        _ => None, // unhydrated LFS pointer
    }
}

fn planned(
    oql: &str,
) -> (
    hprof_analyzer::query::ast::Query,
    hprof_analyzer::query::plan::QueryPlan,
) {
    let q = parse::parse_or_report(oql).unwrap_or_else(|e| panic!("parse {oql}: {e}"));
    let p = plan::plan_query(&q, 5).unwrap_or_else(|e| panic!("plan {oql}: {}", e.0));
    let p = optimize::optimize(p, &q, &optimize::SchemaStats::default());
    (q, p)
}

/// The CLI's answer: the full query path over the dump file.
fn reference(path: &str, oql: &str) -> QueryResult {
    let pairs = vec![planned(oql)];
    // Same engine choice as the `query` subcommand (main.rs): the fast path,
    // escalating to the full pipeline only when a query needs it.
    let p = &pairs[0].1;
    let needs_full = !p.late_ops.is_empty()
        || p.needs.retained
        || p.needs.dominator_children
        || p.needs.ref_walk
        || p.needs.gc_roots
        || p.needs.fill_ratio;
    let subqueries =
        p.from_subplan.is_some() || !p.in_subplans.is_empty() || !p.exists_subplans.is_empty();
    if subqueries || !needs_full {
        return run::run_single_dump(path, &pairs, true)
            .unwrap_or_else(|e| panic!("reference run {oql}: {e}"))
            .remove(0);
    }
    let (flat, groups) = run::expand_union_queries(&pairs);
    let opts = AnalyzeOptions {
        reachable_only: true,
        ..AnalyzeOptions::default()
    };
    let mut out = hprof_analyzer::run_oql::run_oql_escalated(path, &flat, &groups, true, &opts)
        .unwrap_or_else(|e| panic!("reference run {oql}: {e}"));
    out.remove(0)
}

fn rows_text(r: &QueryResult) -> Vec<String> {
    r.rows.iter().map(|row| format!("{row:?}")).collect()
}

/// Equal, except that rows with equal ORDER BY keys may come in any order (that
/// order is undefined): the key sequence must match exactly, and the rows must
/// be the same multiset, ignoring the last tie group when LIMIT cut it (which
/// of its members made the cut is undefined too).
fn same_up_to_ties(got: &QueryResult, want: &QueryResult, oql: &str) -> bool {
    let (a, b) = (rows_text(got), rows_text(want));
    if a == b {
        return true;
    }
    if a.len() != b.len() {
        return false;
    }
    let Some(key) = oql
        .split("ORDER BY ")
        .nth(1)
        .and_then(|t| t.split(|c: char| !(c.is_alphanumeric() || c == '_')).next())
    else {
        return false;
    };
    let Some(k) = want.columns.iter().position(|c| c.name == key) else {
        return false;
    };
    let keys = |r: &QueryResult| {
        r.rows
            .iter()
            .map(|row| format!("{:?}", row[k]))
            .collect::<Vec<_>>()
    };
    let (ka, kb) = (keys(got), keys(want));
    if ka != kb {
        return false;
    }
    // Under LIMIT truncation, drop the last tie group before comparing.
    let skip = if want.truncated {
        kb.last().cloned()
    } else {
        None
    };
    sorted_rows(&a, &ka, skip.as_ref()) == sorted_rows(&b, &kb, skip.as_ref())
}

fn sorted_rows(rows: &[String], keys: &[String], skip_key: Option<&String>) -> Vec<String> {
    let mut v: Vec<String> = rows
        .iter()
        .zip(keys)
        .filter(|(_, k)| Some(*k) != skip_key)
        .map(|(r, _)| r.clone())
        .collect();
    v.sort();
    v
}

#[test]
fn every_view_works_in_the_wasm_session() {
    let Some(path) = fixture() else { return };
    let bytes = std::fs::read(&path).unwrap();
    let source = HprofSource::Bytes {
        data: std::sync::Arc::new(bytes),
        name: "philosophers.hprof".into(),
    };
    let cache = run::ReplCache::build(&source, true).expect("ReplCache");
    // What the shell's "Analysis" step leaves behind: retained sizes.
    let (_report, retained) =
        hprof_analyzer::analyze_to_report_with_retained(&source, &AnalyzeOptions::default())
            .expect("analysis");

    let mut queries: Vec<(&str, &str)> = NAMED_QUERIES
        .iter()
        .filter(|v| !v.needs_collections) // need a collections-enabled load; not in the shell
        .map(|v| (v.name, v.oql))
        .collect();
    queries.extend_from_slice(EXTRA);

    let mut failures = Vec::new();
    for (name, oql) in &queries {
        let want = reference(&path, oql);
        // Before and after the full analysis (the shell supports both).
        for with_retained in [false, true] {
            if !with_retained && planned(oql).1.needs.retained {
                continue; // needs the analysis by design; the shell says so
            }
            let t0 = std::time::Instant::now();
            let got = run::run_session_query(
                &cache,
                &source,
                &[planned(oql)],
                with_retained.then_some(&retained[..]),
            )
            .map(|mut v| v.remove(0));
            let tag = format!("{name} (retained={with_retained})");
            eprintln!("TIME {:>7.1} ms  {tag}", t0.elapsed().as_secs_f64() * 1e3);
            match got {
                Err(e) => failures.push(format!("{tag}: run error: {e}")),
                Ok(r) if r.error.is_some() => failures.push(format!("{tag}: {}", r.error.unwrap())),
                Ok(r) if want.error.is_none() && !same_up_to_ties(&r, &want, oql) => {
                    let (a, b) = (rows_text(&r), rows_text(&want));
                    let i = (0..a.len().max(b.len()))
                        .find(|&i| a.get(i) != b.get(i))
                        .unwrap_or(0);
                    failures.push(format!(
                        "{tag}: {} rows, CLI has {}; first difference at row {i}: {:?} vs {:?}",
                        a.len(),
                        b.len(),
                        a.get(i),
                        b.get(i)
                    ))
                }
                Ok(_) => {}
            }
        }
        if let Some(e) = &want.error {
            failures.push(format!("{name}: the CLI reference itself errors: {e}"));
        } else if want.rows.is_empty() {
            eprintln!("note: {name} has no rows on this fixture");
        }
    }
    assert!(
        failures.is_empty(),
        "{} failing:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn instanceof_an_interface_explains_the_empty_result() {
    let Some(path) = fixture() else { return };
    let source = HprofSource::Bytes {
        data: std::sync::Arc::new(std::fs::read(&path).unwrap()),
        name: "philosophers.hprof".into(),
    };
    let cache = run::ReplCache::build(&source, true).expect("ReplCache");
    let q = "SELECT * FROM INSTANCEOF java.util.Collection";
    let r = run::run_session_query(&cache, &source, &[planned(q)], None)
        .unwrap()
        .remove(0);
    assert!(r.rows.is_empty());
    let note = r.note.expect("a note explaining the empty result");
    assert!(note.contains("interface"), "{note}");
    // A real class with no instances gets no such note.
    let q = "SELECT * FROM INSTANCEOF java.util.AbstractCollection";
    let r = run::run_session_query(&cache, &source, &[planned(q)], None)
        .unwrap()
        .remove(0);
    assert!(!r.rows.is_empty());
    assert!(r.note.as_deref().is_none_or(|n| !n.contains("interface")));
}
