//! Thread names / system properties on compressed dumps.
//!
//! A gzip dump cannot be seeked, so every extra "lookup round" for thread
//! names or `System.props` used to cost one more full decompression. The
//! analysis follows the thread -> name String -> backing array chain while it
//! scans (pass 1 from the thread GC roots, pass 2a for the rest), remembering
//! the last few small arrays, so a dump whose Strings and arrays are written
//! BEFORE the objects referring to them needs no extra reads.
//!
//! * the decoded names / properties must be identical for the plain and the
//!   gzip dump, in every record order;
//! * (Linux) the compressed file is read exactly three times (pass 1, 2a, 2b)
//!   and the thread-name / system-property steps read nothing.

#[path = "common/raw_hprof.rs"]
mod raw;

use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};
use raw::*;
use std::io::Write;

const THREAD_CLASS: u64 = 0x2000;
const STRING_CLASS: u64 = 0x2100;
const SYSTEM_CLASS: u64 = 0x2300;
const HASHTABLE_BASE: u64 = 0x2305;
const PROPERTIES_CLASS: u64 = 0x2310;
const ENTRY_CLASS: u64 = 0x2320;
const ENTRY_ARR_CLASS: u64 = 0x2330;
const BIG_CLASS: u64 = 0x2400;
const P_ADDR: u64 = 0x200000;
const TABLE_ADDR: u64 = 0x201000;

const THREAD_NAMES: [&str; 6] = [
    "main",
    "Reference Handler",
    "Finalizer",
    "worker-pool-thread-1",
    "worker-pool-thread-2",
    "Signal Dispatcher",
];
const PROPS: [(&str, &str); 4] = [
    ("java.version", "17.0.2"),
    ("java.vm.version", "17.0.2+8-86"),
    ("user.dir", "/work/app"),
    ("file.encoding", "UTF-8"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Layout {
    /// Thread GC roots first, then (array, String, Thread) per thread.
    RootsFirst,
    /// Thread GC roots at the end of the heap section.
    RootsLast,
}

/// Dump whose thread names are stored before their threads (backing array,
/// String, then Thread), and `System.props` in the JDK's allocation order.
/// `filler_mb` MiB of incompressible primitive arrays follow, so that the file
/// is big enough for the (whole-MB) read counter of `--perf-report`.
fn dump(layout: Layout, filler_mb: usize) -> Vec<u8> {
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
        SYSTEM_CLASS,
        "java/lang/System",
        OBJECT,
        0,
        &[],
        &[("props", P_ADDR)],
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
        PROPERTIES_CLASS,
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
    d.class(BIG_CLASS, "[B", OBJECT, 0, &[], &[]);

    let thread_addr = |i: usize| 0x100000 + i as u64 * 0x100;
    if layout == Layout::RootsFirst {
        for i in 0..THREAD_NAMES.len() {
            d.thread_root(thread_addr(i), i as u32 + 1);
        }
    }
    for (i, name) in THREAD_NAMES.iter().enumerate() {
        let (arr, s) = (0x110000 + i as u64 * 0x100, 0x120000 + i as u64 * 0x100);
        d.prim_array(arr, T_BYTE, name.as_bytes());
        d.instance(s, STRING_CLASS, &concat(&[&id_bytes(arr), &[0]]));
        d.instance(thread_addr(i), THREAD_CLASS, &id_bytes(s));
    }

    // System.props in the JDK's allocation order: the Properties object, its
    // table, then per entry the key/value backing arrays and Strings followed
    // by the Entry. (A chain stored entirely backwards — entries before the
    // table before the Properties — is still decoded correctly, but each
    // backward hop beyond the first costs a lookup pass on a compressed dump.)
    let entry_addr = |i: u64| 0x250000 + i * 0x100;
    let entries: Vec<u64> = (0..PROPS.len() as u64).map(entry_addr).collect();
    d.instance(
        P_ADDR,
        PROPERTIES_CLASS,
        &concat(&[&id_bytes(0), &id_bytes(TABLE_ADDR)]),
    );
    d.obj_array(TABLE_ADDR, ENTRY_ARR_CLASS, &entries);
    for (i, (k, v)) in PROPS.iter().enumerate() {
        let i = i as u64;
        let (ka, ks) = (0x210000 + i * 0x100, 0x220000 + i * 0x100);
        let (va, vs) = (0x230000 + i * 0x100, 0x240000 + i * 0x100);
        d.prim_array(ka, T_BYTE, k.as_bytes());
        d.instance(ks, STRING_CLASS, &concat(&[&id_bytes(ka), &[0]]));
        d.prim_array(va, T_BYTE, v.as_bytes());
        d.instance(vs, STRING_CLASS, &concat(&[&id_bytes(va), &[0]]));
        d.instance(
            entry_addr(i),
            ENTRY_CLASS,
            &concat(&[
                &7i32.to_be_bytes(),
                &id_bytes(ks),
                &id_bytes(vs),
                &id_bytes(0),
            ]),
        );
    }

    // Incompressible filler (xorshift), reachable from nothing: only bulk.
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    for n in 0..filler_mb {
        let mut buf = vec![0u8; 1 << 20];
        for c in buf.chunks_exact_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            c.copy_from_slice(&x.to_le_bytes());
        }
        d.prim_array(0x400000 + n as u64 * 0x10, T_BYTE, &buf);
    }

    if layout == Layout::RootsLast {
        for i in 0..THREAD_NAMES.len() {
            d.thread_root(thread_addr(i), i as u32 + 1);
        }
    }
    d.build()
}

fn gzip(bytes: &[u8], level: flate2::Compression) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), level);
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

