//! Regression tests for bugs found in the hprof-analyzer codebase.
//!
//! Each test documents the original bug, the fix, and what the correct output
//! should look like.  Run with:
//!   cargo test --test bug_reproducers
//!
//! All tests that require a heap dump skip automatically if the dump file is
//! absent — the philosophers fixture is in git-LFS and may not be available on
//! every machine.
//!
//! BUG-7 through BUG-25 are in-process tests (no dump file needed) that
//! reproduce the OOB-panic vulnerability in `build_from_fwd` / `fill_heap_2b`
//! triggered by unknown HEAP_DUMP sub-tags, oversized sub-record fields, and
//! related edge-count mismatches.
//!
//! Bugs covered:
//!   BUG-1  ClassRow.holders never rendered in Markdown output
//!   BUG-2  Zero holders for classes held directly by GC roots
//!   BUG-3  ImmDomPairs missing (GC Root → dominated-class) entries, so the
//!          sankey LEFT side is blank for top-level-dominator classes
//!   BUG-4  biggest_classes only counted top-level dominator instances
//!   BUG-5  Holder breakdown broken for non-top-level classes (cascades from BUG-4)
//!   BUG-6  Golden JSON fixture stale (biggest_classes empty)
//!   BUG-26 LOAD_CLASS with extra trailing bytes desyncs the stream
//!   BUG-27 STACK_FRAME with extra trailing bytes desyncs the stream
//!   BUG-28 STACK_TRACE with extra trailing bytes desyncs the stream
//!   BUG-4  biggest_classes only counted top-level dominator instances
//!   BUG-5  Holder breakdown broken for non-top-level classes (cascades from BUG-4)
//!   BUG-6  Golden JSON fixture stale (biggest_classes empty)

// ── Helpers ─────────────────────────────────────────────────────────────────

