//! Synthetic-dump tests for the pass-2 changes made for speed (which must not
//! change any output):
//!
//! * `BlobFollower` / `drive_shared_worklists`: thread names, `Thread$FieldHolder`
//!   scalars and `System.props` are captured while pass 2a scans the dump and
//!   served from memory; a duplicated object address must still resolve to its
//!   LAST record in file order, exactly as a full scan does, wherever the
//!   referent sits relative to its referrer.
//! * Phase-0 memoisation of per-class shallow size / histogram index.
//! * Histogram rows for zero-instance classes whose statics retain memory.

#[path = "common/raw_hprof.rs"]
mod raw;

use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};
use raw::*;
use std::collections::HashMap;

fn analyze(bytes: Vec<u8>) -> Report {
    let src = HprofSource::from_bytes(bytes, "synthetic.hprof");
    hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default())
        .expect("analysis")
        .0
}

// ---------------------------------------------------------------------------
// Deterministic permutations / shuffles
// ---------------------------------------------------------------------------

fn permutations(n: usize) -> Vec<Vec<usize>> {
    fn heap(k: usize, a: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if k <= 1 {
            out.push(a.clone());
            return;
        }
        for i in 0..k {
            heap(k - 1, a, out);
            let j = if k % 2 == 0 { i } else { 0 };
            a.swap(j, k - 1);
        }
    }
    let mut out = Vec::new();
    heap(n, &mut (0..n).collect(), &mut out);
    out
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, (self.next() % (i as u64 + 1)) as usize);
        }
    }
}

// ---------------------------------------------------------------------------
// Thread names
// ---------------------------------------------------------------------------

const THREAD_CLASS: u64 = 0x2000;
const STRING_CLASS: u64 = 0x2100;
const HOLDER_CLASS: u64 = 0x2200;

#[derive(Clone, Debug)]
enum Rec {
    Thread { addr: u64, name: u64, serial: u32 },
    Str { addr: u64, arr: u64 },
    Arr { addr: u64, text: &'static str },
}

fn emit_string_classes(d: &mut RawDump) {
    d.class(
        STRING_CLASS,
        "java/lang/String",
        OBJECT,
        0,
        &[("value", T_OBJECT), ("coder", T_BYTE)],
        &[],
    );
}

fn emit(d: &mut RawDump, r: &Rec) {
    match *r {
        Rec::Thread { addr, name, .. } => d.instance(addr, THREAD_CLASS, &id_bytes(name)),
        Rec::Str { addr, arr } => d.instance(addr, STRING_CLASS, &concat(&[&id_bytes(arr), &[0]])),
        Rec::Arr { addr, text } => d.prim_array(addr, T_BYTE, text.as_bytes()),
    }
}

/// Last-record-wins oracle: serial -> expected thread name.
fn expected_names(recs: &[Rec]) -> HashMap<u32, String> {
    let mut thread: HashMap<u64, u64> = HashMap::new(); // addr -> name str addr
    let mut serial_addr: HashMap<u32, u64> = HashMap::new();
    let mut strs: HashMap<u64, u64> = HashMap::new();
    let mut arrs: HashMap<u64, &str> = HashMap::new();
    for r in recs {
        match *r {
            Rec::Thread { addr, name, serial } => {
                thread.insert(addr, name);
                serial_addr.insert(serial, addr);
            }
            Rec::Str { addr, arr } => {
                strs.insert(addr, arr);
            }
            Rec::Arr { addr, text } => {
                arrs.insert(addr, text);
            }
        }
    }
    let mut out = HashMap::new();
    for (serial, addr) in serial_addr {
        let Some(&name) = thread.get(&addr) else {
            continue;
        };
        let Some(&arr) = strs.get(&name) else {
            continue;
        };
        if let Some(&t) = arrs.get(&arr) {
            if !t.is_empty() {
                out.insert(serial, t.to_string());
            }
        }
    }
    out
}

fn thread_dump(recs: &[Rec]) -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        THREAD_CLASS,
        "java/lang/Thread",
        OBJECT,
        0,
        &[("name", T_OBJECT)],
        &[],
    );
    emit_string_classes(&mut d);
    for r in recs {
        emit(&mut d, r);
    }
    let mut seen = std::collections::HashSet::new();
    for r in recs {
        if let Rec::Thread { addr, serial, .. } = *r {
            if seen.insert(serial) {
                d.thread_root(addr, serial);
            }
        }
    }
    d.build()
}

