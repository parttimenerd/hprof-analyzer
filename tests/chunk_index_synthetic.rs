//! Thread names / system properties resolved through pass 1's sparse record-chunk
//! index (plain dumps) must equal the full-scan result (`HPROF_NO_CHUNK_INDEX`,
//! gzip, which has no index) on a dump big enough to have many 256 KiB chunks,
//! including the layout where chunk address ranges overlap so the >40 % fallback
//! to the full scan triggers.
//!
//! Own test binary: the test toggles a process-wide environment variable.

#[path = "common/raw_hprof.rs"]
mod raw;

use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};
use raw::*;
use std::io::Write;

const THREAD_CLASS: u64 = 0x2000;
const STRING_CLASS: u64 = 0x2100;
const FILLER_CLASS: u64 = 0x2200;
const SYSTEM_CLASS: u64 = 0x2300;
const HASHTABLE_CLASS: u64 = 0x2310;
const HASHTABLE_BASE: u64 = 0x2305;
const ENTRY_CLASS: u64 = 0x2320;
const ENTRY_ARR_CLASS: u64 = 0x2330;

const FILLER: usize = 50_000; // ~29 bytes each -> ~1.4 MB, ~6 chunks

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// `scattered`: filler addresses are random over the whole address range, so
/// every chunk's [min, max] overlaps every wanted address.
fn dump(scattered: bool) -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        THREAD_CLASS,
        "java/lang/Thread",
        OBJECT,
        0,
        &[("name", T_OBJECT)],
        &[],
    );
    d.class(
        STRING_CLASS,
        "java/lang/String",
        OBJECT,
        0,
        &[("value", T_OBJECT), ("coder", T_BYTE)],
        &[],
    );
    d.class(
        FILLER_CLASS,
        "com/x/Filler",
        OBJECT,
        0,
        &[("v", T_INT)],
        &[],
    );
    let props = 0x8_000_000u64;
    let table = props + 0x1000;
    d.class(
        SYSTEM_CLASS,
        "java/lang/System",
        OBJECT,
        0,
        &[],
        &[("props", props)],
    );
    d.class(
        HASHTABLE_BASE,
        "java/util/Hashtable",
        OBJECT,
        0,
        &[("table", T_OBJECT)],
        &[],
    );
    d.class(
        HASHTABLE_CLASS,
        "java/util/Properties",
        HASHTABLE_BASE,
        0,
        &[("defaults", T_OBJECT)],
        &[],
    );
    d.class(
        ENTRY_CLASS,
        "java/util/Hashtable$Entry",
        OBJECT,
        0,
        &[
            ("hash", T_INT),
            ("key", T_OBJECT),
            ("value", T_OBJECT),
            ("next", T_OBJECT),
        ],
        &[],
    );
    d.class(
        ENTRY_ARR_CLASS,
        "[Ljava/util/Hashtable$Entry;",
        OBJECT,
        0,
        &[],
        &[],
    );

    let mut rng = Rng(0x0F0F_1234_5678_9ABC);
    let mut filler = |d: &mut RawDump, n: usize, base: u64| {
        for i in 0..n {
            let addr = if scattered {
                0x1_000_000 + (rng.next() % 0x6_000_000) * 8
            } else {
                base + (i as u64) * 0x10
            };
            d.instance(addr, FILLER_CLASS, &7i32.to_be_bytes());
        }
    };
    let str_rec = |d: &mut RawDump, addr: u64, arr: u64| {
        d.instance(addr, STRING_CLASS, &concat(&[&id_bytes(arr), &[0]]));
    };

    // Segment 1 (start): threads 1 and 2, name Strings; arrays far away.
    let (t1, t2, s1, s2, a1, a2) = (0x100u64, 0x110, 0x120, 0x130, 0x7_000_000, 0x7_100_000);
    d.instance(t1, THREAD_CLASS, &id_bytes(s1));
    d.instance(t2, THREAD_CLASS, &id_bytes(s2));
    str_rec(&mut d, s1, a1);
    filler(&mut d, FILLER / 2, 0x1_000_000);
    // A stale record for array a2 early, the real one near the end (last wins).
    d.prim_array(a2, T_BYTE, b"stale-name");
    str_rec(&mut d, s2, a2);
    filler(&mut d, FILLER / 2, 0x4_000_000);
    d.prim_array(a1, T_BYTE, b"far-thread-1");
    d.prim_array(a2, T_BYTE, b"far-thread-2");
    d.thread_root(t1, 1);
    d.thread_root(t2, 2);

    // System.props: two entries, strings/arrays near the end.
    let (e1, e2) = (0x8_100_000u64, 0x8_100_100u64);
    let (k1, v1, k2, v2) = (
        0x8_200_000u64,
        0x8_200_100u64,
        0x8_200_200u64,
        0x8_200_300u64,
    );
    let (ak1, av1, ak2, av2) = (
        0x8_300_000u64,
        0x8_300_100u64,
        0x8_300_200u64,
        0x8_300_300u64,
    );
    d.instance(
        props,
        HASHTABLE_CLASS,
        &concat(&[&id_bytes(0), &id_bytes(table)]),
    );
    d.obj_array(table, ENTRY_ARR_CLASS, &[e1, 0, e2]);
    for (e, k, v) in [(e1, k1, v1), (e2, k2, v2)] {
        d.instance(
            e,
            ENTRY_CLASS,
            &concat(&[
                &1i32.to_be_bytes(),
                &id_bytes(k),
                &id_bytes(v),
                &id_bytes(0),
            ]),
        );
    }
    for (s, a) in [(k1, ak1), (v1, av1), (k2, ak2), (v2, av2)] {
        str_rec(&mut d, s, a);
    }
    for (a, t) in [
        (ak1, "java.version"),
        (av1, "21.0.1"),
        (ak2, "user.name"),
        (av2, "tester"),
    ] {
        d.prim_array(a, T_BYTE, t.as_bytes());
    }
    d.build()
}

