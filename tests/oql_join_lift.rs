//! A heap class joined to VALUES must see WHERE / GROUP BY / aggregates /
//! windows / ON expressions *after* the join (src/query/join_lift.rs), and a
//! comparison with a NULL path is UNKNOWN, so `NOT (path = x)` drops it.

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

fn rows(name: &str, oql: &str) -> Vec<Vec<String>> {
    let datasets: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let d = datasets.iter().find(|d| d["name"] == name).unwrap();
    let f = llm_dump::build_dump(d);
    match table_matcher::query_outcome(f.path().to_str().unwrap(), &[], oql) {
        table_matcher::Outcome::Table(t) => {
            assert!(t.error.is_none(), "{oql}: {:?}", t.error);
            t.rows
        }
        table_matcher::Outcome::Rejected(e) => panic!("{oql}: rejected {e}"),
        table_matcher::Outcome::Crash(e) => panic!("{oql}: crash {e}"),
    }
}

const J: &str =
    r#"FROM app.c.Item i LEFT JOIN (VALUES (1,"one"),(7,"seven")) AS v(k,tag) ON i.qty = v.k"#;

fn sorted(mut r: Vec<Vec<String>>) -> Vec<Vec<String>> {
    r.sort();
    r
}

#[test]
fn where_on_a_join_column_runs_after_the_join() {
    let nul = sorted(rows(
        "ds4",
        &format!("SELECT i.qty {J} WHERE v.tag IS NULL"),
    ));
    assert_eq!(
        nul,
        vec![vec!["-3".to_string()], vec!["2147483647".to_string()]]
    );
    let hit = sorted(rows(
        "ds4",
        &format!("SELECT i.qty {J} WHERE v.tag IS NOT NULL"),
    ));
    assert_eq!(hit, vec![vec!["1".to_string()], vec!["7".to_string()]]);
    let eq = rows(
        "ds4",
        &format!("SELECT i.qty, v.tag {J} WHERE v.tag = \"seven\""),
    );
    assert_eq!(eq, vec![vec!["7".to_string(), "seven".to_string()]]);
}

#[test]
fn group_by_and_aggregates_over_a_join_column() {
    let r = sorted(rows(
        "ds4",
        &format!(
            "SELECT COALESCE(v.tag, \"none\") AS t, COUNT(*) AS n, SUM(i.qty) AS s {J} GROUP BY COALESCE(v.tag, \"none\")"
        ),
    ));
    assert_eq!(
        r,
        vec![
            vec![
                "none".to_string(),
                "2".to_string(),
                "2147483644".to_string()
            ],
            vec!["one".to_string(), "1".to_string(), "1".to_string()],
            vec!["seven".to_string(), "1".to_string(), "7".to_string()],
        ]
    );
}

#[test]
fn join_on_an_expression_of_the_from_side() {
    let r = sorted(rows(
        "ds4",
        r#"SELECT i.qty, v.tag FROM app.c.Item i JOIN (VALUES (2,"a"),(14,"b")) AS v(k,tag) ON i.qty * 2 = v.k"#,
    ));
    assert_eq!(
        r,
        vec![
            vec!["1".to_string(), "a".to_string()],
            vec!["7".to_string(), "b".to_string()],
        ]
    );
}

#[test]
fn window_over_a_select_alias_after_a_left_join() {
    let r = rows(
        "ds4",
        &format!("SELECT i.qty AS q, ROW_NUMBER() OVER (ORDER BY q DESC) AS rn {J} ORDER BY rn"),
    );
    let qs: Vec<&str> = r.iter().map(|x| x[0].as_str()).collect();
    assert_eq!(qs, vec!["2147483647", "7", "1", "-3"]);
    let rn: Vec<&str> = r.iter().map(|x| x[1].as_str()).collect();
    assert_eq!(rn, vec!["1", "2", "3", "4"]);
}
