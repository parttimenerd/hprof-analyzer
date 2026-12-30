//! OQL vs SQLite reference (layer 3 of `bug-hunt/adversarial/REGIMEN.md`).
//!
//! The objects of a spec dump (class `app.Item`) are loaded into an in-memory SQLite
//! table (`item(id, qty, price, name, next_id)`; NULL for null links / names; one DB
//! with the reachable items, one with all of them) and generated queries run in both
//! engines: the OQL text against the dump (`scan` and `scan --all`) and the same
//! query translated to SQL. Rows are compared as sorted multisets unless the query
//! has a total ORDER BY.
//!
//! Known dialect differences (not engine bugs) are skipped in `dialect_skip`; real
//! known bugs are baselined in `tests/fixtures/oql_sqlite_known.txt`
//! (`<spec>::sqlite_<template>::<oql query>`), with the same fail-on-new /
//! fail-on-fixed behaviour as `oql_oracles` (`ORACLE_REGEN=1` prints `ALLOW|` lines).
#![cfg(feature = "native")]

use std::collections::BTreeMap;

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

use oracle_model::*;
use oracle_run::*;

const ALLOW: &str = "oql_sqlite_known.txt";

struct Case {
    oracle: &'static str,
    oql: String,
    sql: String,
    ordered: bool,
}

/// Instantiate a template for both dialects. `{T}` is the table, other placeholders
/// come from `subs` as `(name, oql text, sql text)`.
fn inst(tpl: &str, subs: &[(&str, String, String)]) -> (String, String) {
    let mut o = tpl.replace("{T}", "app.Item");
    let mut s = tpl.replace("{T}", "item");
    for (k, a, b) in subs {
        o = o.replace(&format!("{{{k}}}"), a);
        s = s.replace(&format!("{{{k}}}"), b);
    }
    (o, s)
}

fn sub_i(k: &'static str, e: &IntE) -> (&'static str, String, String) {
    (k, e.oql_a("i"), e.sql_a("i"))
}
fn sub_p(k: &'static str, p: &Pred, a: &str) -> (&'static str, String, String) {
    (k, p.oql_a(a), p.sql_a(a))
}
fn plain(k: &'static str, s: &str) -> (&'static str, String, String) {
    (k, s.to_string(), s.to_string())
}

fn add(
    out: &mut Vec<Case>,
    oracle: &'static str,
    tpl: &str,
    subs: Vec<(&str, String, String)>,
    ordered: bool,
) {
    let (oql, sql) = inst(tpl, &subs);
    out.push(Case {
        oracle,
        oql,
        sql,
        ordered,
    });
}

