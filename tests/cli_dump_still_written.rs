//! CLI exit-code contract for dumps that are still being written.
//!
//! * A dump that keeps growing for longer than `HPROF_DUMP_STABLE_MAX_MS`
//!   makes the binary give up with exit code 75 (EX_TEMPFAIL) and a
//!   "still being written" message, so watcher scripts can retry later.
//! * A missing file fails fast with exit code 1 (no waiting for it to appear).

use std::io::Write;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[path = "common/heap_builder.rs"]
mod heap_builder;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn dump_bytes() -> Vec<u8> {
    let mut b = heap_builder::HeapBuilder::new();
    heap_builder::build_linked_list_chain(&mut b);
    b.build()
}

/// A valid trailing STRING_IN_UTF8 record (8-byte ids).
fn trailing_string_record() -> Vec<u8> {
    let text = b"appended while the analyzer was running";
    let mut r = vec![0x01u8];
    r.extend_from_slice(&0u32.to_be_bytes());
    r.extend_from_slice(&((8 + text.len()) as u32).to_be_bytes());
    r.extend_from_slice(&0x7777_7777u64.to_be_bytes());
    r.extend_from_slice(text);
    r
}

#[test]
fn dump_growing_past_the_max_wait_exits_75_with_still_being_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("growing.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();
    let out = dir.path().join("out.json");

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (path, stop) = (path.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            let rec = trailing_string_record();
            while !stop.load(Ordering::Relaxed) {
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap();
                f.write_all(&rec).unwrap();
                drop(f);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    std::thread::sleep(Duration::from_millis(50));

    let t0 = Instant::now();
    let run = Command::new(BIN)
        .arg(&path)
        .arg(&out)
        .args(["--format", "json"])
        .env("HPROF_DUMP_STABLE_QUIET_MS", "400")
        .env("HPROF_DUMP_STABLE_MAX_MS", "1500")
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();

    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(
        run.status.code(),
        Some(75),
        "expected EX_TEMPFAIL; stderr:\n{stderr}"
    );
    assert!(stderr.contains("still being written"), "stderr:\n{stderr}");
    assert!(!stderr.contains("panicked"), "stderr:\n{stderr}");
    assert!(
        elapsed < Duration::from_secs(60),
        "must give up in bounded time, took {elapsed:?}"
    );
    assert!(
        !out.exists(),
        "no report may be written for an unstable dump"
    );
}

#[test]
fn missing_file_exits_1_quickly_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("does-not-exist.hprof");
    let out = dir.path().join("out.json");
    let t0 = Instant::now();
    let run = Command::new(BIN)
        .arg(&path)
        .arg(&out)
        .args(["--format", "json"])
        // A long quiet period would show up as a long wait if the CLI waited.
        .env("HPROF_DUMP_STABLE_QUIET_MS", "20000")
        .env("HPROF_DUMP_STABLE_MAX_MS", "60000")
        .output()
        .unwrap();
    let elapsed = t0.elapsed();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.contains("no such file") || stderr.contains("No such file"),
        "stderr:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "missing file must fail fast, took {elapsed:?}"
    );
}