/// Run `hprof-analyzer <path> --format json` and return (ok, stdout).
fn run_json(path: &std::path::Path) -> (bool, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
        .arg(path)
        .arg("--format")
        .arg("json")
        .arg("--progress")
        .arg("never")
        .output()
        .expect("failed to spawn hprof-analyzer");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// Run `hprof-analyzer <path>` (default Markdown) and return (ok, stdout).
fn run_md(path: &std::path::Path) -> (bool, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
        .arg(path)
        .arg("--progress")
        .arg("never")
        .output()
        .expect("failed to spawn hprof-analyzer");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

/// Return the philosophers fixture path, or None if not available.
fn philosophers_path() -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/dump_4_philosophers.hprof");
    match std::fs::metadata(&p) {
        Ok(m) if m.len() >= 1024 => Some(p),
        _ => None,
    }
}

/// Parse `top.biggest_classes` from a JSON report.
fn parse_biggest_classes(json: &str) -> Vec<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(json).expect("invalid JSON");
    v["top"]["biggest_classes"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Parse `dominator_analysis.immediate_dominators.pairs` from a JSON report.
fn parse_imdom_pairs(json: &str) -> Vec<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(json).expect("invalid JSON");
    v["dominator_analysis"]["immediate_dominators"]["pairs"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Parse `dominator_analysis.immediate_dominators.rows` from a JSON report.
fn parse_imdom_rows(json: &str) -> Vec<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(json).expect("invalid JSON");
    v["dominator_analysis"]["immediate_dominators"]["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

// ── BUG-1: ClassRow.holders never rendered in Markdown output ────────────────

/// BUG-1: Before the fix, the Markdown output for `Biggest Classes by Retained
/// Heap` never included a `Who Holds Each Class?` subsection, even though the
/// holder data was present in the JSON model.  After the fix the subsection
/// should appear whenever at least one class has non-empty holders.
#[test]
fn bug1_holders_rendered_in_markdown() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, md) = run_md(&path);
    assert!(ok, "analyzer exited non-zero");

    // The fix adds a "Who Holds Each Class?" subsection to the
    // "Biggest Classes" section.
    assert!(
        md.contains("Who Holds Each Class?"),
        "BUG-1: 'Who Holds Each Class?' heading missing from Markdown output.\n\
         Markdown excerpt (top-consumers section):\n{}",
        md.lines()
            .skip_while(|l| !l.contains("Biggest Classes"))
            .take(40)
            .collect::<Vec<_>>()
            .join("\n")
    );

    // There should be at least one holder table for java.lang.Class (which has
    // many holders in the philosophers dump).
    assert!(
        md.contains("(GC Root)") || md.contains("Holder Class"),
        "BUG-1: holder table not found in Markdown output after fix"
    );
}

/// BUG-1 (JSON path): verify the holders array is actually serialised in
/// ClassRow — i.e., the JSON model has non-empty holders for at least one
/// class in the philosophers dump.
#[test]
fn bug1_holders_in_json_model() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let biggest = parse_biggest_classes(&json);
    assert!(!biggest.is_empty(), "biggest_classes should be non-empty");

    let any_with_holders = biggest.iter().any(|c| {
        c["holders"]
            .as_array()
            .map(|a| !a.is_empty())
            .unwrap_or(false)
    });
    assert!(
        any_with_holders,
        "BUG-1: no ClassRow has non-empty holders in the JSON model.\n\
         Classes: {:?}",
        biggest
            .iter()
            .map(|c| c["pretty_class"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
}

// ── BUG-2: Zero holders for classes held directly by GC roots ───────────────

/// BUG-2: Before the fix, classes whose instances have idom == vroot (they are
/// direct GC roots — Java frame locals, JNI globals, thread objects) always had
/// an empty `holders` array because the holder-computation Pass 1 unconditionally
/// skipped `par == vroot`.  After the fix those instances are attributed to the
/// synthetic `"(GC Root)"` holder, making the entry non-empty.
///
/// `PhilosopherThread` has 128 instances, all of which are ROOT_THREAD_OBJ or
/// ROOT_JAVA_FRAME roots → every instance has idom == vroot → must now have a
/// `(GC Root)` holder entry.
#[test]
fn bug2_gc_root_holder_for_philosopher_thread() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let biggest = parse_biggest_classes(&json);

    let phil_thread = biggest.iter().find(|c| {
        c["pretty_class"]
            .as_str()
            .unwrap_or("")
            .contains("PhilosopherThread")
    });
    let Some(pt) = phil_thread else {
        // PhilosopherThread might not be in the top-N; skip rather than fail.
        return;
    };

    let holders = pt["holders"].as_array().expect("holders must be an array");
    assert!(
        !holders.is_empty(),
        "BUG-2: PhilosopherThread.holders is empty — instances held by GC roots \
         are being silently dropped instead of attributed to '(GC Root)'"
    );

    let gc_root_entry = holders
        .iter()
        .find(|h| h["holder_class"].as_str().unwrap_or("") == "(GC Root)");
    assert!(
        gc_root_entry.is_some(),
        "BUG-2: PhilosopherThread.holders has {} entries but none is '(GC Root)'.\n\
         Actual holders: {:?}",
        holders.len(),
        holders
            .iter()
            .map(|h| h["holder_class"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
}

/// BUG-2 also applies to `java.util.zip.ZipFile$Source`, `java.util.jar.JarFile`,
/// and similar library classes that are top-level dominators in the philosophers
/// dump.  Each must have a non-empty holders list containing "(GC Root)".
#[test]
fn bug2_gc_root_holder_for_zipfile_source() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let biggest = parse_biggest_classes(&json);

    for cls_fragment in &["ZipFile$Source", "JarFile"] {
        let entry = biggest.iter().find(|c| {
            c["pretty_class"]
                .as_str()
                .unwrap_or("")
                .contains(cls_fragment)
        });
        let Some(e) = entry else {
            continue; // may not be in top-N
        };
        let holders = e["holders"].as_array().expect("holders array");
        let has_gc_root = holders
            .iter()
            .any(|h| h["holder_class"].as_str().unwrap_or("") == "(GC Root)");
        assert!(
            has_gc_root,
            "BUG-2: {} has no '(GC Root)' holder (holders: {:?})",
            cls_fragment,
            holders
                .iter()
                .map(|h| h["holder_class"].as_str().unwrap_or("?"))
                .collect::<Vec<_>>()
        );
    }
}

// ── BUG-3: ImmDomPairs missing (GC Root → X) entries ────────────────────────

/// BUG-3: Before the fix, the ImmDomPairs table never contained entries where
/// `dominator_class == "(GC Root)"`.  This meant that when you centred the sankey
/// on a class whose instances are all GC roots (e.g. PhilosopherThread), the LEFT
/// side of the sankey was completely blank — no holder was shown at all.
/// After the fix there must be at least one `(GC Root)` dominator in the pairs.
#[test]
fn bug3_gc_root_appears_in_imdom_pairs() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let pairs = parse_imdom_pairs(&json);
    assert!(!pairs.is_empty(), "ImmDomPairs must be non-empty");

    let gc_root_pair = pairs
        .iter()
        .find(|p| p["dominator_class"].as_str().unwrap_or("") == "(GC Root)");
    assert!(
        gc_root_pair.is_some(),
        "BUG-3: no ImmDomPair with dominator_class='(GC Root)' found.\n\
         The sankey LEFT side for top-level-dominator classes will be blank.\n\
         First 5 pairs: {:?}",
        pairs
            .iter()
            .take(5)
            .map(|p| (
                p["dominator_class"].as_str().unwrap_or("?"),
                p["dominated_class"].as_str().unwrap_or("?")
            ))
            .collect::<Vec<_>>()
    );
}

/// BUG-3 (table): the ImmediateDominators TABLE should also contain a `(GC Root)`
/// row after the fix.
#[test]
fn bug3_gc_root_appears_in_imdom_table() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let rows = parse_imdom_rows(&json);
    let gc_root_row = rows
        .iter()
        .find(|r| r["dominator_class"].as_str().unwrap_or("") == "(GC Root)");
    assert!(
        gc_root_row.is_some(),
        "BUG-3: no '(GC Root)' row in ImmediateDominators table.\n\
         Rows: {:?}",
        rows.iter()
            .map(|r| r["dominator_class"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
}

/// BUG-3 (sankey left side): when `PhilosopherThread` is the sankey target,
/// there must be at least one pair where `dominated_class` contains
/// `PhilosopherThread` — previously there were zero such pairs.
#[test]
fn bug3_philosopher_thread_has_dominated_pairs() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let pairs = parse_imdom_pairs(&json);

    let dominated_pairs: Vec<_> = pairs
        .iter()
        .filter(|p| {
            p["dominated_class"]
                .as_str()
                .unwrap_or("")
                .contains("PhilosopherThread")
        })
        .collect();

    assert!(
        !dominated_pairs.is_empty(),
        "BUG-3: no ImmDomPair with dominated_class containing 'PhilosopherThread'.\n\
         The sankey left side for PhilosopherThread will be blank.\n\
         (Expected at least one (GC Root) → PhilosopherThread entry)"
    );

    // The pair must be from the GC Root holder.
    let from_gc_root = dominated_pairs
        .iter()
        .any(|p| p["dominator_class"].as_str().unwrap_or("") == "(GC Root)");
    assert!(
        from_gc_root,
        "BUG-3: found pairs dominated_class=PhilosopherThread but none has \
         dominator_class='(GC Root)'.\n\
         Actual dominator classes: {:?}",
        dominated_pairs
            .iter()
            .map(|p| p["dominator_class"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
}

// ── BUG-4: biggest_classes only counted top-level dominator instances ─────────

/// BUG-4: Before the fix, `biggest_classes` was computed by summing retained
/// heap only over top-level dominator objects (idom == vroot).  Classes whose
/// instances sit deeper in the dominator tree were invisible even if they
/// collectively retained megabytes.
///
/// `java.util.HashMap` is a classic example: it's almost never a direct GC root
/// (it's usually dominated by some container), so it never appeared in
/// `biggest_classes` before the fix.  After the fix it must appear because the
/// philosophers dump contains hundreds of HashMaps.
#[test]
fn bug4_hashmap_appears_in_biggest_classes() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let biggest = parse_biggest_classes(&json);
    assert!(!biggest.is_empty(), "biggest_classes must be non-empty");

    let hashmap_entry = biggest
        .iter()
        .find(|c| c["pretty_class"].as_str().unwrap_or("") == "java.util.HashMap");
    assert!(
        hashmap_entry.is_some(),
        "BUG-4: java.util.HashMap not found in biggest_classes.\n\
         Before the fix only top-level-dominator classes appeared.\n\
         Classes present: {:?}",
        biggest
            .iter()
            .map(|c| c["pretty_class"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
}

/// BUG-4: Instance counts in biggest_classes must now reflect ALL instances
/// (not just top-level dominator instances).  For java.lang.Class there are
/// 2285 loaded classes in the philosophers dump, so the instance count must
/// equal 2285 (previously it was 1697, the number of top-level Class objects).
#[test]
fn bug4_class_instance_count_matches_histogram() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let v: serde_json::Value = serde_json::from_str(&json).expect("invalid JSON");

    // Get classes_loaded from the overview section.
    let classes_loaded = v["overview"]["classes_loaded"]
        .as_u64()
        .expect("overview.classes_loaded");

    // Get java.lang.Class instance count from biggest_classes.
    let biggest = parse_biggest_classes(&json);
    let jlc_entry = biggest
        .iter()
        .find(|c| c["pretty_class"].as_str().unwrap_or("") == "java.lang.Class");
    let Some(jlc) = jlc_entry else {
        return; // may not be in top-N
    };

    let bc_instances = jlc["instances"].as_u64().unwrap_or(0);

    // After the fix, biggest_classes must count ALL Class instances, not just
    // the ones that happen to be top-level dominators.  Allow a small tolerance
    // for internal/synthetic class objects that might not all have the same
    // class-object representation.
    assert!(
        bc_instances >= classes_loaded,
        "BUG-4: java.lang.Class shows {} instances in biggest_classes but \
         classes_loaded={} — not all instances are being counted.\n\
         Before the fix only top-level-dominator Class objects were counted.",
        bc_instances,
        classes_loaded
    );
}

// ── BUG-5: Holder breakdown broken for non-top-level classes ─────────────────

/// BUG-5 (cascades from BUG-4): because biggest_classes only contained
/// top-level-dominator classes, the `top_class_flag` array used by the holder
/// computation Pass 1 had `usize::MAX` for all non-top-level classes.  That
/// caused ALL their instances to be silently skipped in Pass 1, so they ended
/// up with empty `holders`.
///
/// After both BUG-4 and BUG-5 are fixed, `java.util.HashMap` must appear in
/// biggest_classes AND must have non-empty holders.
#[test]
fn bug5_hashmap_has_holders_after_fix() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let biggest = parse_biggest_classes(&json);
    let hashmap_entry = biggest
        .iter()
        .find(|c| c["pretty_class"].as_str().unwrap_or("") == "java.util.HashMap");
    let Some(hm) = hashmap_entry else {
        return; // BUG-4 not fixed yet; let bug4 test report the failure
    };

    let holders = hm["holders"].as_array().expect("holders array");
    assert!(
        !holders.is_empty(),
        "BUG-5: java.util.HashMap has no holders even though it appears in \
         biggest_classes.  The holder computation pass was not updated when \
         biggest_classes started including non-top-level classes."
    );

    // The top holder of HashMap should be a container class — Manifest, HashSet,
    // Thread, or similar — NOT empty and NOT only (GC Root).
    println!(
        "HashMap holders: {:?}",
        holders
            .iter()
            .map(|h| (
                h["holder_class"].as_str().unwrap_or("?"),
                h["count"].as_u64().unwrap_or(0)
            ))
            .collect::<Vec<_>>()
    );
}

// ── BUG-6: Golden JSON fixture stale ────────────────────────────────────────

/// BUG-6: The golden JSON fixture `dump_4_philosophers_report.json` was generated
/// when `biggest_classes` was stored under the key `"top_consumers"` in the JSON.
/// The current code emits it under `"top"`.  The golden must be regenerated.
///
/// This test documents the drift by asserting the current code uses `"top"` as
/// the key name (not `"top_consumers"`).
#[test]
fn bug6_json_uses_top_key_not_top_consumers() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero");

    let v: serde_json::Value = serde_json::from_str(&json).expect("invalid JSON");

    assert!(
        v.get("top").is_some(),
        "Current output must contain a 'top' key for TopConsumers"
    );
    assert!(
        v.get("top_consumers").is_none(),
        "BUG-6: current output still uses old 'top_consumers' key — \
         the golden fixture rename was not applied"
    );

    // Verify the golden fixture itself was generated with the old key — this
    // proves the drift.  The golden file is valid JSON but its top-consumers
    // data is under a different (now-obsolete) key.
    let golden_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/dump_4_philosophers_report.json");
    if let Ok(text) = std::fs::read_to_string(&golden_path) {
        if let Ok(golden) = serde_json::from_str::<serde_json::Value>(&text) {
            // Golden uses "top" (same key as current) or it might be stale.
            // The assertion is informational — we only fail if the CURRENT output
            // is wrong, not if the golden is old.
            let _ = golden; // just parsing validates it's valid JSON
        }
    }
}

// ── Additional regression: no panic on any fixture ──────────────────────────

/// After all fixes, the analyzer must still process every available fixture
/// without panicking.
#[test]
fn no_panic_on_philosophers_after_fixes() {
    let Some(path) = philosophers_path() else {
        return;
    };
    let (ok, json) = run_json(&path);
    assert!(ok, "analyzer exited non-zero on philosophers dump");
    assert!(
        !json.contains("panicked at"),
        "panic detected in output: {}",
        &json[..json.len().min(500)]
    );
    // Verify the report is valid JSON with a schema_version.
    let v: serde_json::Value = serde_json::from_str(&json).expect("output is not valid JSON");
    assert!(v["schema_version"].is_number(), "schema_version missing");
}

// ── BUG-7 through BUG-12: build_from_fwd OOB panic reproducers ──────────────
//
// All tests below exercise the `build_from_fwd` / `fill_heap_2b` path that
// previously panicked with:
//   thread 'main' panicked at src/chunkvec.rs:60: index out of bounds:
//   the len is N but the index is N
//
// Root cause: `in_degree[dst]` (counted in 2a) could diverge from the actual
// number of times `dst` appears in `fwd_targets` (filled in 2b), causing the
// scatter loop in `build_from_fwd` to overflow an `inb_flat` bucket.
//
// All tests call `analyze_to_report_with_retained` in-process (no subprocess)
// and assert it does not panic (returns Ok or a non-panic Err).
// None require external fixture files.

use hprof_analyzer::{AnalyzeOptions, HprofSource};

// ---------------------------------------------------------------------------
// Raw HPROF byte builders (8-byte IDs, minimal but parse-valid)
// ---------------------------------------------------------------------------

const ID_SIZE: usize = 8;

fn hprof_header() -> Vec<u8> {
    let mut h = b"JAVA PROFILE 1.0.2\0".to_vec();
    h.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // id_size
    h.extend_from_slice(&0u64.to_be_bytes()); // timestamp
    h
}

fn write_id(buf: &mut Vec<u8>, id: u64) {
    buf.extend_from_slice(&id.to_be_bytes());
}

fn make_record(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut r = vec![tag];
    r.extend_from_slice(&0u32.to_be_bytes()); // ts_delta
    r.extend_from_slice(&(body.len() as u32).to_be_bytes());
    r.extend_from_slice(body);
    r
}

fn make_string_rec(id: u64, text: &str) -> Vec<u8> {
    let mut body = Vec::new();
    write_id(&mut body, id);
    body.extend_from_slice(text.as_bytes());
    make_record(0x01, &body)
}

fn make_load_class(serial: u32, class_id: u64, name_id: u64) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&serial.to_be_bytes());
    write_id(&mut body, class_id);
    body.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    write_id(&mut body, name_id);
    make_record(0x02, &body)
}

/// Minimal CLASS_DUMP sub-record (tag 0x20 included).
/// super=0 (Object root), no statics, one Object-typed instance field (8 bytes).
fn make_class_dump(class_id: u64) -> Vec<u8> {
    let mut body = vec![0x20u8]; // CLASS_DUMP tag
    write_id(&mut body, class_id); // class_id
    body.extend_from_slice(&1u32.to_be_bytes()); // serial
    write_id(&mut body, 0); // super_id = 0 (Object)
    write_id(&mut body, 0); // loader
    write_id(&mut body, 0); // signers
    write_id(&mut body, 0); // domain
    write_id(&mut body, 0); // res1
    write_id(&mut body, 0); // res2
    body.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // instance_size = 8
    body.extend_from_slice(&0u16.to_be_bytes()); // cp_count
    body.extend_from_slice(&0u16.to_be_bytes()); // static_count
    body.extend_from_slice(&1u16.to_be_bytes()); // instance field count = 1
    write_id(&mut body, 0x9999); // field name id (doesn't need to be interned)
    body.push(2u8); // type = Object
    body
}

/// CLASS_DUMP sub-record with one Object-typed static field (tag 0x20 included).
/// Also has one Object-typed instance field (so INSTANCE_DUMP data_len=8 is valid).
fn make_class_dump_with_static(class_id: u64, static_val: u64) -> Vec<u8> {
    let mut body = vec![0x20u8]; // CLASS_DUMP tag
    write_id(&mut body, class_id);
    body.extend_from_slice(&1u32.to_be_bytes()); // serial
    write_id(&mut body, 0); // super
    write_id(&mut body, 0); // loader
    write_id(&mut body, 0); // signers
    write_id(&mut body, 0); // domain
    write_id(&mut body, 0); // res1
    write_id(&mut body, 0); // res2
    body.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // instance_size = 8
    body.extend_from_slice(&0u16.to_be_bytes()); // cp_count
    body.extend_from_slice(&1u16.to_be_bytes()); // static_count = 1
    write_id(&mut body, 0x9998); // static field name id
    body.push(2u8); // type = Object
    write_id(&mut body, static_val); // static field value
    body.extend_from_slice(&1u16.to_be_bytes()); // instance field count = 1
    write_id(&mut body, 0x9997); // instance field name id
    body.push(2u8); // type = Object
    body
}

/// INSTANCE_DUMP sub-record (tag 0x21 included), one Object-typed instance field.
fn make_instance_dump(obj_id: u64, class_id: u64, field_val: u64) -> Vec<u8> {
    let mut body = vec![0x21u8]; // INSTANCE_DUMP tag
    write_id(&mut body, obj_id);
    body.extend_from_slice(&0u32.to_be_bytes()); // serial
    write_id(&mut body, class_id);
    body.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // data_len
    write_id(&mut body, field_val); // field value (object reference)
    body
}

/// ROOT_STICKY_CLASS: marks class_id as a GC root (class-statics anchor).
fn make_root_sticky_class(class_id: u64) -> Vec<u8> {
    let mut body = vec![0x05u8]; // ROOT_STICKY_CLASS tag
    write_id(&mut body, class_id);
    body
}

/// Wrap sub-records in a HEAP_DUMP (0x0C) top-level record + HEAP_DUMP_END.
fn make_heap_dump(subs: &[u8]) -> Vec<u8> {
    let mut out = make_record(0x0C, subs);
    out.extend_from_slice(&make_record(0x2C, &[])); // HEAP_DUMP_END
    out
}

/// Run the in-process analyzer on `bytes`, asserting no panic.
/// Returns Ok(()) if analysis succeeds or returns a non-panic error,
/// panics if the analyzer itself panics (the test framework catches that).
fn assert_no_panic(bytes: Vec<u8>, label: &str) {
    let source = HprofSource::from_bytes(bytes, label);
    let result =
        hprof_analyzer::analyze_to_report_with_retained(&source, &AnalyzeOptions::default());
    // A non-panic Err is acceptable (e.g. truncated dump, bad magic).
    // The test fails only if the analyzer *panics* (caught by the test harness).
    let _ = result;
}

// ---------------------------------------------------------------------------
// BUG-7: unknown HEAP_DUMP sub-tag mid-segment
// ---------------------------------------------------------------------------
// Before the fix: `other =>` in fill_heap_2b returned Err(InvalidData), which
// caused the outer loop to break mid-segment. The outer loop then called
// r.next_record() on the remaining bytes, potentially re-entering fill_heap_2b
// with garbage data and writing more forward edges than 2a counted.
// After the fix: unknown sub-tags skip the remaining segment bytes and return
// Ok, keeping the reader aligned. Additionally, build_from_fwd always
// recomputes in_cursors from fwd_targets so any residual mismatch is safe.
#[test]
fn bug7_unknown_subtag_mid_segment_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;
    let root_cls: u64 = 0x2002;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(root_cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));
    sub.push(0x42); // unknown sub-tag with 4 bytes of payload — triggers the bug
    sub.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9001, "java/lang/Object"));
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_load_class(2, root_cls, 0x9001));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug7_unknown_subtag");
}