fn gzip(b: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b).unwrap();
    e.finish().unwrap()
}

fn analyze(bytes: Vec<u8>, name: &str) -> Report {
    let src = HprofSource::from_bytes(bytes, name);
    hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default())
        .unwrap()
        .0
}

fn normalized(r: &Report) -> serde_json::Value {
    let mut v = serde_json::to_value(r).unwrap();
    let root = v.as_object_mut().unwrap();
    root.remove("generated");
    let ov = root.get_mut("overview").unwrap().as_object_mut().unwrap();
    for k in ["source_name", "file_path", "file_size"] {
        ov.remove(k);
    }
    v
}

fn check_content(r: &Report, label: &str) {
    let name = |s: u32| {
        r.threads
            .threads
            .iter()
            .find(|t| t.thread_serial == s)
            .and_then(|t| t.name.clone())
    };
    assert_eq!(name(1).as_deref(), Some("far-thread-1"), "{label}");
    assert_eq!(
        name(2).as_deref(),
        Some("far-thread-2"),
        "{label} (last record wins)"
    );
    let props: Vec<(&str, &str)> = r
        .overview
        .system_properties
        .iter()
        .map(|p| (p.key.as_str(), p.value.as_str()))
        .collect();
    assert_eq!(
        props,
        vec![("java.version", "21.0.1"), ("user.name", "tester")],
        "{label}"
    );
    assert_eq!(r.overview.jvm_version.as_deref(), Some("21.0.1"), "{label}");
}

#[test]
fn chunk_index_full_scan_and_gzip_agree() {
    // SAFETY: this binary has a single test; nothing else touches the env.
    for scattered in [false, true] {
        let bytes = dump(scattered);
        assert!(bytes.len() > 1_000_000, "dump should span several chunks");
        let label = if scattered { "scattered" } else { "ordered" };

        unsafe { std::env::remove_var("HPROF_NO_CHUNK_INDEX") };
        let indexed = analyze(bytes.clone(), "d.hprof");
        check_content(&indexed, &format!("{label}/indexed"));

        unsafe { std::env::set_var("HPROF_NO_CHUNK_INDEX", "1") };
        let full = analyze(bytes.clone(), "d.hprof");
        unsafe { std::env::remove_var("HPROF_NO_CHUNK_INDEX") };
        check_content(&full, &format!("{label}/full-scan"));

        let gz = analyze(gzip(&bytes), "d.hprof.gz");
        check_content(&gz, &format!("{label}/gzip"));

        assert_eq!(
            normalized(&indexed),
            normalized(&full),
            "{label}: indexed vs full scan"
        );
        assert_eq!(
            normalized(&indexed),
            normalized(&gz),
            "{label}: plain vs gzip"
        );
    }
}
