//! Dominator phase 1 can read parent_pre / vertex from block-compressed copies
//! (used from 1M reachable objects up). Forcing that path on the fixtures must
//! give byte-identical reports.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn report(dump: &str, blocked: bool, out: &std::path::Path) -> serde_json::Value {
    let mut c = Command::new(BIN);
    c.arg(dump).arg(out).args(["--format", "json"]);
    if blocked {
        c.env("HPROF_DOM_BLOCKED", "1");
    }
    let st = c.output().unwrap();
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
fn blocked_dominator_inputs_give_the_same_report() {
    let mut checked = 0;
    for name in [
        "dump_4_philosophers",
        "dump_1_mnemonics",
        "dump_2_scala-doku",
        "dump_7_gauss-mix",
    ] {
        let dump = format!("{}/tests/fixtures/{name}.hprof", env!("CARGO_MANIFEST_DIR"));
        if std::fs::metadata(&dump).map_or(true, |m| m.len() < 1024) {
            continue; // unhydrated LFS pointer / absent
        }
        let dir = tempfile::tempdir().unwrap();
        let dense = report(&dump, false, &dir.path().join("dense.json"));
        let blocked = report(&dump, true, &dir.path().join("blocked.json"));
        assert!(
            dense == blocked,
            "{name}: report differs with HPROF_DOM_BLOCKED=1"
        );
        checked += 1;
    }
    assert!(checked > 0, "no fixture available");
}