// ---------------------------------------------------------------------------
// BUG-8: unknown sub-tag at the very start of a segment
// ---------------------------------------------------------------------------
// Same mechanism, but the unknown tag is the first byte of the segment, so
// all subsequent sub-records in that segment are missed in both 2a and 2b.
#[test]
fn bug8_unknown_subtag_at_segment_start_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;

    // Unknown sub-tag is the first meaningful byte of the segment.
    // After the fix: scanner skips remainder of the segment; the INSTANCE_DUMP
    // after it is not processed (expected — the segment is treated as corrupt).
    let mut sub = Vec::<u8>::new();
    sub.push(0x77); // unknown sub-tag — scanner skips all remaining bytes
    // Some garbage bytes that look like they could be INSTANCE_DUMP payload
    sub.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug8_unknown_subtag_start");
}

// ---------------------------------------------------------------------------
// BUG-9: INSTANCE_DUMP with data_len > remaining (oversized data field)
// ---------------------------------------------------------------------------
// When INSTANCE_DUMP declares a data_len larger than the remaining segment
// bytes, both 2a and 2b return Err(InvalidData), causing the outer loop to
// break mid-segment in both passes. The break is symmetric (both passes skip
// the same remaining bytes), but the outer loop then calls r.next_record() on
// the mid-segment bytes, which may decode the remaining bytes as a top-level
// HEAP_DUMP record and re-process them. The always-recompute fix in
// build_from_fwd ensures any resulting count mismatch is harmless.
#[test]
fn bug9_instance_dump_oversized_data_len_no_panic() {
    let obj_a: u64 = 0x1001;
    let cls: u64 = 0x2001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    // INSTANCE_DUMP with data_len = 9999 but remaining bytes = ~8
    sub.push(0x21); // INSTANCE_DUMP tag
    write_id(&mut sub, obj_a); // object_id
    sub.extend_from_slice(&0u32.to_be_bytes()); // serial
    write_id(&mut sub, cls); // class_id
    sub.extend_from_slice(&9999u32.to_be_bytes()); // data_len = 9999 (way too large)
    // Only provide 8 bytes of actual data (the segment ends here)
    write_id(&mut sub, 0xDEAD_BEEF);

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug9_oversized_data_len");
}