fn gen_cases(m: &Model, seed: u64, n: usize) -> Vec<Case> {
    let mut g = Gen::new(seed, m);
    let mut out: Vec<Case> = Vec::new();
    let mut qtys: Vec<i64> = m.items.iter().map(|i| i.qty).collect();
    qtys.sort();
    qtys.dedup();
    for t in 0..n {
        let (e, e2, k) = (g.int_e(2), g.int_e(1), g.int_e(1));
        let (p, p2) = (g.pred(3), g.pred(2));
        let desc = if g.r.chance(50) { " DESC" } else { "" };
        let (lim, off) = (1 + g.r.below(6), g.r.below(4));
        let thr = g.small_lit();
        let thr_s = if thr < 0 {
            format!("(0 - {})", -thr)
        } else {
            thr.to_string()
        };

        add(
            &mut out,
            "sqlite_projection",
            "SELECT {E} AS v, i.price AS k FROM {T} i WHERE {P}",
            vec![sub_i("E", &e), sub_p("P", &p, "i")],
            false,
        );
        add(
            &mut out,
            "sqlite_aggregates",
            "SELECT COUNT(*) AS c, COUNT({E}) AS ce, SUM({E}) AS s, MIN({E}) AS mn, MAX({E}) AS mx FROM {T} i WHERE {P}",
            vec![sub_i("E", &e), sub_p("P", &p, "i")],
            true,
        );
        add(
            &mut out,
            "sqlite_avg_distinct",
            "SELECT AVG({E}) AS a, COUNT(DISTINCT {E}) AS d FROM {T} i WHERE {P}",
            vec![sub_i("E", &e), sub_p("P", &p, "i")],
            true,
        );
        let having = match t % 4 {
            0 => String::new(),
            1 => " HAVING COUNT(*) > 1".to_string(),
            2 => format!(" HAVING SUM({}) >= {thr_s}", e.oql_a("i")),
            _ => format!(" HAVING MIN({}) < {thr_s} AND COUNT(*) >= 1", e.oql_a("i")),
        };
        let having_sql = having.replace(&e.oql_a("i"), &e.sql_a("i"));
        add(
            &mut out,
            "sqlite_group_having",
            "SELECT {K} AS k, COUNT(*) AS c, SUM({E}) AS s, MIN({E}) AS mn FROM {T} i WHERE {P} GROUP BY {K}{H}",
            vec![
                sub_i("K", &k),
                sub_i("E", &e),
                sub_p("P", &p, "i"),
                ("H", having, having_sql),
            ],
            false,
        );
        add(
            &mut out,
            "sqlite_distinct",
            "SELECT DISTINCT {E} AS v FROM {T} i WHERE {P}",
            vec![sub_i("E", &e), sub_p("P", &p, "i")],
            false,
        );
        add(
            &mut out,
            "sqlite_order_limit",
            "SELECT i.price AS k, {E} AS v FROM {T} i WHERE {P} ORDER BY v{D}, k LIMIT {L} OFFSET {O}",
            vec![
                sub_i("E", &e),
                sub_p("P", &p, "i"),
                plain("D", desc),
                plain("L", &lim.to_string()),
                plain("O", &off.to_string()),
            ],
            true,
        );
        add(
            &mut out,
            "sqlite_order_expr",
            "SELECT i.price AS k FROM {T} i ORDER BY {E}{D}, i.price",
            vec![sub_i("E", &e), plain("D", desc)],
            true,
        );
        let op = ["UNION", "UNION ALL", "INTERSECT", "EXCEPT"][t % 4];
        add(
            &mut out,
            "sqlite_setop",
            "SELECT {E} AS v FROM {T} i WHERE {P} {OP} SELECT {E2} AS v FROM {T} i WHERE {P2}",
            vec![
                sub_i("E", &e),
                sub_i("E2", &e2),
                sub_p("P", &p, "i"),
                sub_p("P2", &p2, "i"),
                plain("OP", op),
            ],
            false,
        );
        // window functions over a total order
        let ok = [
            IntE::Col(0, IF::Qty),
            IntE::Col(0, IF::Price),
            IntE::Bin(
                '-',
                Box::new(IntE::Col(0, IF::Qty)),
                Box::new(IntE::Col(0, IF::Price)),
            ),
        ][t % 3]
            .clone();
        let part = [
            None,
            Some(IntE::Col(0, IF::Qty)),
            Some(IntE::Col(1, IF::Qty)),
        ][(t / 3) % 3]
            .clone();
        let w = |kind: &str, s: bool| -> String {
            let pk = match &part {
                Some(k) => format!(
                    "PARTITION BY {} ",
                    if s { k.sql_a("i") } else { k.oql_a("i") }
                ),
                None => String::new(),
            };
            let o = if s { ok.sql_a("i") } else { ok.oql_a("i") };
            match kind {
                "rn" => format!("ROW_NUMBER() OVER ({pk}ORDER BY {o}{desc}, i.price)"),
                "rk" => format!("RANK() OVER ({pk}ORDER BY {o}{desc})"),
                "dr" => format!("DENSE_RANK() OVER ({pk}ORDER BY {o}{desc})"),
                "lg" => format!("LAG(i.qty) OVER ({pk}ORDER BY {o}{desc}, i.price)"),
                "lg2" => format!("LAG(i.qty, 2, 0) OVER ({pk}ORDER BY {o}{desc}, i.price)"),
                _ => format!("LEAD(i.qty) OVER ({pk}ORDER BY {o}{desc}, i.price)"),
            }
        };
        for (name, kinds) in [
            ("sqlite_window_rank", vec!["rn", "rk", "dr"]),
            ("sqlite_window_lag_lead", vec!["lg", "lg2", "ld"]),
        ] {
            let (mut cols_o, mut cols_s) = (String::new(), String::new());
            for (ci, kd) in kinds.iter().enumerate() {
                cols_o.push_str(&format!(", {} AS w{ci}", w(kd, false)));
                cols_s.push_str(&format!(", {} AS w{ci}", w(kd, true)));
            }
            add(
                &mut out,
                name,
                "SELECT i.price AS k{C} FROM {T} i WHERE {P} ORDER BY i.price",
                vec![("C", cols_o, cols_s), sub_p("P", &p2, "i")],
                true,
            );
        }
        add(
            &mut out,
            "sqlite_cte",
            "WITH c AS (SELECT * FROM {T} i WHERE {P}) SELECT x.price AS k, x.qty AS q FROM c x ORDER BY k",
            vec![sub_p("P", &p, "i")],
            true,
        );
        add(
            &mut out,
            "sqlite_from_subquery",
            "SELECT t.price AS k, t.qty AS q FROM (SELECT * FROM {T} i WHERE {P}) t ORDER BY k",
            vec![sub_p("P", &p, "i")],
            true,
        );
        add(
            &mut out,
            "sqlite_in_subquery",
            "SELECT i.price AS k FROM {T} i WHERE i.qty IN (SELECT j.qty FROM {T} j WHERE {PJ}) ORDER BY k",
            vec![sub_p("PJ", &p, "j")],
            true,
        );
        add(
            &mut out,
            "sqlite_exists",
            "SELECT COUNT(*) AS n FROM {T} i WHERE EXISTS (SELECT * FROM {T} j WHERE {PJ})",
            vec![sub_p("PJ", &p, "j")],
            true,
        );
        add(
            &mut out,
            "sqlite_case_group",
            "SELECT CASE WHEN {P} THEN 1 ELSE 0 END AS c, COUNT(*) AS n FROM {T} i GROUP BY c",
            vec![sub_p("P", &p, "i")],
            false,
        );
        // JOIN with VALUES
        let subset: Vec<i64> = {
            let k = 1 + g.r.below(4);
            let mut s: Vec<i64> = (0..k).map(|_| qtys[g.r.below(qtys.len())]).collect();
            s.sort();
            s.dedup();
            s
        };
        let lit = |v: i64| {
            if v < 0 {
                format!("(0 - {})", -v)
            } else {
                v.to_string()
            }
        };
        let vo = subset
            .iter()
            .map(|v| format!("({}, \"L{v}\")", lit(*v)))
            .collect::<Vec<_>>()
            .join(", ");
        let vs = subset
            .iter()
            .map(|v| format!("({}, 'L{v}')", lit(*v)))
            .collect::<Vec<_>>()
            .join(", ");
        let kind = if t % 2 == 0 { "JOIN" } else { "LEFT JOIN" };
        out.push(Case {
            oracle: "sqlite_join_values",
            oql: format!("SELECT i.price AS k, t.lbl AS l FROM app.Item i {kind} (VALUES {vo}) AS t(n, lbl) ON i.qty = t.n ORDER BY k"),
            sql: format!("WITH t(n, lbl) AS (VALUES {vs}) SELECT i.price AS k, t.lbl AS l FROM item i {kind} t ON i.qty = t.n ORDER BY k"),
            ordered: true,
        });
    }
    out
}

