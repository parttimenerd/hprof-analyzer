//! Regressions found by an adversarial sweep over the LLM datasets: JOIN keys
//! projected under an alias, LIMIT/OFFSET over UNIONs, `OFFSET n LIMIT m`,
//! `ORDER BY <window alias>` over a CTE, and aggregate FILTER over decoded text.

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

fn dump(name: &str) -> tempfile::NamedTempFile {
    let datasets: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let d = datasets.iter().find(|d| d["name"] == name).unwrap();
    llm_dump::build_dump(d)
}

fn rows(f: &tempfile::NamedTempFile, oql: &str) -> Vec<Vec<String>> {
    match table_matcher::query_outcome(f.path().to_str().unwrap(), &[], oql) {
        table_matcher::Outcome::Table(t) => {
            assert!(t.error.is_none(), "{oql}: {:?}", t.error);
            t.rows
        }
        table_matcher::Outcome::Rejected(e) => panic!("{oql}: rejected {e}"),
        table_matcher::Outcome::Crash(e) => panic!("{oql}: crash {e}"),
    }
}

fn col(r: &[Vec<String>], c: usize) -> Vec<&str> {
    r.iter().map(|x| x[c].as_str()).collect()
}

#[test]
fn join_key_projected_under_an_alias_still_matches() {
    let f = dump("ds4");
    let r = rows(
        &f,
        "SELECT i.qty AS q, v.tag AS t FROM app.c.Item i JOIN (VALUES (1,\"one\"),(7,\"seven\")) \
         AS v(k,tag) ON i.qty = v.k ORDER BY q",
    );
    assert_eq!(r, vec![vec!["1", "one"], vec!["7", "seven"]]);
}

#[test]
fn union_limit_offset_skips_before_limiting() {
    let f = dump("ds4");
    let r = rows(
        &f,
        "(SELECT i.qty AS q FROM app.c.Item i) UNION ALL (SELECT i.qty AS q FROM app.c.Item i) \
         ORDER BY q DESC LIMIT 4 OFFSET 1",
    );
    assert_eq!(col(&r, 0), ["2147483647", "7", "7", "1"]);
    // Plain UNION dedups first: 2147483647, 7, 1, -3 -> skip 1, take 2.
    let r = rows(
        &f,
        "(SELECT i.qty AS q FROM app.c.Item i) UNION (SELECT i.qty AS q FROM app.c.Item i) \
         ORDER BY q DESC LIMIT 2 OFFSET 1",
    );
    assert_eq!(col(&r, 0), ["7", "1"]);
}

#[test]
fn offset_before_limit_applies_both() {
    let f = dump("ds4");
    let r = rows(
        &f,
        "SELECT i.qty AS q FROM app.c.Item i ORDER BY q OFFSET 1 LIMIT 2",
    );
    assert_eq!(col(&r, 0), ["1", "7"]);
}

#[test]
fn order_by_window_alias_over_cte_sorts_after_the_window() {
    let f = dump("ds1");
    let r = rows(
        &f,
        "WITH t AS (SELECT toString(n.label) AS s, n.count AS w FROM app.x.Node n) \
         SELECT w, ROW_NUMBER() OVER (ORDER BY w) AS rn FROM t ORDER BY rn DESC",
    );
    assert_eq!(col(&r, 0), ["4", "2", "1", "0", "-5"]);
    assert_eq!(col(&r, 1), ["5", "4", "3", "2", "1"]);
}

#[test]
fn aggregate_filter_over_tostring_of_a_field_is_rejected_not_wrong() {
    let f = dump("ds1");
    let out = table_matcher::query_outcome(
        f.path().to_str().unwrap(),
        &[],
        "SELECT COUNT(*) FILTER (WHERE toString(n.label) = \"\") AS k FROM app.x.Node n",
    );
    match out {
        table_matcher::Outcome::Rejected(e) => assert!(e.contains("FILTER"), "{e}"),
        table_matcher::Outcome::Table(t) => {
            assert!(
                t.error.as_deref().is_some_and(|e| e.contains("FILTER")),
                "{t:?}"
            )
        }
        table_matcher::Outcome::Crash(e) => panic!("{e}"),
    }
}