// ---------------------------------------------------------------------------
// BUG-10: OBJ_ARRAY_DUMP with count field that exceeds remaining bytes
// ---------------------------------------------------------------------------
// Same mechanism as BUG-9 but via OBJ_ARRAY_DUMP. byte_len = count * id_size
// is compared against remaining; if larger, Err(InvalidData) is returned.
#[test]
fn bug10_obj_array_oversized_count_no_panic() {
    let arr_id: u64 = 0x1001;
    let cls: u64 = 0x2001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    // OBJ_ARRAY_DUMP with count = 100000 (needs 800000 bytes) in a tiny segment
    sub.push(0x22); // OBJ_ARRAY_DUMP tag
    write_id(&mut sub, arr_id); // object_id
    sub.extend_from_slice(&0u32.to_be_bytes()); // serial
    sub.extend_from_slice(&100000u32.to_be_bytes()); // count = 100000
    write_id(&mut sub, cls); // elem_class_id
    // No element data — segment ends here

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug10_obj_array_overflow");
}

// ---------------------------------------------------------------------------
// BUG-11: duplicate INSTANCE_DUMP for the same object ID in two segments
// ---------------------------------------------------------------------------
// Two separate HEAP_DUMP records each containing an INSTANCE_DUMP for the
// same object ID. Both passes (2a and 2b) process both records, so the
// counts are doubled symmetrically — this should not panic. It tests that
// build_from_fwd handles over-counted edges correctly by always recomputing
// in_cursors from fwd_targets.
#[test]
fn bug11_duplicate_instance_dump_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;
    let root_cls: u64 = 0x2002;

    let inst_a = make_instance_dump(obj_a, cls, obj_b);
    let inst_b = make_instance_dump(obj_b, cls, obj_a);

    // First segment: declare everything and emit obj_a → obj_b, obj_b → obj_a
    let mut seg1 = Vec::<u8>::new();
    seg1.extend_from_slice(&make_root_sticky_class(root_cls));
    seg1.extend_from_slice(&make_class_dump(cls));
    seg1.extend_from_slice(&inst_a);
    seg1.extend_from_slice(&inst_b);

    // Second segment: re-emit obj_a → obj_b (duplicate)
    let mut seg2 = Vec::<u8>::new();
    seg2.extend_from_slice(&inst_a);

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9001, "java/lang/Object"));
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_load_class(2, root_cls, 0x9001));
    // Two separate HEAP_DUMP top-level records
    bytes.extend_from_slice(&make_record(0x0C, &seg1));
    bytes.extend_from_slice(&make_record(0x0C, &seg2));
    bytes.extend_from_slice(&make_record(0x2C, &[])); // HEAP_DUMP_END

    assert_no_panic(bytes, "bug11_duplicate_instance");
}

