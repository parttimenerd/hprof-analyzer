//! LLM-authored adversarial cases: JSON dataset specs (tests/fixtures/llm/datasets.json)
//! are built into synthetic HPROF dumps, then each case's OQL is run and its rows are
//! compared with the author's expectation (tests/fixtures/llm/cases_*.json). Several
//! cases share one dataset. The expectations were written by a model, so a mismatch
//! is either an engine bug or a wrong expectation: triaged entries live in
//! tests/fixtures/llm/known_mismatch.txt as `dataset#index  reason` (a case there is
//! still run, and must STILL mismatch, so fixed bugs get removed from the list).
//!
//! Set `LLM_CASES_REPORT=1` to print every mismatch without failing.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;
use llm_dump::build_dump;

fn error_table(msg: String) -> table_matcher::Table {
    table_matcher::Table {
        columns: vec![],
        rows: vec![],
        row_count: 0,
        truncated: false,
        error: Some(msg),
        note: None,
    }
}

fn norm_cell(c: &str) -> String {
    let t = c.trim();
    if t.eq_ignore_ascii_case("null") {
        return "null".into();
    }
    if !t.is_empty()
        && t.chars()
            .all(|ch| ch.is_ascii_digit() || ch == ',' || ch == '-')
        && t.chars().any(|ch| ch.is_ascii_digit())
    {
        return t.replace(',', "");
    }
    t.to_string()
}

fn norm_rows(rows: &[Vec<String>], ordered: bool) -> Vec<Vec<String>> {
    let mut v: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|c| norm_cell(c)).collect())
        .collect();
    if !ordered {
        v.sort();
    }
    v
}

#[test]
fn llm_dataset_cases() {
    let datasets: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let mut cases: Vec<Value> = Vec::new();
    for n in 1..=datasets.len() {
        // rounds per dataset: 1 basic, 2 hard paths, 3 CTE/window/join, 4 edge cases
        for round in ["cases", "cases2", "cases3", "cases4"] {
            let path = format!(
                "{}/tests/fixtures/llm/{round}_ds{n}.json",
                env!("CARGO_MANIFEST_DIR")
            );
            let Ok(txt) = std::fs::read_to_string(&path) else {
                continue;
            };
            let mut v = serde_json::from_str::<Vec<Value>>(&txt).unwrap();
            for c in v.iter_mut() {
                c["round"] = Value::from(round);
            }
            cases.extend(v);
        }
    }
    // `LLM_CASES_IGNORE_KNOWN=1` (with `LLM_CASES_REPORT=1`) lists every mismatch,
    // including the already-triaged ones.
    let known: HashSet<String> = if std::env::var("LLM_CASES_IGNORE_KNOWN").is_ok() {
        HashSet::new()
    } else {
        include_str!("fixtures/llm/known_mismatch.txt")
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .map(str::to_string)
            .collect()
    };
    let report_only = std::env::var("LLM_CASES_REPORT").is_ok();

    let mut dumps: HashMap<String, tempfile::NamedTempFile> = HashMap::new();
    for d in &datasets {
        dumps.insert(d["name"].as_str().unwrap().to_string(), build_dump(d));
    }

    let (mut pass, mut unexpected, mut stale) =
        (0usize, Vec::<String>::new(), Vec::<String>::new());
    let mut crashes: Vec<String> = Vec::new();
    let mut idx: HashMap<String, usize> = HashMap::new();
    for c in &cases {
        let ds = c["dataset"].as_str().unwrap().to_string();
        let round = c["round"].as_str().unwrap_or("cases").to_string();
        let i = idx.entry(format!("{ds}/{round}")).or_insert(0);
        *i += 1;
        let key = match round.as_str() {
            "cases" => format!("{ds}#{i}"),
            r => format!("{ds}.{}#{i}", r.trim_start_matches("cases")),
        };
        let oql = c["query"].as_str().unwrap();
        let ordered = c["ordered"].as_bool().unwrap_or(false);
        let t = match table_matcher::query_outcome(dumps[&ds].path().to_str().unwrap(), &[], oql) {
            table_matcher::Outcome::Table(t) => t,
            // a clean rejection counts as a (reported) error result, never a panic
            table_matcher::Outcome::Rejected(e) => error_table(format!("REJECTED {e}")),
            // a crash is always a failure, even for expect_error cases
            table_matcher::Outcome::Crash(e) => {
                crashes.push(format!("{ds}: CRASH {oql}\n    {e}"));
                continue;
            }
        };
        let want: Vec<Vec<String>> = c["expected"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|r| {
                        r.as_array()
                            .map(|cells| {
                                cells
                                    .iter()
                                    .map(|x| match x {
                                        Value::Null => "null".into(),
                                        Value::String(s) => s.clone(),
                                        o => o.to_string(),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let expect_error = c["expect_error"].as_bool().unwrap_or(false);
        let ok = if expect_error {
            // must be rejected with a clean message (a crash panics in query_table_error)
            t.error.is_some()
        } else {
            t.error.is_none() && norm_rows(&t.rows, ordered) == norm_rows(&want, ordered)
        };
        let desc = format!(
            "{key}  {}\n    query: {}\n    got:   {}\n    want:  {:?}\n    note:  {}",
            if let Some(e) = &t.error {
                format!("ERROR {}", e.lines().last().unwrap_or(""))
            } else {
                "MISMATCH".into()
            },
            oql.replace('\n', " "),
            format_args!("{:?}", norm_rows(&t.rows, ordered)),
            norm_rows(&want, ordered),
            c["note"].as_str().unwrap_or("")
        );
        match (ok, known.contains(&key)) {
            (true, false) => pass += 1,
            (true, true) => stale.push(key),
            (false, true) => {}
            (false, false) => unexpected.push(desc),
        }
    }
    eprintln!(
        "llm cases: {} total, {pass} pass, {} unexpected, {} known-mismatch, {} stale",
        cases.len(),
        unexpected.len(),
        known.len() - stale.len(),
        stale.len()
    );
    if !crashes.is_empty() {
        eprintln!(
            "{} CRASHES (always fatal):\n{}",
            crashes.len(),
            crashes.join("\n")
        );
    }
    assert!(
        crashes.is_empty(),
        "{} crashes (always fatal)",
        crashes.len()
    );
    if report_only {
        for u in &unexpected {
            eprintln!("{u}");
        }
        return;
    }
    assert!(
        cases.len() >= 100,
        "expected >= 100 cases, got {}",
        cases.len()
    );
    assert!(
        stale.is_empty(),
        "now passing, remove from known_mismatch.txt: {stale:?}"
    );
    assert!(
        unexpected.is_empty(),
        "{} unexpected:\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
}
