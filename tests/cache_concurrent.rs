//! Several processes analysing the same dump at once share its disk cache
//! (`<dump>.hprof-cache/`). Cache files used to go through one fixed temp name,
//! so concurrent writers clobbered each other ("incomplete frame", "No such
//! file or directory") — seen as intermittent `cli_mcp_http` CI failures.

use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

#[test]
fn concurrent_processes_on_one_dump_all_succeed() {
    let src = format!(
        "{}/tests/fixtures/dump_4_philosophers.hprof",
        env!("CARGO_MANIFEST_DIR")
    );
    if std::fs::metadata(&src).map_or(true, |m| m.len() < 1024) {
        return; // unhydrated LFS pointer
    }
    for round in 0..3 {
        // A fresh copy: its cache starts empty, so every process writes it.
        let dir = tempfile::tempdir().unwrap();
        let dump = dir.path().join("dump.hprof");
        std::fs::copy(&src, &dump).unwrap();
        let children: Vec<_> = (0..6)
            .map(|_| {
                Command::new(BIN)
                    .args(["heap", "load"])
                    .arg(&dump)
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for (i, c) in children.into_iter().enumerate() {
            let out = c.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "round {round}, process {i} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        // And the cache they left behind is usable.
        let out = Command::new(BIN)
            .args(["heap", "summary"])
            .arg(&dump)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // No temp files left over.
        let leftovers: Vec<_> = walk(dir.path())
            .into_iter()
            // tempdir itself is named ".tmpXXXX": look at file names only.
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains(".tmp."))
            })
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }
}

fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}