fn check_thread_names(recs: &[Rec], label: &str) {
    let report = analyze(thread_dump(recs));
    let exp = expected_names(recs);
    let mut serials: Vec<u32> = recs
        .iter()
        .filter_map(|r| match r {
            Rec::Thread { serial, .. } => Some(*serial),
            _ => None,
        })
        .collect();
    serials.sort();
    serials.dedup();
    for s in serials {
        let got = report
            .threads
            .threads
            .iter()
            .find(|t| t.thread_serial == s)
            .unwrap_or_else(|| panic!("{label}: thread serial {s} missing from report"));
        assert_eq!(
            got.name.as_deref(),
            exp.get(&s).map(|s| s.as_str()),
            "{label}: thread {s}\nrecords in file order: {recs:#?}"
        );
    }
}

const T: u64 = 0x100000;
const S: u64 = 0x110000;
const A: u64 = 0x120000;

#[test]
fn name_resolves_for_every_file_order_of_thread_string_array() {
    let base = [
        Rec::Thread {
            addr: T,
            name: S,
            serial: 11,
        },
        Rec::Str { addr: S, arr: A },
        Rec::Arr {
            addr: A,
            text: "alpha",
        },
    ];
    for p in permutations(3) {
        let recs: Vec<Rec> = p.iter().map(|&i| base[i].clone()).collect();
        let report = analyze(thread_dump(&recs));
        let t = report
            .threads
            .threads
            .iter()
            .find(|t| t.thread_serial == 11)
            .expect("thread in report");
        assert_eq!(t.name.as_deref(), Some("alpha"), "order {p:?}");
        assert_eq!(
            t.class_name.as_deref(),
            Some("java.lang.Thread"),
            "order {p:?}"
        );
    }
}

#[test]
fn several_threads_sharing_one_name_string() {
    // Threads 1..=4 all point at the same String; the String and its array
    // are placed before, between and after the thread records.
    let thr = |i: u64| Rec::Thread {
        addr: T + i * 0x100,
        name: S,
        serial: i as u32,
    };
    let s = Rec::Str { addr: S, arr: A };
    let a = Rec::Arr {
        addr: A,
        text: "pool-worker",
    };
    let layouts: Vec<Vec<Rec>> = vec![
        vec![a.clone(), s.clone(), thr(1), thr(2), thr(3), thr(4)],
        vec![thr(1), thr(2), thr(3), thr(4), s.clone(), a.clone()],
        vec![thr(1), thr(2), s.clone(), thr(3), a.clone(), thr(4)],
        vec![s.clone(), thr(1), a.clone(), thr(2), thr(3), thr(4)],
        vec![thr(1), a.clone(), thr(2), s.clone(), thr(3), thr(4)],
    ];
    for (i, recs) in layouts.iter().enumerate() {
        let report = analyze(thread_dump(recs));
        for serial in 1..=4u32 {
            let t = report
                .threads
                .threads
                .iter()
                .find(|t| t.thread_serial == serial)
                .unwrap();
            assert_eq!(
                t.name.as_deref(),
                Some("pool-worker"),
                "layout {i} thread {serial}"
            );
        }
    }
}

#[test]
fn threads_with_distinct_names_keep_their_own() {
    let recs = vec![
        Rec::Str { addr: S, arr: A },
        Rec::Thread {
            addr: T,
            name: S,
            serial: 1,
        },
        Rec::Arr {
            addr: A,
            text: "one",
        },
        Rec::Thread {
            addr: T + 0x100,
            name: S + 0x100,
            serial: 2,
        },
        Rec::Arr {
            addr: A + 0x100,
            text: "two",
        },
        Rec::Str {
            addr: S + 0x100,
            arr: A + 0x100,
        },
        Rec::Thread {
            addr: T + 0x200,
            name: 0,
            serial: 3,
        }, // null name
    ];
    let report = analyze(thread_dump(&recs));
    let name = |s: u32| {
        report
            .threads
            .threads
            .iter()
            .find(|t| t.thread_serial == s)
            .unwrap()
            .name
            .clone()
    };
    assert_eq!(name(1).as_deref(), Some("one"));
    assert_eq!(name(2).as_deref(), Some("two"));
    assert_eq!(name(3), None);
}

#[test]
fn duplicated_string_record_later_one_wins_in_every_order() {
    // Same String address twice, pointing at different arrays.
    let base = [
        Rec::Thread {
            addr: T,
            name: S,
            serial: 7,
        },
        Rec::Str { addr: S, arr: A },
        Rec::Str {
            addr: S,
            arr: A + 0x100,
        },
        Rec::Arr {
            addr: A,
            text: "first",
        },
        Rec::Arr {
            addr: A + 0x100,
            text: "second",
        },
    ];
    let mut saw_first = false;
    let mut saw_second = false;
    for p in permutations(base.len()) {
        let recs: Vec<Rec> = p.iter().map(|&i| base[i].clone()).collect();
        match expected_names(&recs).get(&7).map(String::as_str) {
            Some("first") => saw_first = true,
            Some("second") => saw_second = true,
            other => panic!("oracle gave {other:?}"),
        }
        check_thread_names(&recs, &format!("dup-string order {p:?}"));
    }
    assert!(
        saw_first && saw_second,
        "permutations exercise both outcomes"
    );
}

