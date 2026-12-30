//! Multi-hop paths that repeat the same field (`n.next.next.count`) on a linked
//! list n1 -> n2 -> n3 -> n4 -> n5 (counts 1, 2, 0, 4, -5), mixed with plain
//! field comparisons under OR / NOT and in CASE conditions. Found by the LLM
//! adversarial cases (ds1.2#3, #7): such queries used to match every row, because
//! the late phase (where the path resolves) has no instance data for the field.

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

fn s(v: &[&[&str]]) -> Vec<Vec<String>> {
    let mut r: Vec<Vec<String>> = v
        .iter()
        .map(|r| r.iter().map(|c| c.to_string()).collect())
        .collect();
    r.sort();
    r
}

#[test]
fn field_and_path_mixed_in_one_predicate() {
    let ds: Vec<Value> = serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let f = llm_dump::build_dump(ds.iter().find(|d| d["name"] == "ds1").unwrap());
    let cases: &[(&str, Vec<Vec<String>>)] = &[
        (
            "SELECT n.count, n.next.next.count FROM app.x.Node n",
            s(&[
                &["1", "0"],
                &["2", "4"],
                &["0", "-5"],
                &["4", "null"],
                &["-5", "null"],
            ]),
        ),
        (
            "SELECT n.count FROM app.x.Node n WHERE n.next.next IS NOT NULL",
            s(&[&["1"], &["2"], &["0"]]),
        ),
        (
            "SELECT n.count FROM app.x.Node n WHERE n.next.next IS NULL OR n.next.next.count = 4",
            s(&[&["4"], &["-5"], &["2"]]),
        ),
        (
            "SELECT n.count FROM app.x.Node n WHERE n.count > 0 AND n.next.next IS NOT NULL",
            s(&[&["1"], &["2"]]),
        ),
        // field OR path
        (
            "SELECT n.count FROM app.x.Node n WHERE n.count = 99 OR n.next.next IS NULL",
            s(&[&["4"], &["-5"]]),
        ),
        (
            "SELECT n.count FROM app.x.Node n WHERE n.count = 1 OR n.next.next IS NULL",
            s(&[&["1"], &["4"], &["-5"]]),
        ),
        (
            "SELECT n.count FROM app.x.Node n WHERE n.next IS NULL OR n.next.next IS NULL",
            s(&[&["4"], &["-5"]]),
        ),
        // NOT around a field + path
        (
            "SELECT n.count FROM app.x.Node n WHERE NOT (n.count = 4 AND n.next.next IS NULL)",
            s(&[&["1"], &["2"], &["0"], &["-5"]]),
        ),
        // CASE conditions on a field, on a path, and on both
        (
            "SELECT n.count, CASE WHEN n.count > 1 THEN 1 ELSE 0 END AS c, n.next.next.count FROM app.x.Node n",
            s(&[
                &["1", "0", "0"],
                &["2", "1", "4"],
                &["0", "0", "-5"],
                &["4", "1", "null"],
                &["-5", "0", "null"],
            ]),
        ),
        (
            "SELECT n.count, CASE WHEN n.next.next IS NULL THEN -1 ELSE 1 END AS c FROM app.x.Node n",
            s(&[
                &["1", "1"],
                &["2", "1"],
                &["0", "1"],
                &["4", "-1"],
                &["-5", "-1"],
            ]),
        ),
        (
            "SELECT n.count, CASE WHEN n.next IS NULL OR n.next.next IS NULL THEN -999 ELSE n.next.next.count END FROM app.x.Node n",
            s(&[
                &["1", "0"],
                &["2", "4"],
                &["0", "-5"],
                &["4", "-999"],
                &["-5", "-999"],
            ]),
        ),
        // no late path in the query: CASE on a field alone still works
        (
            "SELECT n.count, CASE WHEN n.count > 1 THEN 1 ELSE 0 END AS c FROM app.x.Node n",
            s(&[
                &["1", "0"],
                &["2", "1"],
                &["0", "0"],
                &["4", "1"],
                &["-5", "0"],
            ]),
        ),
        // a path as the CASE result
        (
            "SELECT n.count, CASE WHEN n.@objectId >= 0 THEN n.next.next.count ELSE -1 END AS c FROM app.x.Node n",
            s(&[
                &["1", "0"],
                &["2", "4"],
                &["0", "-5"],
                &["4", "null"],
                &["-5", "null"],
            ]),
        ),
        // arithmetic over a field next to decoded text
        (
            "SELECT toString(n.label), n.count * 2 AS d FROM app.x.Node n WHERE n.count IN (1, 2)",
            s(&[&["café résumé", "2"], &["plain-two", "4"]]),
        ),
        // ORDER BY a field that is not selected, next to decoded text
        (
            "SELECT toString(n.label) FROM app.x.Node n ORDER BY n.count DESC LIMIT 2",
            s(&[&["🚀🧪"], &["plain-two"]]),
        ),
    ];
    let mut bad = Vec::new();
    for (q, want) in cases {
        let got = rows(&f, q);
        if &got != want {
            bad.push(format!("{q}\n  got  {got:?}\n  want {want:?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