/// Documented dialect differences: (reason, predicate on the SQL text).
fn dialect_skip(c: &Case) -> Option<&'static str> {
    let low = c.sql.to_lowercase();
    if low.contains("upper(") || low.contains("lower(") {
        return Some("SQLite upper()/lower() only fold ASCII; OQL folds Unicode");
    }
    None
}

fn load_db(m: &Model, all: bool) -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA case_sensitive_like = ON;
         CREATE TABLE item (id INTEGER PRIMARY KEY, qty INTEGER NOT NULL, price INTEGER NOT NULL, name TEXT, next_id INTEGER);",
    )
    .unwrap();
    for (id, it) in m.items.iter().enumerate() {
        if all || it.reachable {
            db.execute(
                "INSERT INTO item VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    id as i64,
                    it.qty,
                    it.price,
                    it.name,
                    it.next.map(|n| n as i64)
                ],
            )
            .unwrap();
        }
    }
    db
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

#[test]
fn oql_matches_sqlite() {
    let spec: Value = serde_json::from_str(include_str!("fixtures/oql_oracles/rich.json")).unwrap();
    let name = "rich";
    let model = Model::from_spec(&spec);
    let scale: usize = std::env::var("ORACLE_SCALE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let mut cases = gen_cases(&model, 21, 45 * scale);
    cases.extend(gen_cases(&model, 22, 45 * scale));
    let mut dialect = 0;
    cases.retain(|c| {
        let skip = dialect_skip(c).is_some();
        dialect += skip as usize;
        !skip
    });
    let t0 = std::time::Instant::now();
    let dumps = Dumps::new(&spec);
    let qs: Vec<String> = {
        let mut v: Vec<String> = cases.iter().map(|c| c.oql.clone()).collect();
        v.sort();
        v.dedup();
        v
    };
    let rr = run_all(&dumps, &qs, 80, &[0, 3]);
    let (db_def, db_all) = (load_db(&model, false), load_db(&model, true));
    let mut rep = Report::new();
    let mut stats: BTreeMap<&str, (usize, usize, usize, usize)> = BTreeMap::new(); // pass, oql-rejected, sql-error, fail
    for c in &cases {
        let st = stats.entry(c.oracle).or_default();
        for (idx, db, label) in [(0, &db_def, "default"), (3, &db_all, "--all")] {
            let out = &rr.res[&c.oql][idx];
            let t = match out {
                Out::Rows(t) if t.error.is_none() => t,
                Out::Crash(msg) => {
                    st.3 += 1;
                    rep.fail(
                        name,
                        c.oracle,
                        &c.oql,
                        format!("[{label}] OQL CRASH: {msg}"),
                    );
                    continue;
                }
                _ => {
                    st.1 += 1;
                    continue;
                }
            };
            let want = match run_sql(db, &c.sql) {
                Ok(r) => r,
                Err(e) => {
                    st.2 += 1;
                    rep.notes
                        .push(format!("SQL generation problem ({e}): {}", c.sql));
                    continue;
                }
            };
            if rows_eq(&t.rows, &want, c.ordered) {
                st.0 += 1;
            } else {
                st.3 += 1;
                rep.fail(
                    name,
                    c.oracle,
                    &c.oql,
                    format!(
                        "[{label}] OQL {} but SQLite {}\n    sql: {}",
                        show_table(t),
                        show_rows(&if c.ordered {
                            want.clone()
                        } else {
                            sorted(&want)
                        }),
                        c.sql
                    ),
                );
            }
        }
    }
    eprintln!(
        "[sqlite] {} cases ({} skipped as documented dialect differences), {} unique OQL queries; {:.1}s",
        cases.len(),
        dialect,
        qs.len(),
        t0.elapsed().as_secs_f64()
    );
    eprintln!(
        "[sqlite]   {:<24} pass oql-rejected sql-error fail",
        "template"
    );
    for (o, s) in &stats {
        eprintln!(
            "[sqlite]   {:<24} {:>4} {:>12} {:>9} {:>4}",
            o, s.0, s.1, s.2, s.3
        );
    }
    for n in rep.notes.iter().take(5) {
        eprintln!("[sqlite] note: {n}");
    }
    finish(ALLOW, name, &rep);
}