#[test]
fn duplicated_array_record_later_one_wins_in_every_order() {
    let base = [
        Rec::Thread {
            addr: T,
            name: S,
            serial: 7,
        },
        Rec::Str { addr: S, arr: A },
        Rec::Arr {
            addr: A,
            text: "stale",
        },
        Rec::Arr {
            addr: A,
            text: "fresh",
        },
    ];
    for p in permutations(base.len()) {
        let recs: Vec<Rec> = p.iter().map(|&i| base[i].clone()).collect();
        check_thread_names(&recs, &format!("dup-array order {p:?}"));
    }
}

#[test]
fn duplicated_thread_record_later_one_wins_in_every_order() {
    // Two thread records at one address naming different Strings.
    let base = [
        Rec::Thread {
            addr: T,
            name: S,
            serial: 3,
        },
        Rec::Thread {
            addr: T,
            name: S + 0x100,
            serial: 3,
        },
        Rec::Str { addr: S, arr: A },
        Rec::Str {
            addr: S + 0x100,
            arr: A + 0x100,
        },
        Rec::Arr {
            addr: A,
            text: "from-first-thread-record",
        },
        Rec::Arr {
            addr: A + 0x100,
            text: "from-second-thread-record",
        },
    ];
    // 720 permutations; every third keeps the run short but still covers all
    // relative positions of each pair.
    for (n, p) in permutations(base.len()).into_iter().enumerate() {
        if n % 3 != 0 {
            continue;
        }
        let recs: Vec<Rec> = p.iter().map(|&i| base[i].clone()).collect();
        check_thread_names(&recs, &format!("dup-thread order {p:?}"));
    }
}

#[test]
fn random_interleavings_with_all_duplicates_match_last_wins_oracle() {
    let base = vec![
        Rec::Thread {
            addr: T,
            name: S,
            serial: 1,
        },
        Rec::Thread {
            addr: T,
            name: S + 0x100,
            serial: 1,
        },
        Rec::Thread {
            addr: T + 0x1000,
            name: S + 0x100,
            serial: 2,
        },
        Rec::Str { addr: S, arr: A },
        Rec::Str {
            addr: S,
            arr: A + 0x100,
        },
        Rec::Str {
            addr: S + 0x100,
            arr: A + 0x200,
        },
        Rec::Str {
            addr: S + 0x100,
            arr: A,
        },
        Rec::Arr {
            addr: A,
            text: "a-old",
        },
        Rec::Arr {
            addr: A,
            text: "a-new",
        },
        Rec::Arr {
            addr: A + 0x100,
            text: "b",
        },
        Rec::Arr {
            addr: A + 0x200,
            text: "c",
        },
    ];
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for round in 0..60 {
        let mut recs = base.clone();
        rng.shuffle(&mut recs);
        check_thread_names(&recs, &format!("random round {round}"));
    }
}

#[test]
fn field_holder_scalars_follow_last_record_wins() {
    // JDK 21 layout: Thread.holder -> Thread$FieldHolder{priority, daemon, threadStatus}.
    for holder_first in [true, false] {
        for dup_holder in [false, true] {
            let mut d = RawDump::new();
            d.class(
                THREAD_CLASS,
                "java/lang/Thread",
                OBJECT,
                0,
                &[("name", T_OBJECT), ("holder", T_OBJECT)],
                &[],
            );
            d.class(
                HOLDER_CLASS,
                "java/lang/Thread$FieldHolder",
                OBJECT,
                0,
                &[
                    ("priority", T_INT),
                    ("daemon", T_BOOL),
                    ("threadStatus", T_INT),
                ],
                &[],
            );
            emit_string_classes(&mut d);
            let holder = 0x130000u64;
            let holder_rec = |d: &mut RawDump, prio: i32, daemon: u8| {
                d.instance(
                    holder,
                    HOLDER_CLASS,
                    &concat(&[&prio.to_be_bytes(), &[daemon], &5i32.to_be_bytes()]),
                );
            };
            if holder_first {
                if dup_holder {
                    holder_rec(&mut d, 3, 0);
                }
                holder_rec(&mut d, 9, 1);
            }
            d.instance(T, THREAD_CLASS, &concat(&[&id_bytes(S), &id_bytes(holder)]));
            d.instance(S, STRING_CLASS, &concat(&[&id_bytes(A), &[0]]));
            d.prim_array(A, T_BYTE, b"main");
            if !holder_first {
                if dup_holder {
                    holder_rec(&mut d, 3, 0);
                }
                holder_rec(&mut d, 9, 1);
            }
            d.thread_root(T, 1);
            let report = analyze(d.build());
            let t = &report.threads.threads[0];
            let label = format!("holder_first={holder_first} dup={dup_holder}");
            assert_eq!(t.name.as_deref(), Some("main"), "{label}");
            assert_eq!(t.priority, 9, "{label}");
            assert!(t.is_daemon, "{label}");
        }
    }
}

