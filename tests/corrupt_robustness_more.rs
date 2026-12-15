//! More deterministic corrupt-dump repros for CHANGELOG [Unreleased] fixes
//! (companion to `corrupt_robustness.rs`):
//!
//! * `--collections --ref-paths` on collections the object index does not know;
//! * a duplicated CLASS_DUMP (class-edge fill/count disagreement);
//! * pass-1 stable merge sort over several ascending-address runs, checked
//!   against a shuffled-order and a fully sorted oracle.

#[path = "common/raw_hprof.rs"]
mod raw;

use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};
use raw::*;
use std::sync::mpsc;
use std::time::Duration;

fn analyze_with_timeout(bytes: Vec<u8>, opts: AnalyzeOptions) -> std::io::Result<Report> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let src = HprofSource::from_bytes(bytes, "corrupt.hprof");
        let r = hprof_analyzer::analyze_to_report_with_retained(&src, &opts).map(|(r, _)| r);
        let _ = tx.send(r);
    });
    // A panic in the worker drops the sender: recv_timeout reports Disconnected.
    rx.recv_timeout(Duration::from_secs(60))
        .expect("analysis panicked or hung (no result within 60 s)")
}

fn normalized(r: &Report) -> serde_json::Value {
    let mut v = serde_json::to_value(r).unwrap();
    let root = v.as_object_mut().unwrap();
    root.remove("generated");
    let ov = root.get_mut("overview").unwrap().as_object_mut().unwrap();
    for k in ["source_name", "file_path", "file_size"] {
        ov.remove(k);
    }
    root.remove("category_rollup");
    v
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

fn collections_ref_paths() -> AnalyzeOptions {
    AnalyzeOptions {
        collections: true,
        ref_paths: true,
        ..AnalyzeOptions::default()
    }
}

/// A HashMap whose backing table holds `n` elements, anchored by a static.
fn hashmap_dump(map_addr: u64, truncate_last: usize) -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        0x2000,
        "java/util/HashMap",
        OBJECT,
        0,
        &[("table", T_OBJECT), ("size", T_INT)],
        &[],
    );
    d.class(0x2010, "[Ljava/util/HashMap$Node;", OBJECT, 0, &[], &[]);
    d.class(0x2020, "com/x/Val", OBJECT, 0, &[("v", T_INT)], &[]);
    let anchor = 0x400000u64;
    d.class(0x2030, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    d.class(0x2040, "com/x/Root", OBJECT, 0, &[], &[("root", anchor)]);
    let table = 0x300000u64;
    let vals: Vec<u64> = (0..8u64).map(|i| 0x310000 + i * 0x10).collect();
    for &v in &vals {
        d.instance(v, 0x2020, &[0; 4]);
    }
    d.obj_array(table, 0x2010, &vals);
    d.instance(
        map_addr,
        0x2000,
        &concat(&[&id_bytes(table), &8u32.to_be_bytes()]),
    );
    // The anchor references the map (even when its address is 0) and the table.
    d.obj_array(anchor, 0x2030, &[map_addr, table]);
    let mut bytes = d.build();
    // Cut the tail off (truncated dump): the last records are damaged.
    let keep = bytes.len().saturating_sub(truncate_last);
    bytes.truncate(keep);
    bytes
}

#[test]
fn collections_ref_paths_survive_collection_outside_the_object_index() {
    // Address 0 is the null id: a collection "at 0" can never be resolved by
    // the index, yet its table array is a wanted array — the sentinel case.
    let r = analyze_with_timeout(hashmap_dump(0, 0), collections_ref_paths());
    match r {
        Ok(rep) => assert!(rep.overview.total_objects > 0),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}"),
    }
}

#[test]
fn collections_ref_paths_survive_truncated_dumps_at_every_cut() {
    let whole = hashmap_dump(0x320000, 0);
    // Healthy control: the map is found and the report is complete.
    let ok = analyze_with_timeout(whole.clone(), collections_ref_paths()).unwrap();
    assert!(!ok.truncated_input);
    // Cut inside each of the last records (and the end-of-heap record).
    for cut in [1usize, 5, 13, 40, 90, 140] {
        match analyze_with_timeout(hashmap_dump(0x320000, cut), collections_ref_paths()) {
            Ok(rep) => assert!(
                rep.truncated_input || rep.overview.total_objects > 0,
                "cut {cut}: neither truncated nor populated"
            ),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "cut {cut}: {e}"),
        }
    }
}

