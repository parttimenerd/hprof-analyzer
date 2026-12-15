//! Dumps that are still being written while they are analyzed.
//!
//! Every pass re-reads the dump. A JVM writing a multi-GB dump takes minutes
//! and writes under the final file name, so a watcher can start the analyzer
//! on a growing file; later passes then see more data than earlier ones
//! (likely cause of the v0.3.5 field crash `index out of bounds: the len is N
//! but the index is N`, and of a v0.3.5 hang in the gzip decoder).
//!
//! The analyzer must detect the change, wait until the file is stable, and
//! restart — and the restarted result must equal a clean analysis of the
//! finished file. The file is grown from inside the analysis (via the
//! progress callback), so each test changes the dump at a known point in the
//! pipeline instead of racing a writer thread.

use hprof_analyzer::{AnalyzeOptions, HprofSource};
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[path = "common/heap_builder.rs"]
mod heap_builder;

/// The wait/restart tuning is process-wide (environment), so tests that
/// depend on specific values must not overlap.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn set_wait(quiet_ms: u64, max_ms: u64) {
    // SAFETY: serialized by ENV_LOCK; nothing else in this test binary reads
    // or writes these variables concurrently.
    unsafe {
        std::env::set_var("HPROF_DUMP_STABLE_QUIET_MS", quiet_ms.to_string());
        std::env::set_var("HPROF_DUMP_STABLE_MAX_MS", max_ms.to_string());
    }
}

/// A small but non-trivial dump: a linked-list chain with real references,
/// statics and a GC root, so retained sizes and leak suspects are populated.
fn dump_bytes() -> Vec<u8> {
    let mut b = heap_builder::HeapBuilder::new();
    heap_builder::build_linked_list_chain(&mut b);
    b.build()
}

