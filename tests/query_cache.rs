//! The query cache (`heap load --cache`) must change HOW a query is answered
//! (from the disk cache instead of a dump parse), never WHAT it answers: every
//! query below returns byte-identical JSON with and without it, except that
//! aggregates over reachable objects (the default) now skip unreachable objects
//! exactly like the histogram path does; those queries are compared with `--all`.
//!
//! Uses the committed philosophers fixture (copied twice into temp dirs so each
//! copy has its own `<dump>.hprof-cache/`); no-ops when the fixture is an
//! unhydrated LFS pointer.

use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn fixture() -> Option<PathBuf> {
    let p = PathBuf::from(format!(
        "{}/tests/fixtures/dump_4_philosophers.hprof",
        env!("CARGO_MANIFEST_DIR")
    ));
    match std::fs::metadata(&p) {
        Ok(m) if m.len() >= 1024 => Some(p),
        _ => None,
    }
}

/// `arrays.bin` lists its frames by name in its header; the query tables are
/// the entries `kind` and `class_ids`.
fn has_query_tables(cache_root: &Path) -> bool {
    std::fs::read_dir(cache_root).unwrap().flatten().any(|e| {
        std::fs::read(e.path().join("arrays.bin"))
            .map(|b| b.windows(9).any(|w| w == b"class_ids"))
            .unwrap_or(false)
    })
}

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(BIN).args(args).output().expect("spawn");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn query_json(dump: &Path, oql: &str, all: bool) -> String {
    let mut args = vec![
        "query",
        dump.to_str().unwrap(),
        "--format",
        "json",
        "--query",
        oql,
    ];
    if all {
        args.push("--all");
    }
    let (ok, out, err) = run(&args);
    assert!(ok, "query failed: {oql}\n{err}");
    out
}

/// Queries covering the warm paths: histogram/metadata (cache only), field
/// reads with WHERE / ORDER BY / LIMIT / GROUP BY / UNION (targeted seeks),
/// INSTANCEOF, glob, and shapes that must fall back (toString, array FROM).
const QUERIES: &[&str] = &[
    "SELECT COUNT(*) FROM java.lang.String",
    "SELECT t.name, t.priority FROM java.lang.Thread t",
    "SELECT t.name FROM java.lang.Thread t WHERE t.priority >= 5 ORDER BY t.name LIMIT 3",
    "SELECT s.coder, COUNT(*) FROM java.lang.String s GROUP BY s.coder",
    "SELECT s.@objectAddress FROM java.lang.String s LIMIT 7",
    "SELECT COUNT(*) FROM INSTANCEOF java.util.AbstractMap",
    "SELECT x.size FROM java.util.HashMap x WHERE x.size > 0 ORDER BY x.size DESC LIMIT 4",
    "SELECT t.name FROM java.lang.Thread t UNION SELECT g.name FROM java.lang.ThreadGroup g",
    "SELECT @displayName, COUNT(*) FROM INSTANCEOF java.lang.Object GROUP BY @displayName ORDER BY 2 DESC, 1 LIMIT 8",
    "SELECT x.@displayName, x.@retainedHeapSize FROM java.lang.Thread x ORDER BY x.@retainedHeapSize DESC LIMIT 5",
    "SELECT toString(s) FROM java.lang.String s LIMIT 3",
    "SELECT COUNT(*) FROM \"byte[]\"",
];

#[test]
fn query_cache_answers_match_the_scan_for_every_shape() {
    let Some(src) = fixture() else { return };
    let plain_dir = tempfile::tempdir().unwrap();
    let indexed_dir = tempfile::tempdir().unwrap();
    let plain = plain_dir.path().join("d.hprof");
    let indexed = indexed_dir.path().join("d.hprof");
    std::fs::copy(&src, &plain).unwrap();
    std::fs::copy(&src, &indexed).unwrap();

    let (ok, _, err) = run(&["heap", "load", "--cache", indexed.to_str().unwrap()]);
    assert!(ok, "heap load --cache failed: {err}");
    let cache_root = indexed_dir.path().join("d.hprof.hprof-cache");
    assert!(
        has_query_tables(&cache_root),
        "no query tables in {cache_root:?}"
    );

    for all in [true, false] {
        for q in QUERIES {
            // Reachable-only aggregates with a WHERE/GROUP BY differ by design
            // (the scan counted unreachable objects there); see the header.
            if !all && (q.contains("GROUP BY s.coder") || q.contains("x.size > 0")) {
                continue;
            }
            let scanned = query_json(&plain, q, all);
            let warm = query_json(&indexed, q, all);
            assert_eq!(scanned, warm, "indexed result differs (all={all}) for: {q}");
        }
    }
}