// ---------------------------------------------------------------------------
// System properties
// ---------------------------------------------------------------------------

const SYSTEM_CLASS: u64 = 0x2300;
const HASHTABLE_CLASS: u64 = 0x2310; // java/util/Properties (extends Hashtable)
const HASHTABLE_BASE: u64 = 0x2305; // java/util/Hashtable
const ENTRY_CLASS: u64 = 0x2320;
const ENTRY_ARR_CLASS: u64 = 0x2330;

const P_ADDR: u64 = 0x200000;
const TABLE_ADDR: u64 = 0x201000;

#[derive(Clone, Debug)]
enum PRec {
    Props {
        table: u64,
    },
    Table {
        slots: Vec<u64>,
    },
    Entry {
        addr: u64,
        key: u64,
        value: u64,
        next: u64,
    },
    Str {
        addr: u64,
        arr: u64,
    },
    Arr {
        addr: u64,
        text: String,
    },
}

fn props_dump(recs: &[PRec]) -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        SYSTEM_CLASS,
        "java/lang/System",
        OBJECT,
        0,
        &[],
        &[("props", P_ADDR)],
    );
    // System.props is a Properties: its own field comes first in the instance
    // data, Hashtable.table after it.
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
    emit_string_classes(&mut d);
    for r in recs {
        match r {
            PRec::Props { table } => d.instance(
                P_ADDR,
                HASHTABLE_CLASS,
                &concat(&[&id_bytes(0), &id_bytes(*table)]),
            ),
            PRec::Table { slots } => d.obj_array(TABLE_ADDR, ENTRY_ARR_CLASS, slots),
            PRec::Entry {
                addr,
                key,
                value,
                next,
            } => d.instance(
                *addr,
                ENTRY_CLASS,
                &concat(&[
                    &7i32.to_be_bytes(),
                    &id_bytes(*key),
                    &id_bytes(*value),
                    &id_bytes(*next),
                ]),
            ),
            PRec::Str { addr, arr } => {
                d.instance(*addr, STRING_CLASS, &concat(&[&id_bytes(*arr), &[0]]))
            }
            PRec::Arr { addr, text } => d.prim_array(*addr, T_BYTE, text.as_bytes()),
        }
    }
    d.build()
}

fn expected_props(recs: &[PRec]) -> Vec<(String, String)> {
    let mut table = None;
    let mut slots: Option<&Vec<u64>> = None;
    let mut entries: HashMap<u64, (u64, u64, u64)> = HashMap::new();
    let mut strs: HashMap<u64, u64> = HashMap::new();
    let mut arrs: HashMap<u64, &str> = HashMap::new();
    for r in recs {
        match r {
            PRec::Props { table: t } => table = Some(*t),
            PRec::Table { slots: s } => slots = Some(s),
            PRec::Entry {
                addr,
                key,
                value,
                next,
            } => {
                entries.insert(*addr, (*key, *value, *next));
            }
            PRec::Str { addr, arr } => {
                strs.insert(*addr, *arr);
            }
            PRec::Arr { addr, text } => {
                arrs.insert(*addr, text);
            }
        }
    }
    let (Some(t), Some(slots)) = (table, slots) else {
        return Vec::new();
    };
    assert_eq!(t, TABLE_ADDR);
    let decode = |a: u64| -> Option<String> {
        strs.get(&a)
            .and_then(|arr| arrs.get(arr))
            .map(|s| s.to_string())
    };
    let mut pairs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &slot in slots {
        let mut cur = slot;
        while cur != 0 && seen.insert(cur) {
            let Some(&(k, v, n)) = entries.get(&cur) else {
                break;
            };
            if let (Some(k), Some(v)) = (decode(k), decode(v)) {
                if !k.is_empty() {
                    pairs.push((k, v));
                }
            }
            cur = n;
        }
    }
    pairs.sort();
    pairs.dedup();
    pairs
}