/// A valid trailing STRING_IN_UTF8 record (8-byte ids): appending it changes
/// the file's size and mtime without changing what the dump contains.
fn trailing_string_record() -> Vec<u8> {
    let text = b"appended while the analyzer was running";
    let mut r = vec![0x01u8];
    r.extend_from_slice(&0u32.to_be_bytes());
    r.extend_from_slice(&((8 + text.len()) as u32).to_be_bytes());
    r.extend_from_slice(&0x7777_7777u64.to_be_bytes());
    r.extend_from_slice(text);
    r
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

fn append(path: &std::path::Path, bytes: &[u8]) {
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
    f.sync_all().unwrap();
}

fn report_json(r: &hprof_analyzer::report::Report) -> serde_json::Value {
    let mut v = serde_json::to_value(r).unwrap();
    v.as_object_mut().unwrap().remove("generated"); // wall-clock timestamp
    v
}

/// Analyze `path` in-process; the first time the progress callback reports
/// `phase`, append `growth` to the file (the "JVM" is still writing).
/// Returns the report and how many times `phase` was reached (= attempts).
fn analyze_growing(
    path: &std::path::Path,
    phase: &str,
    growth: &[u8],
) -> std::io::Result<(serde_json::Value, usize)> {
    analyze_growing_with(path, phase, growth, false).map(|(r, n)| (r.unwrap(), n))
}

/// As [`analyze_growing`]; with `every_attempt` the file grows on EVERY
/// attempt (a writer that never finishes). Returns the attempt count even
/// when the analysis fails.
fn analyze_growing_with(
    path: &std::path::Path,
    phase: &str,
    growth: &[u8],
    every_attempt: bool,
) -> std::io::Result<(Option<serde_json::Value>, usize)> {
    let src = HprofSource::path(path.to_string_lossy().into_owned());
    let mut hits = 0usize;
    let mut cb = |p: &str, _f: f32| {
        if p == phase {
            hits += 1;
            if hits == 1 || every_attempt {
                append(path, growth);
            }
        }
    };
    let r =
        hprof_analyzer::analyze_to_report_with_progress(&src, &AnalyzeOptions::default(), &mut cb);
    match r {
        Ok((report, _)) => Ok((Some(report_json(&report)), hits)),
        Err(e) if every_attempt => Err(std::io::Error::other(format!("{hits}|{e}"))),
        Err(e) => Err(e),
    }
}

/// JSON paths at which two reports differ (for readable failures).
fn json_diff(a: &serde_json::Value, b: &serde_json::Value) -> Vec<String> {
    fn walk(p: &str, a: &serde_json::Value, b: &serde_json::Value, out: &mut Vec<String>) {
        use serde_json::Value::*;
        match (a, b) {
            (Object(x), Object(y)) => {
                for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                    walk(
                        &format!("{p}/{k}"),
                        x.get(k).unwrap_or(&Null),
                        y.get(k).unwrap_or(&Null),
                        out,
                    );
                }
            }
            (Array(x), Array(y)) if x.len() == y.len() => {
                for (i, (u, v)) in x.iter().zip(y).enumerate() {
                    walk(&format!("{p}/{i}"), u, v, out);
                }
            }
            // A cache round-trip can move a derived float by one ULP.
            (Number(x), Number(y))
                if x.as_f64().zip(y.as_f64()).is_some_and(|(x, y)| {
                    (x - y).abs() <= 1e-12 * x.abs().max(y.abs()).max(1.0)
                }) => {}
            _ if a != b => out.push(format!("{p}: {a} != {b}")),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk("", a, b, &mut out);
    out
}

fn clean_analysis(path: &std::path::Path) -> serde_json::Value {
    let src = HprofSource::path(path.to_string_lossy().into_owned());
    let (report, _) =
        hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default()).unwrap();
    report_json(&report)
}

#[test]
fn plain_dump_growing_mid_analysis_restarts_and_matches_clean_run() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(200, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("growing.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();

    let t0 = Instant::now();
    // Grow the file after pass 1 has read it: pass 2's open sees a different file.
    let (report, attempts) = analyze_growing(&path, "pass1", &trailing_string_record()).unwrap();
    assert_eq!(attempts, 2, "exactly one restart");
    assert!(
        t0.elapsed() >= Duration::from_millis(200),
        "waited for the quiet period"
    );
    assert_eq!(
        report,
        clean_analysis(&path),
        "restarted result == clean analysis of final file"
    );
}

#[test]
fn growth_during_the_last_pass_is_caught_by_the_final_check() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(200, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("late.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();

    // "retained" is the last progress phase: no later pass re-opens the
    // file, so only the end-of-analysis check can notice this change.
    let (report, attempts) = analyze_growing(&path, "retained", &trailing_string_record()).unwrap();
    assert_eq!(attempts, 2, "the final check triggered a restart");
    assert_eq!(report, clean_analysis(&path));
}

#[test]
fn truncated_gzip_still_being_written_restarts_on_the_complete_stream() {
    // The customer case: a .hprof.gz analyzed while the JVM was writing it.
    // The first attempt reads a cut-off gzip stream (lenient: partial data),
    // then the rest of the stream arrives.
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(200, 20_000);
    let full_plain = dump_bytes();
    let gz = gzip(&full_plain);
    let cut = gz.len() / 2;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("growing.hprof.gz");
    std::fs::write(&path, &gz[..cut]).unwrap();

    let (report, attempts) = analyze_growing(&path, "pass1", &gz[cut..]).unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        gz,
        "file now holds the complete stream"
    );
    assert_eq!(report, clean_analysis(&path));
    assert!(
        !report["truncated_input"].as_bool().unwrap_or(false),
        "the restarted run saw the whole stream, not the truncated one"
    );
}

#[test]
fn cached_analysis_discards_the_partial_cache_and_restarts() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(200, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cached.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();
    let growth = trailing_string_record();

    let mut stages: Vec<String> = Vec::new();
    let mut grown = false;
    let session = hprof_analyzer::analyze_with_cache(
        &path,
        &AnalyzeOptions::default(),
        hprof_analyzer::cache::CacheMode::Full,
        |stage| {
            stages.push(stage.to_string());
            // pass1.bin has been written to the cache by the time later
            // stages run; grow the file once, after that.
            if !grown && stage != "pass1" {
                grown = true;
                append(&path, &growth);
            }
        },
    )
    .unwrap();
    assert!(grown, "the file was grown mid-analysis");
    assert_eq!(
        stages.iter().filter(|s| *s == "pass2").count(),
        2,
        "pass 2 ran once per attempt, i.e. exactly one restart: {stages:?}"
    );
    let cached = report_json(&session.report);
    assert_eq!(
        cached,
        clean_analysis(&path),
        "cached report == clean analysis of final file"
    );

    // A second load is served from the (rebuilt) cache and agrees too.
    let again = hprof_analyzer::analyze_with_cache(
        &path,
        &AnalyzeOptions::default(),
        hprof_analyzer::cache::CacheMode::Full,
        |_| {},
    )
    .unwrap();
    let d = json_diff(&report_json(&again.report), &cached);
    assert!(d.is_empty(), "cache reload differs:\n{}", d.join("\n"));
}

#[test]
fn dump_changing_during_every_attempt_gives_up_when_the_wait_budget_is_spent() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Recovery is bounded by time (HPROF_DUMP_STABLE_MAX_MS), not by a small
    // fixed restart count: keep waiting and retrying while the dump keeps
    // changing, then give up with the "still being written" error.
    set_wait(100, 2_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restless.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();

    let t0 = Instant::now();
    let err = analyze_growing_with(&path, "pass1", &trailing_string_record(), true)
        .expect_err("a dump that changes during every attempt must not produce a report");
    let msg = err.to_string();
    let (attempts, msg) = msg.split_once('|').unwrap();
    let attempts: u32 = attempts.parse().unwrap();
    assert!(
        (5..=21).contains(&attempts),
        "more retries than the old fixed 3, at most 1 + 20 (backstop): {attempts}"
    );
    assert!(msg.contains("changed while it was being analyzed"), "{msg}");
    assert!(msg.contains("still being written"), "{msg}");
    assert!(t0.elapsed() < Duration::from_secs(60), "no hang");
}

#[test]
fn dump_still_changing_after_the_max_wait_fails_with_a_clear_error() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(500, 1_500);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("endless.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();

    // A writer that never finishes; it runs throughout the stability wait.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (path, stop) = (path.clone(), stop.clone());
        std::thread::spawn(move || {
            let rec = trailing_string_record();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                append(&path, &rec);
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let t0 = Instant::now();
    // Grow once inside the analysis too, so the change is detected
    // deterministically regardless of the writer's timing.
    let r = analyze_growing(&path, "pass1", &trailing_string_record());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();

    let msg = r.expect_err("must not produce a report").to_string();
    assert!(
        msg.contains("still changing after"),
        "expected the max-wait error, got: {msg}"
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(1_500),
        "waited up to the max"
    );
    assert!(
        t0.elapsed() < Duration::from_secs(30),
        "and then gave up, no hang"
    );
}

#[test]
fn unchanged_dump_is_analyzed_once_without_waiting() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(5_000, 20_000); // a wait would be obvious
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stable.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();

    let t0 = Instant::now();
    let (_, attempts) = analyze_growing(&path, "never-a-phase", &[]).unwrap();
    assert_eq!(attempts, 0);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "no stability wait on an unchanged dump"
    );
}

/// End-to-end through the CLI (`hprof-analyzer <dump> <out> --format json`),
/// which has its own pipeline separate from the library entry points: start it
/// on a .hprof.gz that a writer is still producing, BEFORE the heap section
/// exists (the field case; v0.3.5 hung or crashed here, and the CLI used to
/// fail with "contains no heap objects"). Whatever the timing it must exit 0,
/// never panic or hang, and never present a partial dump as complete: either
/// it reports the finished dump (a change was seen mid-analysis → wait and
/// restart), or — when its whole run fit between two writes, which only a
/// tiny dump allows — the report is flagged `truncated_input`.
#[test]
fn cli_on_a_gzip_dump_still_being_written_waits_and_reports_the_finished_dump() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let gz = gzip(&dump_bytes());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.hprof.gz");
    // Only the first bytes exist when the analyzer starts.
    std::fs::write(&path, &gz[..gz.len().min(64)]).unwrap();

    let writer = {
        let (path, gz) = (path.clone(), gz.clone());
        std::thread::spawn(move || {
            for chunk in gz[64.min(gz.len())..].chunks(64) {
                std::thread::sleep(Duration::from_millis(40));
                append(&path, chunk);
            }
        })
    };
    let bin = env!("CARGO_BIN_EXE_hprof-analyzer");
    let out = dir.path().join("live.json");
    std::thread::sleep(Duration::from_millis(20));
    let run = std::process::Command::new(bin)
        .arg(&path)
        .arg(&out)
        .args(["--format", "json"])
        .env("HPROF_DUMP_STABLE_QUIET_MS", "800")
        .env("HPROF_DUMP_STABLE_MAX_MS", "60000")
        .output()
        .unwrap();
    writer.join().unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "analyzer failed:\n{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");

    let clean_out = dir.path().join("clean.json");
    let clean = std::process::Command::new(bin)
        .arg(&path)
        .arg(&clean_out)
        .args(["--format", "json"])
        .output()
        .unwrap();
    assert!(clean.status.success());
    let load = |p: &std::path::Path| {
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("generated");
        v
    };
    let got = load(&out);
    let d = json_diff(&got, &load(&clean_out));
    let flagged = got["truncated_input"].as_bool().unwrap_or(false);
    assert!(
        d.is_empty() || flagged,
        "CLI presented a partial dump as complete (not flagged truncated_input):\n{}",
        d.join("\n")
    );
}

