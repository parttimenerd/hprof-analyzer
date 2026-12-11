//! `--perf-report <path>`: one timeline of phase markers and RSS probes,
//! written as JSON plus a stderr summary; nothing extra when the flag is off.

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn fixture() -> Option<String> {
    let p = format!(
        "{}/tests/fixtures/dump_4_philosophers.hprof",
        env!("CARGO_MANIFEST_DIR")
    );
    match std::fs::metadata(&p) {
        Ok(m) if m.len() >= 1024 => Some(p),
        _ => None, // unhydrated LFS pointer
    }
}

#[test]
fn perf_report_writes_a_timeline_with_phases_and_peak() {
    let Some(dump) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let perf = dir.path().join("perf.json");
    let out = Command::new(BIN)
        .arg(&dump)
        .arg(dir.path().join("r.json"))
        .args(["--format", "json", "--perf-report"])
        .arg(&perf)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("── perf report"),
        "summary on stderr:\n{stderr}"
    );

    let r: serde_json::Value = serde_json::from_slice(&std::fs::read(&perf).unwrap()).unwrap();
    let steps = r["steps"].as_array().unwrap();
    assert!(steps.len() > 20, "{} steps", steps.len());
    let total = r["total_s"].as_f64().unwrap();
    let sum: f64 = steps.iter().map(|s| s["dur_s"].as_f64().unwrap()).sum();
    assert!(
        (sum - total).abs() < 0.05,
        "step durations ({sum}) add up to the total ({total})"
    );
    assert!(r["peak_rss_mb"].as_u64().unwrap() > 0);
    assert!(r["peak_set_by"].is_string());
    // The main phases appear as groups (from both timing markers and RSS probes).
    let groups: Vec<&str> = r["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["group"].as_str().unwrap())
        .collect();
    for g in ["pass1", "pass2", "dominator", "build_model"] {
        assert!(groups.contains(&g), "group {g} in {groups:?}");
    }
    for s in steps {
        let share = s["cpu_share"].as_f64().unwrap();
        assert!((0.0..=64.0).contains(&share), "cpu_share {share}");
    }
}

#[test]
fn without_the_flag_there_is_no_perf_output() {
    let Some(dump) = fixture() else { return };
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .arg(&dump)
        .arg(dir.path().join("r.json"))
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("perf report"));
}