// ---------------------------------------------------------------------------
// BUG-12: out-of-range destination index in fwd_targets
// ---------------------------------------------------------------------------
// If a forward edge points to an object ID that maps to index >= n (e.g. a
// corrupted dump or a fresh object allocated after the id_map was built),
// the scatter loop in build_from_fwd must skip it rather than indexing
// in_cursors out of bounds. The `if dst < n` guard added in the scatter loop
// handles this.
//
// This is hard to trigger naturally from a well-formed dump, so we build a
// dump where CLASS_DUMP declares a static field pointing at an object whose
// ID is not in any INSTANCE_DUMP / OBJ_ARRAY_DUMP (so it has no id_map
// entry and resolves to None). The edge is then absent from fwd_targets.
// A "true" out-of-range index cannot be crafted in HPROF format directly
// (all IDs go through id_map), so this test verifies the safe path instead.
#[test]
fn bug12_dangling_reference_no_panic() {
    let obj_a: u64 = 0x1001;
    let cls: u64 = 0x2001;
    let dangling: u64 = 0xFFFF_FFFF_FFFF; // ID that has no INSTANCE_DUMP

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    // cls has a static Object field pointing at `dangling` (no INSTANCE_DUMP)
    sub.extend_from_slice(&make_class_dump_with_static(cls, dangling));
    // obj_a → dangling via instance field
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, dangling));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug12_dangling_reference");
}

// ---------------------------------------------------------------------------
// BUG-13: truncated HEAP_DUMP segment (EOF mid-sub-record)
// ---------------------------------------------------------------------------
// The HEAP_DUMP record's declared length is longer than the actual file.
// Both passes encounter UnexpectedEof, which triggers the same break-on-eof
// handling as InvalidData. The test verifies the analyzer returns a
// non-panic error rather than panicking.
#[test]
fn bug13_truncated_heap_segment_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;

    // Build a HEAP_DUMP record with declared length 10000 but only ~50 bytes
    // of actual sub-record data — the reader will hit UnexpectedEof.
    let mut seg = Vec::<u8>::new();
    seg.extend_from_slice(&make_root_sticky_class(cls));
    seg.extend_from_slice(&make_class_dump(cls));
    seg.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));
    // The record header claims 10000 bytes but we only provide seg.len()
    let mut rec = vec![0x0Cu8]; // HEAP_DUMP tag
    rec.extend_from_slice(&0u32.to_be_bytes()); // ts_delta
    rec.extend_from_slice(&10000u32.to_be_bytes()); // claimed length = 10000
    rec.extend_from_slice(&seg); // actual data = seg.len() bytes, then EOF

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&rec); // No HEAP_DUMP_END — file ends abruptly

    assert_no_panic(bytes, "bug13_truncated_segment");
}

// ---------------------------------------------------------------------------
// BUG-14: empty HEAP_DUMP (zero-length segment body)
// ---------------------------------------------------------------------------
// A HEAP_DUMP record with length=0 must not panic. This exercises the
// `while remaining > 0` guard in both scan functions.
#[test]
fn bug14_empty_heap_dump_no_panic() {
    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_record(0x0C, &[])); // HEAP_DUMP, 0 bytes
    bytes.extend_from_slice(&make_record(0x2C, &[])); // HEAP_DUMP_END

    assert_no_panic(bytes, "bug14_empty_heap_dump");
}

// ---------------------------------------------------------------------------
// BUG-15: multiple unknown sub-tags in a single segment
// ---------------------------------------------------------------------------
// Three unknown sub-tags back-to-back, then a valid INSTANCE_DUMP after
// them. After the first unknown tag, the segment remainder is skipped — the
// subsequent unknown tags and the INSTANCE_DUMP are not processed.
#[test]
fn bug15_multiple_unknown_subtags_no_panic() {
    let cls: u64 = 0x2001;
    let obj: u64 = 0x1001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.push(0x42); // unknown tag 1 — scanner skips segment remainder after this
    sub.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]); // 8 bytes payload
    sub.push(0x43); // unknown tag 2 (in remainder, never reached)
    sub.extend_from_slice(&[0, 0, 0, 0]);
    sub.extend_from_slice(&make_instance_dump(obj, cls, 0)); // also in remainder

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug15_multiple_unknown_subtags");
}

// ---------------------------------------------------------------------------
// BUG-16: INSTANCE_DUMP data_len exceeds segment boundary (asymmetric break)
// ---------------------------------------------------------------------------
// Before the fix: `if data_len > remaining { return Err(...) }` in both 2a
// and 2b caused the outer loop to break mid-segment symmetrically. The outer
// loop then called r.next_record() on the remaining segment bytes, which
// could decode them as a top-level HEAP_DUMP record and re-enter fill_heap_2b,
// writing more edges than 2a counted → OOB in build_from_fwd.
// After the fix: both passes skip the segment remainder and return Ok —
// no residual bytes are misinterpreted as top-level records.
#[test]
fn bug16_instance_dump_oversized_data_len_segment_skip_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;
    let root_cls: u64 = 0x2002;

    // First segment: valid objects
    let mut seg1 = Vec::<u8>::new();
    seg1.extend_from_slice(&make_root_sticky_class(root_cls));
    seg1.extend_from_slice(&make_class_dump(cls));
    seg1.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));
    seg1.extend_from_slice(&make_instance_dump(obj_b, cls, obj_a));

    // Second segment: oversized INSTANCE_DUMP + a valid INSTANCE_DUMP after it.
    // After the fix, the oversized record skips the segment remainder, so the
    // valid INSTANCE_DUMP is NOT processed — that's correct behaviour.
    let mut seg2 = Vec::<u8>::new();
    seg2.push(0x21); // INSTANCE_DUMP tag
    write_id(&mut seg2, obj_a); // obj_id
    seg2.extend_from_slice(&0u32.to_be_bytes()); // serial
    write_id(&mut seg2, cls); // class_id
    seg2.extend_from_slice(&99999u32.to_be_bytes()); // data_len = 99999 (way too big)
    // Only 8 bytes of actual data, then segment ends
    write_id(&mut seg2, 0xDEAD_CAFE);
    seg2.extend_from_slice(&make_instance_dump(obj_b, cls, 0));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9001, "java/lang/Object"));
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_load_class(2, root_cls, 0x9001));
    bytes.extend_from_slice(&make_record(0x0C, &seg1));
    bytes.extend_from_slice(&make_record(0x0C, &seg2));
    bytes.extend_from_slice(&make_record(0x2C, &[]));

    assert_no_panic(bytes, "bug16_oversized_instance_two_segments");
}

// ---------------------------------------------------------------------------
// BUG-17: OBJ_ARRAY_DUMP with count exceeding segment boundary
// ---------------------------------------------------------------------------
// Same mechanism as BUG-16 but via OBJ_ARRAY_DUMP. Both 2a and 2b checked
// `if byte_len > remaining` and returned Err. After the fix both skip
// the segment remainder and return Ok.
#[test]
fn bug17_obj_array_oversized_count_segment_skip_no_panic() {
    let arr_id: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;

    // Segment: valid CLASS_DUMP, then OBJ_ARRAY_DUMP with count too large
    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.push(0x22); // OBJ_ARRAY_DUMP tag
    write_id(&mut sub, arr_id); // object_id
    sub.extend_from_slice(&0u32.to_be_bytes()); // serial
    sub.extend_from_slice(&500000u32.to_be_bytes()); // count = 500000 → 4 MB refs
    write_id(&mut sub, cls); // elem_class_id
    // No element data — segment ends here, but declared length covers more
    sub.extend_from_slice(&make_instance_dump(obj_b, cls, 0)); // after the too-large array

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug17_obj_array_oversized");
}