#[test]
fn cache_flag_adds_query_tables_to_an_existing_cache() {
    let Some(src) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::copy(&src, &dump).unwrap();

    let (ok, _, err) = run(&["heap", "load", dump.to_str().unwrap()]);
    assert!(ok, "heap load failed: {err}");
    let cache_root = dir.path().join("d.hprof.hprof-cache");
    assert!(!has_query_tables(&cache_root), "no tables without --cache");

    let (ok, _, err) = run(&["heap", "load", "--cache", dump.to_str().unwrap()]);
    assert!(ok, "back-fill failed: {err}");
    assert!(
        has_query_tables(&cache_root),
        "--cache must back-fill the tables"
    );
    // `--cache` alone (no --query) is a complete command and idempotent.
    let (ok, _, err) = run(&["heap", "load", "--cache", dump.to_str().unwrap()]);
    assert!(ok, "second --cache run failed: {err}");
}

#[test]
fn report_with_query_runs_it_from_the_cache_of_the_same_run() {
    let Some(src) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::copy(&src, &dump).unwrap();
    let (ok, out, err) = run(&[
        "heap",
        "report",
        dump.to_str().unwrap(),
        "--section",
        "overview",
        "--query",
        "SELECT COUNT(*) FROM java.lang.String",
    ]);
    assert!(ok, "heap report --query failed: {err}");
    assert!(
        out.contains("COUNT(*)"),
        "query table missing from output:\n{out}"
    );
    assert!(
        has_query_tables(&dir.path().join("d.hprof.hprof-cache")),
        "--query must leave a query-ready cache behind"
    );
}

#[test]
fn a_changed_dump_falls_back_to_a_scan_with_the_same_answer() {
    let Some(src) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::copy(&src, &dump).unwrap();
    let (ok, _, err) = run(&["heap", "load", "--cache", dump.to_str().unwrap()]);
    assert!(ok, "{err}");
    let q = "SELECT COUNT(*) FROM java.lang.String";
    let before = query_json(&dump, q, false);
    // Touch the dump: its mtime changes, so the cache key no longer matches.
    let f = std::fs::OpenOptions::new()
        .append(true)
        .open(&dump)
        .unwrap();
    f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    drop(f);
    assert_eq!(before, query_json(&dump, q, false));
}

#[test]
fn uncached_query_on_a_small_dump_prints_no_note() {
    let Some(src) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::copy(&src, &dump).unwrap();
    let (ok, _, err) = run(&[
        "query",
        dump.to_str().unwrap(),
        "--query",
        "SELECT COUNT(*) FROM java.lang.String",
    ]);
    assert!(ok);
    // The note is only for dumps >= 64 MiB; the fixture is far smaller.
    assert!(
        !err.contains("parsed the whole dump"),
        "unexpected note: {err}"
    );
}

#[test]
fn top_level_cache_report_embeds_queries_and_leaves_a_cache() {
    let Some(src) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::copy(&src, &dump).unwrap();
    let out = dir.path().join("report.md");

    // `--cache` alone: a report and a query-ready cache.
    let (ok, _, err) = run(&[dump.to_str().unwrap(), out.to_str().unwrap(), "--cache"]);
    assert!(ok, "report --cache failed: {err}");
    assert!(std::fs::metadata(&out).unwrap().len() > 0);
    assert!(
        has_query_tables(&dir.path().join("d.hprof.hprof-cache")),
        "--cache must leave the query tables behind"
    );

    // With `--query`: the results are embedded and written beside the report.
    let (ok, _, err) = run(&[
        dump.to_str().unwrap(),
        out.to_str().unwrap(),
        "--cache",
        "--query",
        "SELECT COUNT(*) FROM java.lang.String",
    ]);
    assert!(ok, "report --cache --query failed: {err}");
    let md = std::fs::read_to_string(&out).unwrap();
    assert!(
        md.contains("Custom Queries") && md.contains("COUNT(*)"),
        "{md}"
    );
    let side = std::fs::read_to_string(format!("{}.queries.json", out.display())).unwrap();
    assert!(side.contains("COUNT(*)"), "{side}");
    assert!(std::path::Path::new(&format!("{}.queries.md", out.display())).exists());
}