/// The JVM creates the dump file, then reaches the safepoint and flushes its
/// first (gzip) block seconds later. An analyzer started in that window fails
/// on an empty/headerless file whose size has not changed YET — the failure
/// must still be treated as "still being written" (wait, then retry), not
/// reported as "does not start with the HPROF magic".
#[test]
fn empty_file_that_is_written_shortly_after_start_is_waited_for() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(800, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.hprof.gz");
    std::fs::write(&path, b"").unwrap();
    let body = gzip(&dump_bytes());
    let writer = {
        let path = path.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            append(&path, &body);
        })
    };
    let src = HprofSource::path(path.to_string_lossy().into_owned());
    let r = hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default());
    writer.join().unwrap();
    let (report, _) = r.expect("analysis waits for the first block instead of failing");
    assert_eq!(report_json(&report), clean_analysis(&path));
}

/// A genuinely broken, old file must still fail fast (no 10 s wait).
#[test]
fn broken_old_file_fails_without_waiting() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(5_000, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.hprof");
    std::fs::write(&path, b"JAVA PROFILE 1.0.2\0garbage").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let t = Instant::now();
    let src = HprofSource::path(path.to_string_lossy().into_owned());
    assert!(
        hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default()).is_err()
    );
    assert!(
        t.elapsed() < Duration::from_secs(4),
        "took {:?}",
        t.elapsed()
    );
}

