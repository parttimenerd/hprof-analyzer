//! JSON-driven OQL cases under every execution strategy (scan, cached, batched /
//! escalated, `--all` variants). Add a case by editing a file in
//! `tests/fixtures/oql_cases/` - see the header of `tests/common/spec_cases.rs`.

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[allow(dead_code)]
#[path = "common/spec_cases.rs"]
mod spec_cases;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

#[test]
fn spec_cases_agree_under_every_strategy() {
    let datasets: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/oql_cases");
    let mut failures = Vec::new();
    let (mut ran, mut xfailed) = (0, 0);
    for file in spec_cases::load_case_files(&dir, &datasets) {
        let dump = spec_cases::SpecDump::from_spec(&file.spec);
        for case in &file.cases {
            ran += 1;
            let bad = spec_cases::check_case(&dump, case);
            match (&case.xfail, bad.is_empty()) {
                (None, true) => {}
                (None, false) => failures.push(format!(
                    "{}::{} `{}`\n    {}",
                    file.name,
                    case.id,
                    case.query,
                    bad.join("\n    ")
                )),
                (Some(_), false) => xfailed += 1,
                (Some(why), true) => failures.push(format!(
                    "{}::{} now PASSES under every strategy - remove its xfail (`{why}`)",
                    file.name, case.id
                )),
            }
        }
    }
    eprintln!("spec cases: {ran} run, {xfailed} known-bug (xfail)");
    assert!(
        failures.is_empty(),
        "{} spec case(s) failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