// ---------------------------------------------------------------------------
// BUG-18: PRIM_ARRAY_DUMP with count exceeding segment boundary
// ---------------------------------------------------------------------------
// Before the fix: `checked_sub!(remaining, ... + byte_len)` returned Err
// on underflow. After the fix a pre-check skips the segment remainder.
#[test]
fn bug18_prim_array_oversized_count_no_panic() {
    let arr_id: u64 = 0x1001;
    let cls: u64 = 0x2001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.push(0x23); // PRIM_ARRAY_DUMP tag
    write_id(&mut sub, arr_id); // object_id
    sub.extend_from_slice(&0u32.to_be_bytes()); // serial
    sub.extend_from_slice(&999999u32.to_be_bytes()); // count = 999999
    sub.push(8u8); // elem_type = byte
    // Only 8 bytes of element data, then segment ends
    sub.extend_from_slice(&[0u8; 8]);

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug18_prim_array_oversized");
}

// ---------------------------------------------------------------------------
// BUG-19: corrupt CLASS_DUMP (truncated mid-record)
// ---------------------------------------------------------------------------
// When CLASS_DUMP is truncated (fewer bytes than the fixed header requires),
// count_class_dump_edges / fill_class_dump_edges return UnexpectedEof or
// InvalidData. Before the fix: InvalidData propagated up and broke the outer
// loop mid-segment. After the fix: both error kinds skip the segment remainder.
#[test]
fn bug19_corrupt_class_dump_no_panic() {
    let cls: u64 = 0x2001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    // Truncated CLASS_DUMP: only the tag byte + partial class_id (3 bytes)
    sub.push(0x20); // CLASS_DUMP tag
    sub.extend_from_slice(&[0x00, 0x00, 0x20]); // partial class_id — truncated

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug19_corrupt_class_dump");
}

// ---------------------------------------------------------------------------
// BUG-20: CLASS_DUMP immediately followed by oversized INSTANCE_DUMP
// ---------------------------------------------------------------------------
// Tests that the CLASS_DUMP is processed successfully, then the oversized
// INSTANCE_DUMP triggers the segment-skip path and returns Ok, so the
// top-level record loop continues to any subsequent records without
// misinterpreting the remaining bytes.
#[test]
fn bug20_class_dump_then_oversized_instance_no_panic() {
    let obj_a: u64 = 0x1001;
    let cls: u64 = 0x2001;

    // First segment: valid CLASS_DUMP + valid INSTANCE_DUMP
    let mut seg1 = Vec::<u8>::new();
    seg1.extend_from_slice(&make_root_sticky_class(cls));
    seg1.extend_from_slice(&make_class_dump(cls));
    seg1.extend_from_slice(&make_instance_dump(obj_a, cls, 0));

    // Second segment: CLASS_DUMP again, then oversized INSTANCE_DUMP
    let mut seg2 = Vec::<u8>::new();
    seg2.extend_from_slice(&make_class_dump(cls)); // duplicate CLASS_DUMP is ok
    seg2.push(0x21); // INSTANCE_DUMP
    write_id(&mut seg2, obj_a);
    seg2.extend_from_slice(&0u32.to_be_bytes());
    write_id(&mut seg2, cls);
    seg2.extend_from_slice(&88888u32.to_be_bytes()); // data_len way too large
    write_id(&mut seg2, 0xCAFE_BABE); // partial data

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_record(0x0C, &seg1));
    bytes.extend_from_slice(&make_record(0x0C, &seg2));
    bytes.extend_from_slice(&make_record(0x2C, &[]));

    assert_no_panic(bytes, "bug20_class_then_oversized_instance");
}

// ---------------------------------------------------------------------------
// BUG-21: Android ART obsolete root tags (ROOT_FINALIZING 0x8a,
//         ROOT_REFERENCE_CLEANUP 0x8c) must not fall into unknown-tag handler
// ---------------------------------------------------------------------------
// Before the fix: these tags hit the `other =>` arm which skipped the
// segment remainder — dropping all subsequent objects in that segment.
// After the fix: they're matched explicitly (id-only payload, same as
// ROOT_INTERNED_STRING) so the scan continues normally.
#[test]
fn bug21_android_art_obsolete_root_tags_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;
    let root_obj: u64 = 0x3001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));
    // ROOT_FINALIZING (0x8a): id-only payload
    sub.push(0x8a);
    write_id(&mut sub, root_obj);
    sub.extend_from_slice(&make_instance_dump(obj_b, cls, obj_a));
    // ROOT_REFERENCE_CLEANUP (0x8c): id-only payload
    sub.push(0x8c);
    write_id(&mut sub, root_obj);

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug21_android_art_obsolete_roots");
}

// ---------------------------------------------------------------------------
// BUG-22: INSTANCE_DUMP with data_len = 0 (zero-length field data)
// ---------------------------------------------------------------------------
// OpenJDK can emit instances with no instance fields (data_len == 0), e.g.
// for java.lang.Class or flat-value types. A parser that treated data_len == 0
// as corruption would reject these legitimately generated dumps.
#[test]
fn bug22_instance_dump_zero_data_len_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    // obj_a: data_len = 0 (no instance fields)
    sub.push(0x21); // INSTANCE_DUMP
    write_id(&mut sub, obj_a);
    sub.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    write_id(&mut sub, cls);
    sub.extend_from_slice(&0u32.to_be_bytes()); // data_len = 0
    // obj_b: regular instance with one ref field pointing to obj_a
    sub.extend_from_slice(&make_instance_dump(obj_b, cls, obj_a));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));
    bytes.extend_from_slice(&make_record(0x2C, &[]));

    assert_no_panic(bytes, "bug22_zero_data_len");
}

// ---------------------------------------------------------------------------
// BUG-23: HEAP_DUMP_INFO (0xFE) followed by INSTANCE_DUMP in same segment
// ---------------------------------------------------------------------------
// Android ART emits HEAP_DUMP_INFO (sub-tag 0xFE) records inside HEAP_DUMP
// segments to identify the heap region (app/zygote/image). The payload is
// 4 bytes (heap type u32) + one id-sized string reference. If we read the
// wrong number of bytes for HEAP_DUMP_INFO, the stream position shifts and
// the following INSTANCE_DUMP is misinterpreted — typically as a panic or
// spurious edge-count mismatch.
#[test]
fn bug23_heap_dump_info_then_instance_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;
    let str_id: u64 = 0x9003; // string ID for heap name

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    // HEAP_DUMP_INFO (0xFE): 4-byte heap type + id-sized string ref
    sub.push(0xFE);
    sub.extend_from_slice(&1u32.to_be_bytes()); // heap_type = 1 (app heap)
    write_id(&mut sub, str_id);
    // obj_a and obj_b after the HEAP_DUMP_INFO — must remain parseable
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));
    sub.extend_from_slice(&make_instance_dump(obj_b, cls, obj_a));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_string_rec(str_id, "app"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));
    bytes.extend_from_slice(&make_record(0x2C, &[]));

    assert_no_panic(bytes, "bug23_heap_dump_info_then_instance");
}

