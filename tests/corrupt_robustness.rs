//! Robustness fixes since v0.3.5, end to end on synthetic dumps:
//!
//! * superclass cycles no longer overflow the stack / hang sizing;
//! * an unknown type code in a CLASS_DUMP is an error, not an endless loop;
//! * LOAD_CLASS / STACK_FRAME / STACK_TRACE records with trailing padding
//!   (future format versions) are skipped without desyncing the stream;
//! * a repeated PRIM_ARRAY_DUMP for one address is not counted twice in the
//!   duplicate-String waste.

#[path = "common/raw_hprof.rs"]
mod raw;

use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};
use raw::*;
use std::sync::mpsc;
use std::time::Duration;

/// Run the analysis on a helper thread so a hang fails the test instead of
/// stalling the suite.
fn analyze_with_timeout(bytes: Vec<u8>, opts: AnalyzeOptions) -> std::io::Result<Report> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let src = HprofSource::from_bytes(bytes, "corrupt.hprof");
        let r = hprof_analyzer::analyze_to_report_with_retained(&src, &opts).map(|(r, _)| r);
        let _ = tx.send(r);
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("analysis hung (no result within 60 s)")
}

fn normalized(r: &Report) -> serde_json::Value {
    let mut v = serde_json::to_value(r).unwrap();
    let root = v.as_object_mut().unwrap();
    root.remove("generated");
    let ov = root.get_mut("overview").unwrap().as_object_mut().unwrap();
    for k in ["source_name", "file_path", "file_size"] {
        ov.remove(k);
    }
    // Tie order of category_rollup is covered by its own (ignored) test.
    v.as_object_mut().unwrap().remove("category_rollup");
    v
}

#[test]
fn superclass_cycles_are_analyzed_without_crashing() {
    let mut d = RawDump::new();
    let (x, p, q, ok) = (0x3000u64, 0x3010u64, 0x3020u64, 0x3030u64);
    d.class(x, "com/x/SelfSuper", x, 0, &[("v", T_INT)], &[]); // its own superclass
    d.class(p, "com/x/CycleP", q, 0, &[("v", T_INT)], &[]); // P -> Q -> P
    d.class(q, "com/x/CycleQ", p, 0, &[("w", T_LONG)], &[]);
    let anchor = 0x400000u64;
    d.class(
        ok,
        "com/x/Normal",
        OBJECT,
        0,
        &[("v", T_INT)],
        &[("root", anchor)],
    );
    d.class(0x3040, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    let mut all = Vec::new();
    for i in 0..3u64 {
        for (base, class, data) in [
            (0x100000u64, x, 4usize),
            (0x110000, p, 4),
            (0x120000, q, 8),
            (0x130000, ok, 4),
        ] {
            let id = base + i * 0x100;
            d.instance(id, class, &vec![0; data]);
            all.push(id);
        }
    }
    d.obj_array(anchor, 0x3040, &all);
    let report = analyze_with_timeout(d.build(), AnalyzeOptions::default())
        .expect("cyclic hierarchy must not fail the analysis");
    let count = |name: &str| {
        report
            .overview
            .histogram
            .iter()
            .find(|h| h.pretty_class == name)
            .map(|h| h.instances)
    };
    for n in [
        "com.x.SelfSuper",
        "com.x.CycleP",
        "com.x.CycleQ",
        "com.x.Normal",
    ] {
        assert_eq!(count(n), Some(3), "{n}");
    }
}

#[test]
fn unknown_static_type_code_in_class_dump_is_an_error_not_a_hang() {
    let mut d = RawDump::new();
    // CLASS_DUMP with one static field whose type code (0x63) does not exist.
    let mut b = vec![0x20u8];
    b.extend_from_slice(&0x3000u64.to_be_bytes()); // class id
    b.extend_from_slice(&1u32.to_be_bytes()); // serial
    for id in [OBJECT, 0, 0, 0, 0, 0] {
        b.extend_from_slice(&id.to_be_bytes()); // super, loader, signers, domain, res1, res2
    }
    b.extend_from_slice(&0u32.to_be_bytes()); // instance size
    b.extend_from_slice(&0u16.to_be_bytes()); // cp count
    b.extend_from_slice(&1u16.to_be_bytes()); // one static
    b.extend_from_slice(&0x123u64.to_be_bytes()); // name id
    b.push(0x63); // unknown type
    b.extend_from_slice(&[0u8; 16]);
    b.extend_from_slice(&0u16.to_be_bytes()); // no instance fields
    d.raw_class(&b);
    // Either a hard InvalidData error, or a report flagged as truncated (the
    // reader skips the rest of the damaged segment): never a hang or a panic.
    match analyze_with_timeout(d.build(), AnalyzeOptions::default()) {
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}"),
        Ok(r) => assert!(
            r.truncated_input,
            "damaged CLASS_DUMP must flag truncated_input"
        ),
    }
}

fn first_diff(path: &str, a: &serde_json::Value, b: &serde_json::Value) -> Option<String> {
    use serde_json::Value::*;
    match (a, b) {
        (Object(x), Object(y)) => x.keys().chain(y.keys()).find_map(|k| {
            first_diff(
                &format!("{path}/{k}"),
                x.get(k).unwrap_or(&Null),
                y.get(k).unwrap_or(&Null),
            )
        }),
        (Array(x), Array(y)) if x.len() == y.len() => x
            .iter()
            .zip(y)
            .enumerate()
            .find_map(|(i, (u, v))| first_diff(&format!("{path}/{i}"), u, v)),
        _ if a == b => None,
        _ => Some(format!("{path}: {a} vs {b}")),
    }
}

