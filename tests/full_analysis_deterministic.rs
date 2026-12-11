//! Two `--full-analysis` runs on the same dump must give the same report
//! (apart from the generation timestamp). The type-reference graph's top field
//! names used to tie-break in HashMap order, which varies per process.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn report(dump: &str, out: &std::path::Path) -> serde_json::Value {
    let st = Command::new(BIN)
        .arg(dump)
        .arg(out)
        .args(["--format", "json", "--full-analysis"])
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "{}",
        String::from_utf8_lossy(&st.stderr)
    );
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(out).unwrap()).unwrap();
    v.as_object_mut().unwrap().remove("generated");
    v
}

#[test]
fn full_analysis_report_is_the_same_on_every_run() {
    let dump = format!(
        "{}/tests/fixtures/dump_4_philosophers.hprof",
        env!("CARGO_MANIFEST_DIR")
    );
    if std::fs::metadata(&dump).map_or(true, |m| m.len() < 1024) {
        return; // unhydrated LFS pointer
    }
    let dir = tempfile::tempdir().unwrap();
    let first = report(&dump, &dir.path().join("a.json"));
    // HashMap seeds differ per process; a few runs make a tie-order bug show.
    for i in 0..3 {
        let again = report(&dump, &dir.path().join(format!("b{i}.json")));
        assert!(first == again, "run {i} differs from the first");
    }
}