/// Four properties in a Hashtable: two directly in slots, one chained via `next`.
fn props_base() -> Vec<PRec> {
    let props = [
        ("java.version", "17.0.2"),
        ("java.vm.version", "17.0.2+8-86"),
        ("user.dir", "/work/app"),
        ("file.encoding", "UTF-8"),
    ];
    let (e, k, v, ka, va) = (
        0x210000u64,
        0x220000u64,
        0x230000u64,
        0x240000u64,
        0x250000u64,
    );
    let mut recs = vec![
        PRec::Props { table: TABLE_ADDR },
        // slots: 0 -> E0 -> E3 (chain), 2 -> E1, 3 -> E2
        PRec::Table {
            slots: vec![e, 0, e + 0x100, e + 0x200],
        },
    ];
    for (i, (key, val)) in props.iter().enumerate() {
        let i = i as u64;
        recs.push(PRec::Entry {
            addr: e + i * 0x100,
            key: k + i * 0x100,
            value: v + i * 0x100,
            next: if i == 0 { e + 0x300 } else { 0 },
        });
        recs.push(PRec::Str {
            addr: k + i * 0x100,
            arr: ka + i * 0x100,
        });
        recs.push(PRec::Str {
            addr: v + i * 0x100,
            arr: va + i * 0x100,
        });
        recs.push(PRec::Arr {
            addr: ka + i * 0x100,
            text: key.to_string(),
        });
        recs.push(PRec::Arr {
            addr: va + i * 0x100,
            text: val.to_string(),
        });
    }
    // Entry 3 is only reachable through E0.next (index 3 above is "file.encoding").
    // Table slot 3 -> e+0x200 (user.dir) so file.encoding (e+0x300) is chain-only.
    recs
}

fn assert_props(report: &Report, expected: &[(String, String)], label: &str) {
    let got: Vec<(String, String)> = report
        .overview
        .system_properties
        .iter()
        .map(|p| (p.key.clone(), p.value.clone()))
        .collect();
    assert_eq!(got, expected, "{label}");
}

#[test]
fn system_properties_decode_in_dependency_order_and_reverse() {
    let base = props_base();
    let expected = expected_props(&base);
    assert_eq!(expected.len(), 4, "oracle sanity: {expected:?}");

    // referrers first (everything stored AFTER its referrer)
    let rank_fwd = |r: &PRec| match r {
        PRec::Props { .. } => 0,
        PRec::Table { .. } => 1,
        PRec::Entry { .. } => 2,
        PRec::Str { .. } => 3,
        PRec::Arr { .. } => 4,
    };
    let mut fwd = base.clone();
    fwd.sort_by_key(rank_fwd);
    let mut rev = base.clone();
    rev.sort_by_key(|r| 10 - rank_fwd(r));

    for (label, recs) in [
        ("referrers-first", &fwd),
        ("referents-first", &rev),
        ("as-built", &base),
    ] {
        let report = analyze(props_dump(recs));
        assert_props(&report, &expected, label);
        assert_eq!(
            report.overview.jvm_version.as_deref(),
            Some("17.0.2+8-86"),
            "{label}"
        );
    }
}

#[test]
fn system_properties_match_last_wins_oracle_under_shuffles_and_duplicates() {
    let mut base = props_base();
    // Duplicated String record for "user.dir"'s key (later record points elsewhere
    // in some orders) and a duplicated array for a value.
    base.push(PRec::Str {
        addr: 0x220000 + 0x200,
        arr: 0x240000 + 0x300,
    }); // key of E2 -> "file.encoding" array
    base.push(PRec::Arr {
        addr: 0x250000 + 0x100,
        text: "99.9-dup".into(),
    }); // value of java.vm.version
    base.push(PRec::Entry {
        addr: 0x210000 + 0x200,
        key: 0x220000 + 0x300,
        value: 0x230000 + 0x200,
        next: 0,
    });
    let mut rng = Rng(0xDEAD_BEEF_0BAD_F00D);
    let mut distinct = std::collections::HashSet::new();
    for round in 0..80 {
        let mut recs = base.clone();
        rng.shuffle(&mut recs);
        let expected = expected_props(&recs);
        distinct.insert(format!("{expected:?}"));
        let report = analyze(props_dump(&recs));
        assert_props(&report, &expected, &format!("round {round}: {recs:#?}"));
    }
    assert!(
        distinct.len() > 1,
        "shuffles should exercise different last-wins outcomes"
    );
}