fn analyze_path(path: &std::path::Path) -> Report {
    let src = HprofSource::path(path.to_string_lossy().into_owned());
    hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default())
        .unwrap_or_else(|e| panic!("analysis of {} failed: {e}", path.display()))
        .0
}

fn names(r: &Report) -> Vec<(u32, Option<String>)> {
    let mut v: Vec<_> = r
        .threads
        .threads
        .iter()
        .map(|t| (t.thread_serial, t.name.clone()))
        .collect();
    v.sort();
    v
}

fn props(r: &Report) -> Vec<(String, String)> {
    let mut v: Vec<_> = r
        .overview
        .system_properties
        .iter()
        .map(|p| (p.key.clone(), p.value.clone()))
        .collect();
    v.sort();
    v
}

#[test]
fn thread_names_and_properties_match_between_plain_and_gzip() {
    for layout in [Layout::RootsFirst, Layout::RootsLast] {
        let bytes = dump(layout, 0);
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("d.hprof");
        let gz = dir.path().join("d.hprof.gz");
        std::fs::write(&plain, &bytes).unwrap();
        std::fs::write(&gz, gzip(&bytes, flate2::Compression::fast())).unwrap();

        let (rp, rz) = (analyze_path(&plain), analyze_path(&gz));
        let expected: Vec<(u32, Option<String>)> = THREAD_NAMES
            .iter()
            .enumerate()
            .map(|(i, n)| (i as u32 + 1, Some(n.to_string())))
            .collect();
        assert_eq!(names(&rp), expected, "plain, {layout:?}");
        assert_eq!(names(&rz), expected, "gzip, {layout:?}");

        let mut want: Vec<(String, String)> = PROPS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        want.sort();
        assert_eq!(props(&rp), want, "plain props, {layout:?}");
        assert_eq!(props(&rz), want, "gzip props, {layout:?}");
        assert_eq!(
            rz.overview.jvm_version, rp.overview.jvm_version,
            "{layout:?}"
        );
        assert_eq!(rz.overview.jvm_version.as_deref(), Some("17.0.2+8-86"));
    }
}

#[test]
fn thread_names_match_for_multi_member_gzip() {
    // Several concatenated gzip members (as streaming writers produce).
    let bytes = dump(Layout::RootsFirst, 0);
    let chunk = bytes.len().div_ceil(5);
    let mut multi = Vec::new();
    for c in bytes.chunks(chunk) {
        multi.extend_from_slice(&gzip(c, flate2::Compression::default()));
    }
    let dir = tempfile::tempdir().unwrap();
    let gz = dir.path().join("m.hprof.gz");
    std::fs::write(&gz, multi).unwrap();
    let r = analyze_path(&gz);
    let got: Vec<_> = names(&r).into_iter().filter_map(|(_, n)| n).collect();
    assert_eq!(got, THREAD_NAMES.to_vec());
}

/// The compressed dump is decompressed exactly three times and the lookups
/// for thread names / properties add no read. `--perf-report` counts bytes
/// through read(2) from /proc/self/io, so this runs on Linux only, and needs a
/// file of tens of MB because the counter has whole-MB resolution.
#[cfg(target_os = "linux")]
#[test]
fn compressed_dump_is_read_three_times_and_lookups_read_nothing() {
    const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");
    for layout in [Layout::RootsFirst, Layout::RootsLast] {
        let dir = tempfile::tempdir().unwrap();
        let gz = dir.path().join("big.hprof.gz");
        let compressed = gzip(&dump(layout, 32), flate2::Compression::fast());
        let size_mb = compressed.len() as f64 / (1024.0 * 1024.0);
        std::fs::write(&gz, compressed).unwrap();
        let perf = dir.path().join("perf.json");
        let out = std::process::Command::new(BIN)
            .arg(&gz)
            .arg(dir.path().join("r.json"))
            .args(["--format", "json", "--trace-rss", "--perf-report"])
            .arg(&perf)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let r: serde_json::Value = serde_json::from_slice(&std::fs::read(&perf).unwrap()).unwrap();
        let steps = r["steps"].as_array().unwrap();
        let read = |s: &serde_json::Value| s["read_mb"].as_u64().unwrap_or(0);
        let total: u64 = steps.iter().map(read).sum();
        let lookup: Vec<(String, u64)> = steps
            .iter()
            .filter(|s| {
                let l = s["label"].as_str().unwrap();
                l.contains("thread_names") || l.contains("system_props")
            })
            .map(|s| (s["label"].as_str().unwrap().to_string(), read(s)))
            .collect();
        eprintln!(
            "{layout:?}: compressed {size_mb:.1} MB, total read {total} MB, lookups {lookup:?}"
        );
        let nonzero: Vec<(&str, u64)> = steps
            .iter()
            .filter(|s| read(s) > 0)
            .map(|s| (s["label"].as_str().unwrap(), read(s)))
            .collect();
        eprintln!("{layout:?}: steps that read: {nonzero:?}");
        assert!(
            !lookup.is_empty(),
            "no thread_names/system_props steps in the profile"
        );
        let rounds: Vec<String> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| l.contains("lookup round"))
            .map(str::to_string)
            .collect();
        for (label, mb) in &lookup {
            assert_eq!(
                *mb,
                0,
                "{layout:?}: step {label:?} re-read the dump\n{}",
                rounds.join("\n")
            );
        }
        // pass 1 + 2a + 2b; the whole-MB counter and the small side files add a little.
        let (lo, hi) = (3.0 * size_mb - 3.0, 3.0 * size_mb + 3.0 + 0.05 * size_mb);
        assert!(
            (total as f64) >= lo && (total as f64) <= hi,
            "{layout:?}: read {total} MB for a {size_mb:.1} MB file, expected 3 passes ({lo:.1}..{hi:.1})"
        );
    }
}
