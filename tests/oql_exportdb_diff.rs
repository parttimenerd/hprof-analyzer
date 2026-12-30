//! OQL vs the SQLite file written by `heap export-db` (layer 3b of the testing regimen).
//!
//! `tests/fixtures/oql_exportdb_pairs.txt` holds OQL / SQL pairs (SQL translated by hand from
//! `docs/sqlite-export.md`). The spec dump is exported with the real CLI; the OQL runs on
//! the same dump with `--all` (the export holds every object) and both results must match.
//! Disagreements are either OQL bugs, export-db bugs (wrong column population) or wrong
//! translations; known ones go to `tests/fixtures/oql_exportdb_known.txt`
//! (`<spec>::exportdb_<name>::<oql>`, same fail-on-new / fail-on-fixed rules,
//! `ORACLE_REGEN=1` prints `ALLOW|` lines).
#![cfg(feature = "native")]

use rusqlite::{Connection, types::ValueRef};
use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/oracle_model.rs"]
mod oracle_model;
#[allow(dead_code)]
#[path = "common/oracle_run.rs"]
mod oracle_run;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

use oracle_run::*;

#[test]
fn oql_matches_export_db() {
    let spec: Value = serde_json::from_str(include_str!("fixtures/oql_oracles/rich.json")).unwrap();
    let dumps = Dumps::new(&spec);
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("export.sqlite");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
        .args(["heap", "export-db"])
        .arg(&dumps.plain)
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "heap export-db failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let db = Connection::open(&db_path).unwrap();

    let pairs: Vec<(String, bool, String, String)> =
        include_str!("fixtures/oql_exportdb_pairs.txt")
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .map(|l| {
                let f: Vec<&str> = l.split(" ||| ").collect();
                assert_eq!(f.len(), 4, "bad pair line: {l}");
                (
                    f[0].to_string(),
                    f[1] == "ordered",
                    f[2].to_string(),
                    f[3].to_string(),
                )
            })
            .collect();
    let qs: Vec<String> = pairs.iter().map(|p| p.2.clone()).collect();
    let rr = run_all(&dumps, &qs, 40, &[3]);
    let mut rep = Report::new();
    let mut ok = 0;
    for (name, ordered, oql, sql) in &pairs {
        let oracle = format!("exportdb_{name}");
        // the key's oracle part must be 'static for Report::fail; leak the few strings
        let oracle: &'static str = Box::leak(oracle.into_boxed_str());
        let t = match &rr.res[oql][3] {
            Out::Rows(t) if t.error.is_none() => t,
            other => {
                rep.fail(
                    "rich",
                    oracle,
                    oql,
                    format!("OQL did not run: {}", show_out(other)),
                );
                continue;
            }
        };
        let want = match run_sql(&db, sql) {
            Ok(r) => r,
            Err(e) => {
                rep.fail("rich", oracle, oql, format!("SQL error against the export (schema change or bad translation): {e}\n    sql: {sql}"));
                continue;
            }
        };
        if rows_eq(&t.rows, &want, *ordered) {
            ok += 1;
        } else {
            rep.fail(
                "rich",
                oracle,
                oql,
                format!(
                    "OQL {} but export-db SQL {}\n    sql: {sql}",
                    show_table(t),
                    show_rows(&want)
                ),
            );
        }
    }
    eprintln!(
        "[exportdb] {} pairs, {ok} agree, {} differ",
        pairs.len(),
        rep.failures.len()
    );
    finish("oql_exportdb_known.txt", "rich", &rep);
}

fn run_sql(db: &Connection, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let mut st = db.prepare(sql).map_err(|e| e.to_string())?;
    let n = st.column_count();
    let rows = st
        .query_map([], |r| {
            (0..n)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        ValueRef::Null => "null".to_string(),
                        ValueRef::Integer(v) => v.to_string(),
                        ValueRef::Real(f) => f.to_string(),
                        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                        ValueRef::Blob(_) => "<blob>".to_string(),
                    })
                })
                .collect::<rusqlite::Result<Vec<String>>>()
        })
        .map_err(|e| e.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}