// ---------------------------------------------------------------------------
// Phase-0 memoisation: shallow size + histogram index per class
// ---------------------------------------------------------------------------

const C_A: u64 = 0x3000;
const C_B: u64 = 0x3010;
const C_C: u64 = 0x3020;
const C_DUP1: u64 = 0x3030;
const C_DUP2: u64 = 0x3040;
const C_ARR_A: u64 = 0x3050;
const C_ARR_DUP1: u64 = 0x3060;
const C_ANCHOR: u64 = 0x3070;
const C_OBJARR: u64 = 0x3080;
const C_LOADER: u64 = 0x3090;
const LOADER1: u64 = 0xAA0000;
const LOADER2: u64 = 0xBB0000;

#[derive(Clone, Copy, Debug)]
enum Obj {
    A,
    Dup1,
    B,
    Dup2,
    ByteArr(usize),
    IntArr(usize),
    LongArr(usize),
    CharArr(usize),
    ArrA(usize),
    ArrDup1(usize),
    C,
}

fn hist_dump(order: &[Obj]) -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        C_A,
        "com/x/A",
        OBJECT,
        0,
        &[("o1", T_OBJECT), ("o2", T_OBJECT), ("i", T_INT)],
        &[],
    );
    // B has a superclass with fields: own long + inherited 2 refs + int.
    d.class(C_B, "com/x/B", C_A, 0, &[("l", T_LONG)], &[]);
    d.class(C_C, "com/x/C", OBJECT, 0, &[], &[]);
    d.class(C_DUP1, "com/x/Dup", OBJECT, LOADER1, &[], &[]);
    d.class(C_DUP2, "com/x/Dup", OBJECT, LOADER2, &[("x", T_INT)], &[]);
    d.class(C_ARR_A, "[Lcom/x/A;", OBJECT, 0, &[], &[]);
    d.class(C_ARR_DUP1, "[Lcom/x/Dup;", OBJECT, LOADER1, &[], &[]);
    d.class(C_OBJARR, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    d.class(C_LOADER, "com/x/Loader", OBJECT, 0, &[], &[]);
    let anchor_arr = 0x400000u64;
    d.class(
        C_ANCHOR,
        "com/x/Anchor",
        OBJECT,
        0,
        &[],
        &[("root", anchor_arr)],
    );
    d.instance(LOADER1, C_LOADER, &[]);
    d.instance(LOADER2, C_LOADER, &[]);

    let mut ids = Vec::new();
    for (i, o) in order.iter().enumerate() {
        let id = 0x100000 + (i as u64) * 0x10000;
        ids.push(id);
        match *o {
            Obj::A => d.instance(id, C_A, &[0; 20]),
            Obj::B => d.instance(id, C_B, &[0; 28]),
            Obj::C => d.instance(id, C_C, &[]),
            Obj::Dup1 => d.instance(id, C_DUP1, &[]),
            Obj::Dup2 => d.instance(id, C_DUP2, &[0; 4]),
            Obj::ByteArr(n) => d.prim_array(id, T_BYTE, &vec![0; n]),
            Obj::IntArr(n) => d.prim_array(id, T_INT, &vec![0; n * 4]),
            Obj::LongArr(n) => d.prim_array(id, T_LONG, &vec![0; n * 8]),
            Obj::CharArr(n) => d.prim_array(id, T_CHAR, &vec![0; n * 2]),
            Obj::ArrA(n) => d.obj_array(id, C_ARR_A, &vec![0; n]),
            Obj::ArrDup1(n) => d.obj_array(id, C_ARR_DUP1, &vec![0; n]),
        }
    }
    let mut elems = ids;
    elems.push(LOADER1);
    elems.push(LOADER2);
    d.obj_array(anchor_arr, C_OBJARR, &elems);
    d.build()
}

fn interleaved() -> Vec<Obj> {
    use Obj::*;
    vec![
        A,
        Dup1,
        B,
        Dup2,
        A,
        ByteArr(10),
        IntArr(3),
        B,
        ArrA(3),
        Dup2,
        ArrDup1(0),
        LongArr(2),
        ByteArr(1),
        C,
        CharArr(5),
        ArrA(0),
        Dup1,
    ]
}

/// (pretty class, loader id) -> (instances, shallow)
fn rows(report: &Report) -> HashMap<(String, u64), (u64, u64)> {
    let mut m = HashMap::new();
    for r in &report.overview.histogram {
        let prev = m.insert(
            (r.pretty_class.clone(), r.loader_id),
            (r.instances, r.shallow),
        );
        assert!(
            prev.is_none(),
            "duplicate histogram row {:?}/{:#x}",
            r.pretty_class,
            r.loader_id
        );
    }
    m
}