/// A restarted cached analysis must not leave the discarded attempt's cache
/// dir behind: the dir is keyed by (size, mtime), so after the change the
/// partial dir has a different name than the final one (several GB on a big
/// dump, never reused, never cleaned up).
#[test]
fn cached_restart_leaves_no_orphaned_partial_cache_dir() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_wait(200, 20_000);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orphan.hprof");
    std::fs::write(&path, dump_bytes()).unwrap();
    let growth = trailing_string_record();
    let mut grown = false;
    hprof_analyzer::analyze_with_cache(
        &path,
        &AnalyzeOptions::default(),
        hprof_analyzer::cache::CacheMode::Full,
        |stage| {
            if !grown && stage != "pass1" {
                grown = true;
                append(&path, &growth);
            }
        },
    )
    .unwrap();
    assert!(grown);
    let root = hprof_analyzer::cache::CacheDir::cache_root_for(&path).unwrap();
    let dirs: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(dirs.len(), 1, "one cache dir per final dump, got {dirs:?}");
}

/// Split an HPROF into chunks that end on top-level record boundaries (the
/// header is the first chunk), so every prefix is itself a well-formed,
/// shorter HPROF — the hardest case for "is this dump finished?".
fn record_boundary_chunks(hprof: &[u8], records_per_chunk: usize) -> Vec<&[u8]> {
    let nul = hprof.iter().position(|&b| b == 0).unwrap();
    let mut cuts = vec![nul + 1 + 4 + 8]; // "JAVA PROFILE 1.0.2\0" + id_size + timestamp
    let mut p = cuts[0];
    let mut n = 0;
    while p + 9 <= hprof.len() {
        let len = u32::from_be_bytes(hprof[p + 5..p + 9].try_into().unwrap()) as usize;
        p += 9 + len;
        n += 1;
        if n % records_per_chunk == 0 && p < hprof.len() {
            cuts.push(p);
        }
    }
    let mut out = Vec::new();
    let mut start = 0;
    for &c in &cuts {
        out.push(&hprof[start..c]);
        start = c;
    }
    out.push(&hprof[start..]);
    out
}