#[test]
fn hashmap_with_short_instance_data_and_dangling_table_is_analyzed() {
    let mut d = RawDump::new();
    d.class(
        0x2000,
        "java/util/HashMap",
        OBJECT,
        0,
        &[("table", T_OBJECT), ("size", T_INT)],
        &[],
    );
    d.class(0x2030, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    let anchor = 0x400000u64;
    d.class(0x2040, "com/x/Root", OBJECT, 0, &[], &[("root", anchor)]);
    // Too short for its layout.
    d.instance(0x100000, 0x2000, &[0, 0, 0]);
    // Table pointer into nowhere.
    d.instance(
        0x100010,
        0x2000,
        &concat(&[&id_bytes(0xdead_beef), &1u32.to_be_bytes()]),
    );
    d.obj_array(anchor, 0x2030, &[0x100000, 0x100010]);
    let rep = analyze_with_timeout(d.build(), collections_ref_paths()).expect("must not fail");
    let h = rep
        .overview
        .histogram
        .iter()
        .find(|h| h.pretty_class == "java.util.HashMap")
        .expect("HashMap in histogram");
    assert_eq!(h.instances, 2);
}

/// The same class dumped twice (class object edges counted twice but filled
/// once, or vice versa) must not change anything but be analysed identically.
#[test]
fn duplicated_class_dump_with_statics_gives_the_same_report() {
    let build = |dup: bool| {
        let mut d = RawDump::new();
        let anchor = 0x400000u64;
        let loader = 0x600000u64;
        d.class(0x2030, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
        d.class(0x2020, "com/x/Val", OBJECT, 0, &[("v", T_INT)], &[]);
        d.class(0x2050, "com/x/Loader", OBJECT, 0, &[], &[]);
        let vals: Vec<u64> = (0..6u64).map(|i| 0x310000 + i * 0x10).collect();
        let statics = [("a", anchor), ("b", vals[0])];
        // Holder's class edges: superclass, loader instance, two statics.
        d.class(0x2040, "com/x/Holder", OBJECT, loader, &[], &statics);
        if dup {
            d.class(0x2040, "com/x/Holder", OBJECT, loader, &[], &statics);
        }
        d.instance(loader, 0x2050, &[]);
        // A class with a non-boot loader is not auto-rooted: make it a sticky
        // class root. The loader instance is then reachable only via the
        // class's loader edge.
        d.raw_heap(&concat(&[&[0x05u8], &id_bytes(0x2040)]));
        for &v in &vals {
            d.instance(v, 0x2020, &[0; 4]);
        }
        d.obj_array(anchor, 0x2030, &vals);
        d.build()
    };
    let clean = analyze_with_timeout(build(false), AnalyzeOptions::default()).unwrap();
    let dup = analyze_with_timeout(build(true), AnalyzeOptions::default());
    let dup = dup.expect("duplicate CLASS_DUMP must not fail the analysis");
    // Retained size of every object kept alive only through the class edges
    // must survive (they vanished when a class-edge write was lost).
    let rows = |r: &Report| {
        r.overview
            .histogram
            .iter()
            .filter(|h| h.pretty_class.starts_with("com.x."))
            .map(|h| (h.pretty_class.clone(), h.instances, h.shallow, h.retained))
            .collect::<Vec<_>>()
    };
    assert!(
        rows(&clean).iter().any(|r| r.0 == "com.x.Val" && r.3 > 0),
        "clean rows: {:?}; histogram: {:?} trunc={} objs={} warn={:?}",
        rows(&clean),
        clean
            .overview
            .histogram
            .iter()
            .map(|h| (&h.pretty_class, h.instances))
            .collect::<Vec<_>>(),
        clean.truncated_input,
        clean.overview.total_objects,
        serde_json::to_value(&clean).unwrap()["warnings"]
    );

    assert_eq!(rows(&dup), rows(&clean));
    assert_eq!(dup.overview.total_objects, clean.overview.total_objects);
}

/// `n` chained nodes (node i -> i+1) whose addresses are `addr(i)`; records
/// are emitted in `order` (a permutation of 0..n).
fn chain_dump(n: usize, order: &[usize]) -> Vec<u8> {
    let addr = |i: usize| 0x1_0000u64 + (i as u64) * 0x20;
    let mut d = RawDump::new();
    d.class(
        0x2000,
        "com/x/Node",
        OBJECT,
        0,
        &[("next", T_OBJECT), ("w", T_LONG)],
        &[],
    );
    d.class(0x2030, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    let anchor = 0x900_0000u64;
    d.class(0x2040, "com/x/Root", OBJECT, 0, &[], &[("root", anchor)]);
    for &i in order {
        let next = if i + 1 < n { addr(i + 1) } else { 0 };
        d.instance(
            addr(i),
            0x2000,
            &concat(&[&id_bytes(next), &(i as u64).to_be_bytes()]),
        );
    }
    d.obj_array(anchor, 0x2030, &[addr(0)]);
    d.build()
}

#[test]
fn objects_in_several_ascending_address_runs_match_sorted_and_shuffled_oracles() {
    let n = 3000usize;
    let sorted: Vec<usize> = (0..n).collect();
    // k ascending runs interleaved over the address space: run r holds
    // i = r, r+k, r+2k, ... in ascending order.
    let runs = |k: usize| -> Vec<usize> { (0..k).flat_map(|r| (r..n).step_by(k)).collect() };
    // Deterministic LCG shuffle.
    let mut shuffled = sorted.clone();
    let mut s = 0x2545F4914F6CDD1Du64;
    for i in (1..n).rev() {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        shuffled.swap(i, (s >> 33) as usize % (i + 1));
    }
    let oracle = analyze_with_timeout(chain_dump(n, &sorted), AnalyzeOptions::default()).unwrap();
    let h = oracle
        .overview
        .histogram
        .iter()
        .find(|h| h.pretty_class == "com.x.Node")
        .unwrap();
    assert_eq!(h.instances, n as u64);
    let want = normalized(&oracle);
    for (label, order) in [
        ("2 runs", runs(2)),
        ("5 runs", runs(5)),
        ("97 runs", runs(97)),
        ("descending", sorted.iter().rev().copied().collect()),
        ("shuffled", shuffled.clone()),
    ] {
        let got = normalized(
            &analyze_with_timeout(chain_dump(n, &order), AnalyzeOptions::default()).unwrap(),
        );
        assert!(
            got == want,
            "{label}: report differs from the sorted-order oracle at {:?}",
            first_diff("", &got, &want)
        );
    }
}