#[test]
fn histogram_rows_match_hand_computed_sizes_for_interleaved_classes() {
    let report = analyze(hist_dump(&interleaved()));
    let rows = rows(&report);
    let get = |name: &str, loader: u64| -> (u64, u64) {
        *rows.get(&(name.to_string(), loader)).unwrap_or_else(|| {
            panic!(
                "no row {name:?}/{loader:#x}; rows: {:#?}",
                report.overview.histogram
            )
        })
    };
    // ptr = ref = 8 (array ids are spaced so no compressed-oops overlap), header 16.
    // A: 16 + 2*8 + 4 = 36 -> 40.   B (super A): 36 + 8 = 44 -> 48.
    assert_eq!(get("com.x.A", 0), (2, 80));
    assert_eq!(get("com.x.B", 0), (2, 96));
    assert_eq!(get("com.x.C", 0), (1, 16));
    // Same class name, different loaders -> distinct rows.
    assert_eq!(get("com.x.Dup", LOADER1), (2, 32)); // 16 each
    assert_eq!(get("com.x.Dup", LOADER2), (2, 48)); // 16 + 4 -> 24 each
    // Object arrays: 8+8+4 + 8n, aligned: n=3 -> 44 -> 48, n=0 -> 20 -> 24.
    assert_eq!(get("com.x.A[]", 0), (2, 48 + 24));
    assert_eq!(get("com.x.Dup[]", LOADER1), (1, 24));
    // Primitive arrays: 20 + bytes, aligned: byte[10] 30 -> 32, byte[1] 21 -> 24.
    assert_eq!(get("byte[]", 0), (2, 32 + 24));
    assert_eq!(get("int[]", 0), (1, 32)); // 20 + 12
    assert_eq!(get("long[]", 0), (1, 40)); // 20 + 16 = 36 -> 40
    assert_eq!(get("char[]", 0), (1, 32)); // 20 + 10 = 30 -> 32
    // Anchor array: 20 + 8 * (17 objects + 2 loaders) = 172 -> 176.
    assert_eq!(get("java.lang.Object[]", 0), (1, 176));
    assert_eq!(get("com.x.Loader", 0), (2, 32));
    // Class objects: one per declared class; only Anchor has a static (8 bytes).
    let (n_class_objs, class_shallow) = get("java.lang.Class", 0);
    assert_eq!(n_class_objs, 11);
    assert_eq!(class_shallow, 8);
}

#[test]
fn histogram_is_independent_of_how_objects_are_interleaved() {
    let a = interleaved();
    // Same multiset grouped by class instead of interleaved, plus reversed.
    let mut grouped = a.clone();
    grouped.sort_by_key(|o| format!("{:?}", std::mem::discriminant(o)));
    let mut reversed = a.clone();
    reversed.reverse();
    let base = rows(&analyze(hist_dump(&a)));
    for (label, order) in [("grouped", grouped), ("reversed", reversed)] {
        assert_eq!(rows(&analyze(hist_dump(&order))), base, "{label}");
    }
}

#[test]
fn histogram_order_is_deterministic_and_retained_descending() {
    let order = interleaved();
    let r1 = analyze(hist_dump(&order));
    let r2 = analyze(hist_dump(&order));
    let key = |r: &Report| -> Vec<(String, u64, u64, u64, u64)> {
        r.overview
            .histogram
            .iter()
            .map(|h| {
                (
                    h.pretty_class.clone(),
                    h.loader_id,
                    h.instances,
                    h.shallow,
                    h.retained,
                )
            })
            .collect()
    };
    assert_eq!(key(&r1), key(&r2));
    let ret: Vec<u64> = r1.overview.histogram.iter().map(|h| h.retained).collect();
    assert!(
        ret.windows(2).all(|w| w[0] >= w[1]),
        "retained desc: {ret:?}"
    );
}