/// The JDK writes a compressed dump (`jmap -dump:gz=…`, `-XX:HeapDumpGzipLevel`)
/// as many independent gzip members. A file that so far ends on a member
/// boundary is a VALID gzip stream of a shorter dump, and when that boundary
/// is also a record boundary nothing in the bytes says "unfinished" except the
/// missing HEAP_DUMP_END. The CLI, started while members are still being
/// appended, must report the finished dump — never the prefix as complete.
#[test]
fn cli_on_a_jdk_style_multi_member_gzip_still_being_written_reports_the_finished_dump() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let plain = dump_bytes();
    let members: Vec<Vec<u8>> = record_boundary_chunks(&plain, 2)
        .into_iter()
        .map(gzip)
        .collect();
    assert!(
        members.len() >= 4,
        "dump too small to split: {}",
        members.len()
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jdk.hprof.gz");
    // Header plus the first records exist when the analyzer starts.
    std::fs::write(&path, [members[0].clone(), members[1].clone()].concat()).unwrap();

    let writer = {
        let (path, rest) = (path.clone(), members[2..].to_vec());
        std::thread::spawn(move || {
            for m in rest {
                std::thread::sleep(Duration::from_millis(150));
                append(&path, &m);
            }
        })
    };
    let bin = env!("CARGO_BIN_EXE_hprof-analyzer");
    let out = dir.path().join("live.json");
    let run = std::process::Command::new(bin)
        .arg(&path)
        .arg(&out)
        .args(["--format", "json"])
        .env("HPROF_DUMP_STABLE_QUIET_MS", "1000")
        .env("HPROF_DUMP_STABLE_MAX_MS", "60000")
        .output()
        .unwrap();
    writer.join().unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "analyzer failed:\n{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");

    let clean_out = dir.path().join("clean.json");
    let clean = std::process::Command::new(bin)
        .arg(&path)
        .arg(&clean_out)
        .args(["--format", "json"])
        .env("HPROF_DUMP_STABLE_QUIET_MS", "0")
        .output()
        .unwrap();
    assert!(clean.status.success());
    let load = |p: &std::path::Path| {
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("generated");
        v
    };
    let got = load(&out);
    // `truncated_input` is omitted from the JSON when false.
    assert!(
        !got["truncated_input"].as_bool().unwrap_or(false),
        "reported a prefix of the dump as truncated instead of waiting for the rest\n{stderr}"
    );
    let d = json_diff(&got, &load(&clean_out));
    assert!(
        d.is_empty(),
        "report differs from the finished dump:\n{}\n{stderr}",
        d.join("\n")
    );
}