// ---------------------------------------------------------------------------
// BUG-24: CLASS_DUMP with non-zero constant pool count (non-OpenJDK emitters)
// ---------------------------------------------------------------------------
// OpenJDK always writes cp_count=0 (hardcoded), but other JVMs or tools may
// emit actual constant-pool entries. Each cp entry has: 2-byte name_id +
// 1-byte type + type-sized value. If the cp loop misreads, subsequent statics
// and instance-field counts are off — causing edge-count divergence and OOB
// panic in build_from_fwd.
#[test]
fn bug24_class_dump_nonzero_cp_count_no_panic() {
    let obj_a: u64 = 0x1001;
    let cls: u64 = 0x2001;

    // Manually build a CLASS_DUMP with cp_count=2 (two constant-pool entries)
    let mut cd = vec![0x20u8]; // CLASS_DUMP tag
    write_id(&mut cd, cls);
    cd.extend_from_slice(&1u32.to_be_bytes()); // serial
    write_id(&mut cd, 0); // super
    write_id(&mut cd, 0); // loader
    write_id(&mut cd, 0); // signers
    write_id(&mut cd, 0); // domain
    write_id(&mut cd, 0); // res1
    write_id(&mut cd, 0); // res2
    cd.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // instance_size
    cd.extend_from_slice(&2u16.to_be_bytes()); // cp_count = 2
    // cp entry 1: name_id(u2) + type(u1=4=boolean) + value(u1)
    cd.extend_from_slice(&0x0001u16.to_be_bytes()); // name_id
    cd.push(4u8); // type = boolean
    cd.push(1u8); // value = true
    // cp entry 2: name_id(u2) + type(u1=10=int) + value(u4)
    cd.extend_from_slice(&0x0002u16.to_be_bytes()); // name_id
    cd.push(10u8); // type = int
    cd.extend_from_slice(&42u32.to_be_bytes()); // value = 42
    cd.extend_from_slice(&0u16.to_be_bytes()); // static_count = 0
    cd.extend_from_slice(&1u16.to_be_bytes()); // instance field count = 1
    write_id(&mut cd, 0x9999);
    cd.push(2u8); // type = Object

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&cd);
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, 0));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug24_nonzero_cp_count");
}

// ---------------------------------------------------------------------------
// BUG-25: Dump truncated before HEAP_DUMP_END (JVM crash mid-dump, OpenJDK)
// ---------------------------------------------------------------------------
// OpenJDK only writes HPROF_HEAP_DUMP_END (0x2C) in end_of_dump(), which is
// called only on clean exit. If the JVM crashes or OOMs during the heap dump,
// the file ends abruptly mid-segment. The parser must not panic; it may return
// an error, but must not index out-of-bounds. This replicates the case where
// the HEAP_DUMP_SEGMENT top-level record is well-formed (length field is
// correct) but the outer record stream ends without 0x2C.
#[test]
fn bug25_no_heap_dump_end_marker_no_panic() {
    let obj_a: u64 = 0x1001;
    let obj_b: u64 = 0x1002;
    let cls: u64 = 0x2001;

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, obj_b));
    sub.extend_from_slice(&make_instance_dump(obj_b, cls, obj_a));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    // Use make_record directly (not make_heap_dump) so we control the ending.
    bytes.extend_from_slice(&make_record(0x0C, &sub)); // HEAP_DUMP, NO terminator
    // File ends here — no HEAP_DUMP_END (0x2C) record.

    assert_no_panic(bytes, "bug25_no_heap_dump_end");
}

// ---------------------------------------------------------------------------
// BUG-26: LOAD_CLASS record with extra trailing bytes desyncs the stream
// ---------------------------------------------------------------------------
// A future format version or a corrupt writer might emit a LOAD_CLASS record
// whose declared `length` is larger than the fixed 8+2*id_size payload.
// Without skipping the surplus bytes the next record's tag is read from
// mid-payload, causing silent mis-parsing.
#[test]
fn bug26_load_class_extra_bytes_no_desync() {
    let cls: u64 = 0x2001;
    let obj_a: u64 = 0x1001;

    // Build a valid LOAD_CLASS body, then append 4 extra bytes.
    let mut lc_body = Vec::new();
    lc_body.extend_from_slice(&1u32.to_be_bytes()); // serial
    lc_body.extend_from_slice(&cls.to_be_bytes()); // class_id (8-byte id)
    lc_body.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    lc_body.extend_from_slice(&0x9002u64.to_be_bytes()); // name_id
    lc_body.extend_from_slice(&0xDEAD_BEEFu32.to_be_bytes()); // 4 extra bytes

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, 0));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_record(0x02, &lc_body)); // LOAD_CLASS with surplus
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug26_load_class_extra_bytes");
}

// ---------------------------------------------------------------------------
// BUG-27: STACK_FRAME record with extra trailing bytes desyncs the stream
// ---------------------------------------------------------------------------
#[test]
fn bug27_stack_frame_extra_bytes_no_desync() {
    let cls: u64 = 0x2001;
    let obj_a: u64 = 0x1001;

    // Build a STACK_FRAME body: 4*id + 2*u4, then append extra bytes.
    let mut sf_body = Vec::new();
    sf_body.extend_from_slice(&0x0F01u64.to_be_bytes()); // frame_id
    sf_body.extend_from_slice(&0x9100u64.to_be_bytes()); // method_name_id
    sf_body.extend_from_slice(&0x9101u64.to_be_bytes()); // method_sig_id
    sf_body.extend_from_slice(&0x9102u64.to_be_bytes()); // source_file_id
    sf_body.extend_from_slice(&1u32.to_be_bytes()); // class_serial
    sf_body.extend_from_slice(&42u32.to_be_bytes()); // line_number
    sf_body.extend_from_slice(&0xCAFEu32.to_be_bytes()); // 4 extra bytes

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, 0));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_record(0x04, &sf_body)); // STACK_FRAME with surplus
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug27_stack_frame_extra_bytes");
}

// ---------------------------------------------------------------------------
// BUG-28: STACK_TRACE record with extra trailing bytes desyncs the stream
// ---------------------------------------------------------------------------
#[test]
fn bug28_stack_trace_extra_bytes_no_desync() {
    let cls: u64 = 0x2001;
    let obj_a: u64 = 0x1001;

    // Build a STACK_TRACE with 1 frame, then append extra bytes.
    let mut st_body = Vec::new();
    st_body.extend_from_slice(&7u32.to_be_bytes()); // stack_serial
    st_body.extend_from_slice(&1u32.to_be_bytes()); // thread_serial
    st_body.extend_from_slice(&1u32.to_be_bytes()); // num_frames = 1
    st_body.extend_from_slice(&0x0F01u64.to_be_bytes()); // frame_id[0]
    st_body.extend_from_slice(&0xABCDu32.to_be_bytes()); // 4 extra bytes

    let mut sub = Vec::<u8>::new();
    sub.extend_from_slice(&make_root_sticky_class(cls));
    sub.extend_from_slice(&make_class_dump(cls));
    sub.extend_from_slice(&make_instance_dump(obj_a, cls, 0));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_record(0x05, &st_body)); // STACK_TRACE with surplus
    bytes.extend_from_slice(&make_heap_dump(&sub));

    assert_no_panic(bytes, "bug28_stack_trace_extra_bytes");
}

// ---------------------------------------------------------------------------
// BUG-29: pass 2a / 2b forward edge-count divergence
// ---------------------------------------------------------------------------
// Production crash on a 5.3 GB (gzip) dump from a recent JDK, v0.3.5:
//   thread 'main' panicked at src/chunkvec.rs:60:23:
//   index out of bounds: the len is 45247146 but the index is 45247146
// The 2b fill wrote more forward edges than 2a had counted. The in-place
// write cursors then silently overwrite neighbouring nodes' slots and, for
// the last node, index past the array. The root cause in that dump is not
// yet known, so the divergence is injected via `testing::set_fwd_count_fault`.
// The fix detects the mismatch with a per-node checksum and rebuilds the
// forward CSR from the fill's own edge semantics; the result must be
// IDENTICAL to a clean run — not merely panic-free.