fn thread_dump(pad: usize) -> Vec<u8> {
    let mut d = RawDump::new();
    d.pad = pad;
    d.class(
        0x2000,
        "java/lang/Thread",
        OBJECT,
        0,
        &[("name", T_OBJECT)],
        &[],
    );
    d.class(
        0x2100,
        "java/lang/String",
        OBJECT,
        0,
        &[("value", T_OBJECT), ("coder", T_BYTE)],
        &[],
    );
    d.class(0x2200, "com/x/Thing", OBJECT, 0, &[("v", T_INT)], &[]);
    d.instance(0x100000, 0x2000, &id_bytes(0x110000));
    d.instance(0x110000, 0x2100, &concat(&[&id_bytes(0x120000), &[0]]));
    d.prim_array(0x120000, T_BYTE, b"padded-main");
    d.instance(0x130000, 0x2200, &[0; 4]);
    d.thread_root(0x100000, 1);
    d.thread_root(0x130000, 2);
    d.build()
}

#[test]
fn oversized_load_class_and_stack_records_are_skipped_without_desync() {
    let clean = analyze_with_timeout(thread_dump(0), AnalyzeOptions::default()).unwrap();
    for pad in [1usize, 4, 17] {
        let padded = analyze_with_timeout(thread_dump(pad), AnalyzeOptions::default())
            .unwrap_or_else(|e| panic!("pad {pad}: {e}"));
        let (a, b) = (normalized(&padded), normalized(&clean));
        assert!(
            a == b,
            "pad {pad}: first difference {:?}",
            first_diff("", &a, &b)
        );
    }
    let t = clean
        .threads
        .threads
        .iter()
        .find(|t| t.thread_serial == 1)
        .unwrap();
    assert_eq!(t.name.as_deref(), Some("padded-main"));
    assert_eq!(t.frames.len(), 1);
}

fn string_dump(repeat_array_record: usize) -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        0x2100,
        "java/lang/String",
        OBJECT,
        0,
        &[("value", T_OBJECT), ("coder", T_BYTE)],
        &[],
    );
    d.class(0x2110, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    let anchor = 0x400000u64;
    d.class(
        0x2120,
        "com/x/Holder",
        OBJECT,
        0,
        &[],
        &[("strings", anchor)],
    );
    let text = b"the-same-text-in-three-strings";
    let mut strs = Vec::new();
    for i in 0..3u64 {
        let (s, a) = (0x100000 + i * 0x1000, 0x200000 + i * 0x1000);
        d.instance(s, 0x2100, &concat(&[&id_bytes(a), &[0]]));
        d.prim_array(a, T_BYTE, text);
        strs.push(s);
    }
    // The middle array's record repeated (a re-written/duplicated record).
    for _ in 0..repeat_array_record {
        d.prim_array(0x200000 + 0x1000, T_BYTE, text);
    }
    d.obj_array(anchor, 0x2110, &strs);
    d.build()
}

#[test]
fn repeated_array_record_is_not_double_counted_in_duplicate_string_waste() {
    let opts = || AnalyzeOptions {
        find_duplicates: true,
        ..AnalyzeOptions::default()
    };
    let clean = analyze_with_timeout(string_dump(0), opts()).unwrap();
    let ds = clean
        .overview
        .duplicate_strings
        .as_ref()
        .expect("find_duplicates populates it");
    assert_eq!(ds.total_string_instances, 3);
    assert_eq!(ds.duplicated_values, 1);
    assert!(ds.approx_wasted_bytes > 0);
    for repeats in [1usize, 3] {
        let dup = analyze_with_timeout(string_dump(repeats), opts()).unwrap();
        assert_eq!(
            dup.overview.duplicate_strings, clean.overview.duplicate_strings,
            "{repeats} repeats"
        );
    }
}

/// The same repeated record also feeds the "Duplicate Primitive Arrays" waste
/// source, which counts it as one more duplicate array.
#[test]
fn repeated_array_record_is_not_double_counted_in_duplicate_primitive_array_waste() {
    let opts = || AnalyzeOptions {
        find_duplicates: true,
        ..AnalyzeOptions::default()
    };
    let clean = analyze_with_timeout(string_dump(0), opts()).unwrap();
    for repeats in [1usize, 3] {
        let dup = analyze_with_timeout(string_dump(repeats), opts()).unwrap();
        assert_eq!(dup.waste_summary, clean.waste_summary, "{repeats} repeats");
        assert_eq!(
            dup.waste_breakdown, clean.waste_breakdown,
            "{repeats} repeats"
        );
        assert_eq!(
            dup.leak_indicators, clean.leak_indicators,
            "{repeats} repeats"
        );
    }
}

#[test]
fn repeated_analysis_of_one_dump_is_deterministic() {
    // Same dump, several analyses in one process (each builds fresh HashMaps
    // with a new random hasher seed): any iteration-order dependence shows up
    // as a differing report.
    let bytes = thread_dump(0);
    let first =
        normalized(&analyze_with_timeout(bytes.clone(), AnalyzeOptions::default()).unwrap());
    for run in 1..30 {
        let again =
            normalized(&analyze_with_timeout(bytes.clone(), AnalyzeOptions::default()).unwrap());
        assert!(
            again == first,
            "run {run} differs from run 0 at {:?}",
            first_diff("", &first, &again)
        );
    }
}

#[test]
fn category_rollup_order_is_deterministic_when_shallow_ties() {
    let bytes = thread_dump(0);
    let rollup = |r: &Report| serde_json::to_value(&r.category_rollup).unwrap();
    let first = rollup(&analyze_with_timeout(bytes.clone(), AnalyzeOptions::default()).unwrap());
    for run in 1..30 {
        let again =
            rollup(&analyze_with_timeout(bytes.clone(), AnalyzeOptions::default()).unwrap());
        assert_eq!(again, first, "run {run}");
    }
}