#[test]
fn instance_and_object_array_sharing_a_class_id_share_one_row() {
    // A class id used both by an instance and as an Object[] array-class id maps
    // to one histogram key (the class address), as before the memoisation.
    let mut d = RawDump::new();
    let anchor = 0x400000u64;
    d.class(C_C, "com/x/C", OBJECT, 0, &[], &[("root", anchor)]);
    d.class(C_OBJARR, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    d.instance(0x100000, C_C, &[]); // 16 bytes
    d.obj_array(0x110000, C_C, &[]); // 24 bytes
    d.instance(0x120000, C_C, &[]); // 16 bytes
    d.obj_array(anchor, C_OBJARR, &[0x100000, 0x110000, 0x120000]);
    let rows = rows(&analyze(d.build()));
    assert_eq!(rows.get(&("com.x.C".to_string(), 0)), Some(&(3, 56)));
}

// ---------------------------------------------------------------------------
// Zero-instance classes whose statics retain memory
// ---------------------------------------------------------------------------

#[test]
fn zero_instance_class_with_big_static_stays_in_histogram() {
    let mut d = RawDump::new();
    let big = 0x100000u64;
    let small = 0x200000u64;
    d.class(
        0x3000,
        "com/x/StaticHolder",
        OBJECT,
        0,
        &[],
        &[("big", big)],
    );
    d.class(
        0x3010,
        "com/x/SmallStatic",
        OBJECT,
        0,
        &[],
        &[("tiny", small)],
    );
    d.class(0x3020, "com/x/NoStatics", OBJECT, 0, &[], &[]);
    d.prim_array(big, T_BYTE, &vec![0u8; 64 * 1024]);
    d.prim_array(small, T_BYTE, &vec![0u8; 100]);
    let report = analyze(d.build());

    let holder = report
        .overview
        .histogram
        .iter()
        .find(|h| h.pretty_class == "com.x.StaticHolder")
        .unwrap_or_else(|| {
            panic!(
                "zero-instance class retaining 64 KiB through a static was dropped: {:#?}",
                report
                    .overview
                    .histogram
                    .iter()
                    .map(|h| &h.pretty_class)
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(holder.instances, 0);
    // class object (8 bytes of statics) + byte[65536] = 20 + 65536 -> 65560
    assert_eq!(holder.retained, 8 + 65_560, "{holder:?}");

    // Small zero-instance classes are still dropped and counted.
    for name in ["com.x.SmallStatic", "com.x.NoStatics"] {
        assert!(
            report
                .overview
                .histogram
                .iter()
                .all(|h| h.pretty_class != name),
            "{name} should have been dropped"
        );
    }
    assert!(report.overview.classes_without_instances >= 2);
    for h in &report.overview.histogram {
        assert!(h.instances > 0 || h.retained >= 16 * 1024, "{h:?}");
    }

    // Dropped rows' retained bytes are reported once the model carries the field.
    let v = serde_json::to_value(&report).unwrap();
    if let Some(n) = v["overview"]["classes_without_instances_retained"].as_u64() {
        // SmallStatic: 8 + 120 (20 + 100 -> 120); NoStatics: 0; Object: 0.
        assert_eq!(n, 8 + 120, "classes_without_instances_retained");
    }
}

// ---------------------------------------------------------------------------
// Thread `dominant_retained_class`: ties break by class name, every run
// ---------------------------------------------------------------------------

#[test]
fn thread_dominant_retained_class_breaks_ties_by_class_name() {
    let mut d = RawDump::new();
    d.class(
        THREAD_CLASS,
        "java/lang/Thread",
        OBJECT,
        0,
        &[("name", T_OBJECT)],
        &[],
    );
    for (i, n) in ["com/x/Zeta", "com/x/Alpha", "com/x/Mid", "com/x/Beta"]
        .iter()
        .enumerate()
    {
        d.class(0x4000 + i as u64 * 0x10, n, OBJECT, 0, &[], &[]);
    }
    d.instance(T, THREAD_CLASS, &id_bytes(0));
    // Four equally sized (16 byte) objects of four classes, all stack locals of thread 5.
    for i in 0..4u64 {
        d.instance(0x300000 + i * 0x100, 0x4000 + i * 0x10, &[]);
    }
    d.thread_root(T, 5);
    for i in 0..4u64 {
        // ROOT_JAVA_FRAME: object id, thread serial, frame number
        let mut b = vec![0x03u8];
        b.extend_from_slice(&(0x300000 + i * 0x100).to_be_bytes());
        b.extend_from_slice(&5u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        d.raw_heap(&b);
    }
    let bytes = d.build();
    // HashMap iteration order differs per map instance: repeat to catch it.
    for run in 0..12 {
        let src = HprofSource::from_bytes(bytes.clone(), "locals.hprof");
        let opts = AnalyzeOptions {
            thread_locals_per_thread: 10,
            ..AnalyzeOptions::default()
        };
        let (report, _) = hprof_analyzer::analyze_to_report_with_retained(&src, &opts).unwrap();
        let t = report
            .threads
            .threads
            .iter()
            .find(|t| t.thread_serial == 5)
            .unwrap();
        assert!(t.local_root_count >= 4, "run {run}: locals not seen: {t:?}");
        assert_eq!(t.dominant_retained_class, "com.x.Alpha", "run {run}: {t:?}");
    }
}