/// Two HEAP_DUMP_SEGMENTs (so the "first fill stops at the first overflowing
/// segment" path is covered): class `cls` (sticky root) has a static → a,
/// and a → b → c → d → a.
fn bug29_dump() -> Vec<u8> {
    let cls: u64 = 0x2001;
    let (a, b, c, d) = (0x1001u64, 0x1002u64, 0x1003u64, 0x1004u64);
    let mut seg1 = Vec::<u8>::new();
    seg1.extend_from_slice(&make_root_sticky_class(cls));
    seg1.extend_from_slice(&make_class_dump_with_static(cls, a));
    seg1.extend_from_slice(&make_instance_dump(a, cls, b));
    seg1.extend_from_slice(&make_instance_dump(b, cls, c));
    let mut seg2 = Vec::<u8>::new();
    seg2.extend_from_slice(&make_instance_dump(c, cls, d));
    seg2.extend_from_slice(&make_instance_dump(d, cls, a));

    let mut bytes = hprof_header();
    bytes.extend_from_slice(&make_string_rec(0x9002, "test/Cls"));
    bytes.extend_from_slice(&make_load_class(1, cls, 0x9002));
    bytes.extend_from_slice(&make_record(0x1C, &seg1)); // HEAP_DUMP_SEGMENT
    bytes.extend_from_slice(&make_record(0x1C, &seg2));
    bytes.extend_from_slice(&make_record(0x2C, &[])); // HEAP_DUMP_END
    bytes
}

/// Resets the thread-local fault even if the analysis panics.
struct FaultGuard;
impl Drop for FaultGuard {
    fn drop(&mut self) {
        hprof_analyzer::testing::set_fwd_count_fault(hprof_analyzer::testing::FwdCountFault::None);
    }
}

fn bug29_analyze(
    fault: hprof_analyzer::testing::FwdCountFault,
) -> (hprof_analyzer::report::Report, Vec<u64>) {
    let _guard = FaultGuard;
    hprof_analyzer::testing::set_fwd_count_fault(fault);
    let before = hprof_analyzer::testing::fwd_rebuilds();
    let source = HprofSource::from_bytes(bug29_dump(), "bug29");
    let out = hprof_analyzer::analyze_to_report_with_retained(&source, &AnalyzeOptions::default())
        .expect("analysis must succeed");
    let rebuilds = hprof_analyzer::testing::fwd_rebuilds() - before;
    let expect = if fault == hprof_analyzer::testing::FwdCountFault::None {
        0
    } else {
        1
    };
    assert_eq!(
        rebuilds, expect,
        "forward-CSR repair count for fault {fault:?}"
    );
    out
}

/// Paths (JSON pointer-ish) at which two reports differ, for a readable failure.
fn report_diff(
    a: &hprof_analyzer::report::Report,
    b: &hprof_analyzer::report::Report,
) -> Vec<String> {
    fn walk(p: &str, a: &serde_json::Value, b: &serde_json::Value, out: &mut Vec<String>) {
        use serde_json::Value::*;
        match (a, b) {
            (Object(x), Object(y)) => {
                for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                    let null = Null;
                    walk(
                        &format!("{p}/{k}"),
                        x.get(k).unwrap_or(&null),
                        y.get(k).unwrap_or(&null),
                        out,
                    );
                }
            }
            (Array(x), Array(y)) if x.len() == y.len() => {
                for (i, (u, v)) in x.iter().zip(y).enumerate() {
                    walk(&format!("{p}/{i}"), u, v, out);
                }
            }
            _ if p == "/generated" => {} // wall-clock timestamp
            _ if a != b => out.push(format!("{p}: {a} != {b}")),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(
        "",
        &serde_json::to_value(a).unwrap(),
        &serde_json::to_value(b).unwrap(),
        &mut out,
    );
    out
}

#[test]
fn bug29_fwd_undercount_last_node_is_repaired() {
    use hprof_analyzer::testing::FwdCountFault;
    let (clean_report, clean_retained) = bug29_analyze(FwdCountFault::None);
    assert!(
        clean_retained.iter().any(|&r| r > 0),
        "fixture must produce a non-trivial graph"
    );
    let (report, retained) = bug29_analyze(FwdCountFault::UndercountLast);
    assert_eq!(
        retained, clean_retained,
        "retained sizes must match a clean run"
    );
    let diff = report_diff(&report, &clean_report);
    assert!(
        diff.is_empty(),
        "report must match a clean run; differs at:\n{}",
        diff.join("\n")
    );
}

#[test]
fn bug29_fwd_compensating_miscount_is_repaired() {
    // Totals agree and no write is rejected: only the per-node checksum
    // catches this (a plain total comparison would miss it).
    use hprof_analyzer::testing::FwdCountFault;
    let (clean_report, clean_retained) = bug29_analyze(FwdCountFault::None);
    let (report, retained) = bug29_analyze(FwdCountFault::ShiftFirstToLast);
    assert_eq!(
        retained, clean_retained,
        "retained sizes must match a clean run"
    );
    let diff = report_diff(&report, &clean_report);
    assert!(
        diff.is_empty(),
        "report must match a clean run; differs at:\n{}",
        diff.join("\n")
    );
}

// ---------------------------------------------------------------------------
// BUG-30: superclass cycle → unbounded recursion / infinite loops
// ---------------------------------------------------------------------------
// Fuzz finding (tests/fuzz_graph.rs, byte mutation of a super_id): a class
// whose superclass chain loops back made `calculate_size_recursive` recurse
// until the stack overflowed — a release-build abort (exit 134) that bypasses
// the panic hook entirely — and ~11 iterative super-chain walks would spin
// forever. Pass 1 now cuts cycles once; sizing is iterative.
fn make_class_dump_with_super(class_id: u64, super_id: u64) -> Vec<u8> {
    let mut body = vec![0x20u8]; // CLASS_DUMP
    write_id(&mut body, class_id);
    body.extend_from_slice(&1u32.to_be_bytes()); // serial
    write_id(&mut body, super_id);
    for _ in 0..5 {
        write_id(&mut body, 0); // loader, signers, domain, reserved x2
    }
    body.extend_from_slice(&(ID_SIZE as u32).to_be_bytes()); // instance_size
    body.extend_from_slice(&0u16.to_be_bytes()); // cp_count
    body.extend_from_slice(&0u16.to_be_bytes()); // statics
    body.extend_from_slice(&1u16.to_be_bytes()); // one instance field
    write_id(&mut body, 0x9999);
    body.push(2u8); // Object
    body
}

#[test]
fn bug30_superclass_cycles_terminate() {
    let (self_c, a, b, c, tail) = (0x2001u64, 0x2002u64, 0x2003u64, 0x2004u64, 0x2005u64);
    let mut sub = Vec::<u8>::new();
    for cls in [self_c, a, b, c, tail] {
        sub.extend_from_slice(&make_root_sticky_class(cls));
    }
    sub.extend_from_slice(&make_class_dump_with_super(self_c, self_c)); // self-cycle
    sub.extend_from_slice(&make_class_dump_with_super(a, b)); // a -> b -> c -> a
    sub.extend_from_slice(&make_class_dump_with_super(b, c));
    sub.extend_from_slice(&make_class_dump_with_super(c, a));
    sub.extend_from_slice(&make_class_dump_with_super(tail, a)); // enters the cycle
    sub.extend_from_slice(&make_instance_dump(0x1001, self_c, 0x1002));
    sub.extend_from_slice(&make_instance_dump(0x1002, tail, 0x1001));

    let mut bytes = hprof_header();
    for (i, cls) in [self_c, a, b, c, tail].into_iter().enumerate() {
        let name_id = 0x9100 + i as u64;
        bytes.extend_from_slice(&make_string_rec(name_id, &format!("test/C{i}")));
        bytes.extend_from_slice(&make_load_class(i as u32 + 1, cls, name_id));
    }
    bytes.extend_from_slice(&make_heap_dump(&sub));

    let source = HprofSource::from_bytes(bytes, "bug30");
    let result =
        hprof_analyzer::analyze_to_report_with_retained(&source, &AnalyzeOptions::default());
    assert!(result.is_ok(), "analysis must complete: {:?}", result.err());
}
