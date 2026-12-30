//! `<value> IN (SELECT ...)`: text / number on the left. The inner query runs
//! first and its single column is spliced into the outer predicate as a literal
//! list. (Identity `@objectId IN (SELECT @objectId ...)` is covered elsewhere.)

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

fn rows(f: &tempfile::NamedTempFile, oql: &str) -> Vec<Vec<String>> {
    let t = table_matcher::query_table_error(f.path().to_str().unwrap(), oql);
    assert!(t.error.is_none(), "{oql}: {:?}", t.error);
    let mut r = t.rows.clone();
    r.sort();
    r
}

fn want(v: &[&[&str]]) -> Vec<Vec<String>> {
    let mut r: Vec<Vec<String>> = v
        .iter()
        .map(|r| r.iter().map(|c| c.to_string()).collect())
        .collect();
    r.sort();
    r
}

#[test]
fn value_in_subquery() {
    let ds: Vec<Value> = serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let f = llm_dump::build_dump(ds.iter().find(|d| d["name"] == "ds1").unwrap());
    // Node labels: "café résumé", "plain-two", "", "🚀🧪", <long>. Tag names:
    // "repeat-me" (x2), "café résumé".
    assert_eq!(
        rows(
            &f,
            "SELECT t.weight, toString(t.name) FROM app.x.Tag t WHERE toString(t.name) IN (SELECT toString(n.label) FROM app.x.Node n)"
        ),
        want(&[&["0", "café résumé"]])
    );
    assert_eq!(
        rows(
            &f,
            "SELECT t.weight FROM app.x.Tag t WHERE toString(t.name) NOT IN (SELECT toString(n.label) FROM app.x.Node n)"
        ),
        want(&[&["5000000000"], &["-12"]])
    );
    // Empty inner result: IN matches nothing, NOT IN everything.
    assert_eq!(
        rows(
            &f,
            "SELECT t.weight FROM app.x.Tag t WHERE toString(t.name) IN (SELECT toString(n.label) FROM app.x.Node n WHERE n.count > 99)"
        ),
        want(&[])
    );
    assert_eq!(
        rows(
            &f,
            "SELECT COUNT(*) FROM app.x.Tag t WHERE toString(t.name) NOT IN (SELECT toString(n.label) FROM app.x.Node n WHERE n.count > 99)"
        ),
        want(&[&["3"]])
    );
    // Numbers: Node counts {1,2,0,4,-5} against Tag weights {5000000000,-12,0}.
    assert_eq!(
        rows(
            &f,
            "SELECT n.count FROM app.x.Node n WHERE n.count IN (SELECT t.weight FROM app.x.Tag t)"
        ),
        want(&[&["0"]])
    );
    // A value IN may nest another value IN.
    assert_eq!(
        rows(
            &f,
            "SELECT t.weight FROM app.x.Tag t WHERE toString(t.name) IN (SELECT toString(n.label) FROM app.x.Node n WHERE toString(n.label) IN (SELECT toString(t2.name) FROM app.x.Tag t2))"
        ),
        want(&[&["0"]])
    );
    // The inner must project exactly one column.
    match table_matcher::query_outcome(
        f.path().to_str().unwrap(),
        &[],
        "SELECT t.weight FROM app.x.Tag t WHERE t.weight IN (SELECT n.count, n.count FROM app.x.Node n)",
    ) {
        table_matcher::Outcome::Rejected(e) => assert!(e.contains("exactly one column"), "{e}"),
        _ => panic!("expected a rejection"),
    }
}

#[test]
fn trailing_semicolon_is_accepted() {
    let ds: Vec<Value> = serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let f = llm_dump::build_dump(ds.iter().find(|d| d["name"] == "ds1").unwrap());
    assert_eq!(
        rows(&f, "SELECT COUNT(*) FROM app.x.Tag t;"),
        want(&[&["3"]])
    );
    assert_eq!(
        rows(&f, "SELECT COUNT(*) FROM app.x.Tag t ;  \n"),
        want(&[&["3"]])
    );
}
