//! Property tests over generated heap dumps with REAL reference graphs.
//!
//! `tests/fuzzing.rs` covers random bytes and truncation, but its synthetic
//! generator dumps classes without fields and points every array element and
//! root at a non-existent ID — so the reference-graph build (2a degree count,
//! 2b CSR fill, inbound transpose, dominators) barely runs. That is exactly
//! where the production crash `index out of bounds: the len is N but the index
//! is N` (chunkvec.rs, a 2a/2b edge-count divergence) lives.
//!
//! These tests run in-process (fast; test builds unwind, so proptest catches
//! and shrinks a panic to a minimal dump) and check two properties:
//!
//! 1. `prop_no_panic_*`: the analyzer never panics — on well-formed graphs,
//!    on graphs with structural oddities (duplicate objects, undumped classes,
//!    instance data shorter/longer than the class layout, …) and on byte-level
//!    mutations of a well-formed dump.
//! 2. `prop_well_formed_dump_needs_no_fwd_rebuild`: on a WELL-FORMED dump the
//!    2a count and 2b fill must agree, i.e. the mismatch repair never runs. A
//!    failure here is a genuine 2a/2b divergence — a root-cause candidate for
//!    the production crash — shrunk to a minimal reproducer.
//!
//! Case counts honour `PROPTEST_CASES` for longer local soak runs.

use hprof_analyzer::{AnalyzeOptions, HprofSource};
use proptest::prelude::*;

// ── HPROF type codes ────────────────────────────────────────────────────────
const T_OBJECT: u8 = 2;
const BASIC_TYPES: [u8; 9] = [T_OBJECT, 4, 5, 6, 7, 8, 9, 10, 11]; // obj,bool,char,float,double,byte,short,int,long

fn type_size(t: u8, id_size: usize) -> usize {
    match t {
        T_OBJECT => id_size,
        4 | 8 => 1,
        5 | 9 => 2,
        6 | 10 => 4,
        7 | 11 => 8,
        _ => unreachable!(),
    }
}

/// Class and field names partly drawn from names the analyzer special-cases,
/// so field-decode, weak-reference exclusion, string/collection analyses and
/// thread handling all see (randomly shaped) input.
const CLASS_NAMES: &[&str] = &[
    "java/lang/Object",
    "java/lang/String",
    "java/lang/Thread",
    "java/lang/VirtualThread",
    "java/lang/ThreadLocal$ThreadLocalMap",
    "java/lang/ThreadLocal$ThreadLocalMap$Entry",
    "java/lang/ref/WeakReference",
    "java/lang/ref/SoftReference",
    "java/lang/ref/Finalizer",
    "java/lang/Class",
    "java/lang/ClassLoader",
    "java/lang/System",
    "java/lang/Integer",
    "java/lang/Long",
    "java/util/HashMap",
    "java/util/HashMap$Node",
    "java/util/ArrayList",
    "java/util/LinkedList$Node",
    "java/util/concurrent/ConcurrentHashMap",
    "java/nio/DirectByteBuffer",
    "java/util/Properties",
    "com/example/Cache",
    "com/example/Node",
];
const FIELD_NAMES: &[&str] = &[
    "value",
    "coder",
    "hash",
    "referent",
    "queue",
    "next",
    "table",
    "key",
    "val",
    "size",
    "elementData",
    "threadLocals",
    "name",
    "props",
    "capacity",
    "address",
    "count",
    "parent",
    "first",
    "last",
    "item",
    "x",
];

// ── Plan: a structured description of a dump, serialized below ─────────────

#[derive(Debug, Clone)]
struct ClassPlan {
    name: usize,              // index into CLASS_NAMES
    super_of: Option<usize>,  // index of an EARLIER class (acyclic) — inherited fields
    fields: Vec<(usize, u8)>, // (field name index, type)
    statics: Vec<(usize, u8, RefPick)>,
    dumped: bool, // false → instances reference an undumped class
}

/// How a reference slot is filled. Resolved against the final ID space at
/// serialization time, so shrinking stays meaningful.
#[derive(Debug, Clone, Copy)]
enum RefPick {
    Null,
    Object(usize), // object index (mod n_objects)
    Class(usize),  // class index (mod n_classes)
    SelfRef,
    Dangling(u16), // an ID that no record defines
}

#[derive(Debug, Clone)]
enum ObjKind {
    Instance {
        class: usize,
        refs: Vec<RefPick>,
        len_delta: i8,
    },
    ObjArray {
        elem_class: usize,
        elems: Vec<RefPick>,
    },
    PrimArray {
        ty: u8,
        count: u8,
    },
}

#[derive(Debug, Clone, Copy)]
enum RootPick {
    Unknown(RefPick),
    JniGlobal(RefPick),
    StickyClass(usize),
    MonitorUsed(RefPick),
    /// ROOT_THREAD_OBJ for object idx with thread serial; frames → JAVA_FRAME
    /// locals referencing objects (synthetic thread→local edges).
    Thread {
        obj: usize,
        serial: u8,
        locals: [RefPick; 3],
        n_locals: u8,
    },
    /// JAVA_FRAME/JNI_LOCAL with a thread serial that may not exist.
    JavaFrame {
        target: RefPick,
        serial: u8,
    },
}

#[derive(Debug, Clone)]
struct DumpPlan {
    id8: bool,
    classes: Vec<ClassPlan>,
    objects: Vec<ObjKind>,
    roots: Vec<RootPick>,
    /// Sub-record order: a permutation seed + segment split points.
    shuffle_seed: u64,
    /// Object address layout: 0 = dense, 1 = sparse with random (sometimes
    /// huge) gaps, 2 = high base (≥2³¹ for 4-byte IDs, ZGC-like high bits for
    /// 8-byte IDs) with gaps. Exercises IdMap blocks/gaps and ID sign handling.
    addr_mode: u8,
    addr_seed: u64,
    n_segments: u8,
    // Structural oddities (all false ⇒ well-formed dump).
    dup_objects: Vec<usize>,   // object indices dumped a second time
    dup_classes: Vec<usize>,   // class indices dumped a second time
    early_heap_dump_end: bool, // HEAP_DUMP_END before the last segment
    bad_instance_len: bool,    // honour ObjKind::Instance::len_delta
    super_cycle: bool,         // class 0's superclass closes a cycle (self if 1 class)
}

impl DumpPlan {
    fn is_well_formed(&self) -> bool {
        self.dup_objects.is_empty()
            && self.dup_classes.is_empty()
            && !self.early_heap_dump_end
            && !self.bad_instance_len
            && !self.super_cycle
            && self.classes.iter().all(|c| c.dumped)
    }
}

// ── Strategies ──────────────────────────────────────────────────────────────

fn ref_pick() -> impl Strategy<Value = RefPick> {
    prop_oneof![
        2 => Just(RefPick::Null),
        6 => any::<usize>().prop_map(RefPick::Object),
        2 => any::<usize>().prop_map(RefPick::Class),
        1 => Just(RefPick::SelfRef),
        1 => any::<u16>().prop_map(RefPick::Dangling),
    ]
}

fn class_plan(max_super: usize) -> impl Strategy<Value = ClassPlan> {
    (
        0..CLASS_NAMES.len(),
        prop::option::weighted(0.4, 0..max_super.max(1)),
        prop::collection::vec(
            (0..FIELD_NAMES.len(), prop::sample::select(&BASIC_TYPES[..])),
            0..6,
        ),
        prop::collection::vec(
            (
                0..FIELD_NAMES.len(),
                prop::sample::select(&BASIC_TYPES[..]),
                ref_pick(),
            ),
            0..3,
        ),
        prop::bool::weighted(0.95),
    )
        .prop_map(move |(name, sup, fields, statics, dumped)| ClassPlan {
            name,
            super_of: if max_super == 0 { None } else { sup },
            fields,
            statics,
            dumped,
        })
}

fn obj_kind() -> impl Strategy<Value = ObjKind> {
    prop_oneof![
        6 => (any::<usize>(), prop::collection::vec(ref_pick(), 0..12), -3i8..=3)
            .prop_map(|(class, refs, len_delta)| ObjKind::Instance { class, refs, len_delta }),
        2 => (any::<usize>(), prop::collection::vec(ref_pick(), 0..64))
            .prop_map(|(elem_class, elems)| ObjKind::ObjArray { elem_class, elems }),
        1 => (prop::sample::select(&[4u8, 5, 6, 7, 8, 9, 10, 11][..]), any::<u8>())
            .prop_map(|(ty, count)| ObjKind::PrimArray { ty, count: count % 40 }),
    ]
}

fn root_pick() -> impl Strategy<Value = RootPick> {
    prop_oneof![
        3 => ref_pick().prop_map(RootPick::Unknown),
        1 => ref_pick().prop_map(RootPick::JniGlobal),
        2 => any::<usize>().prop_map(RootPick::StickyClass),
        1 => ref_pick().prop_map(RootPick::MonitorUsed),
        2 => (any::<usize>(), 1u8..6, [ref_pick(), ref_pick(), ref_pick()], 0u8..=3)
            .prop_map(|(obj, serial, locals, n_locals)| RootPick::Thread { obj, serial, locals, n_locals }),
        1 => (ref_pick(), 0u8..8).prop_map(|(target, serial)| RootPick::JavaFrame { target, serial }),
    ]
}

/// Classes are generated one by one so `super_of` can only name an earlier class.
fn classes() -> impl Strategy<Value = Vec<ClassPlan>> {
    (1usize..=6).prop_flat_map(|n| {
        let per: Vec<_> = (0..n).map(class_plan).collect();
        per
    })
}

fn dump_plan(well_formed: bool) -> impl Strategy<Value = DumpPlan> {
    (
        prop::bool::weighted(0.5),
        classes(),
        prop_oneof![3 => prop::collection::vec(obj_kind(), 0..60), 1 => prop::collection::vec(obj_kind(), 60..200)],
        prop::collection::vec(root_pick(), 0..24),
        (any::<u64>(), 0u8..=2, any::<u64>()),
        1u8..=12,
        prop::collection::vec(any::<usize>(), 0..4),
        prop::collection::vec(any::<usize>(), 0..2),
        prop::bool::weighted(0.15),
        (prop::bool::weighted(0.3), prop::bool::weighted(0.1)),
    )
        .prop_map(
            move |(
                id8,
                mut classes,
                objects,
                roots,
                (shuffle_seed, addr_mode, addr_seed),
                n_segments,
                dup_objects,
                dup_classes,
                early_end,
                (bad_len, super_cycle),
            )| {
                if well_formed {
                    for c in &mut classes {
                        c.dumped = true;
                    }
                }
                DumpPlan {
                    id8,
                    classes,
                    objects,
                    roots,
                    shuffle_seed,
                    addr_mode,
                    addr_seed,
                    n_segments,
                    dup_objects: if well_formed { vec![] } else { dup_objects },
                    dup_classes: if well_formed { vec![] } else { dup_classes },
                    early_heap_dump_end: !well_formed && early_end,
                    bad_instance_len: !well_formed && bad_len,
                    super_cycle: !well_formed && super_cycle,
                }
            },
        )
}

// ── Serialization ───────────────────────────────────────────────────────────

struct W {
    id_size: usize,
}

impl W {
    fn id(&self, b: &mut Vec<u8>, v: u64) {
        if self.id_size == 8 {
            b.extend_from_slice(&v.to_be_bytes());
        } else {
            b.extend_from_slice(&(v as u32).to_be_bytes());
        }
    }
    fn u4(b: &mut Vec<u8>, v: u32) {
        b.extend_from_slice(&v.to_be_bytes());
    }
    fn u2(b: &mut Vec<u8>, v: u16) {
        b.extend_from_slice(&v.to_be_bytes());
    }
    fn record(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
        out.push(tag);
        W::u4(out, 0); // time delta
        W::u4(out, body.len() as u32);
        out.extend_from_slice(body);
    }
}

/// Deterministic xorshift for the record shuffle (shrinks with the seed).
fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state | 1;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn serialize(p: &DumpPlan) -> Vec<u8> {
    let id_size = if p.id8 { 8 } else { 4 };
    let w = W { id_size };
    let nc = p.classes.len();
    let no = p.objects.len();

    // ID layout: strings 0x10.., classes 0x1000.., objects 0x100000.. (8-aligned,
    // so the IdMap sees realistic sparse addresses), dangling 0x7000_0000+.
    let class_id = |i: usize| 0x1000u64 + (i as u64) * 0x10;
    let obj_ids: Vec<u64> = {
        let mut st = p.addr_seed;
        let (mut a, limit) = match (p.addr_mode, p.id8) {
            (2, true) => (0x0000_4000_0000_0000u64, u64::MAX / 2),
            (2, false) => (0x8000_0000u64, 0xF000_0000u64),
            (_, true) => (0x10_0000u64, u64::MAX / 2),
            (_, false) => (0x10_0000u64, 0x6F00_0000u64),
        };
        let mut v = Vec::with_capacity(no);
        for _ in 0..no {
            v.push(a);
            let r = xorshift(&mut st);
            let mut step = 8 * (1 + (r % 8));
            if p.addr_mode != 0 && r % 7 == 0 {
                // Occasional huge gap (well past an IdMap block span).
                let bits = if p.id8 {
                    20 + (r >> 8) % 24
                } else {
                    16 + (r >> 8) % 8
                };
                step += (1u64 << bits) & !7;
            }
            // Strictly increasing (unique IDs); past `limit` fall back to
            // 8-byte steps (≤200 objects stay clear of the dangling range).
            a = if a.saturating_add(step) > limit {
                a + 8
            } else {
                a + step
            };
        }
        v
    };
    let obj_id = |i: usize| obj_ids[i];
    let resolve = |r: RefPick, me: Option<u64>| -> u64 {
        match r {
            RefPick::Null => 0,
            RefPick::Object(i) if no > 0 => obj_id(i % no),
            RefPick::Object(_) => 0,
            RefPick::Class(i) => class_id(i % nc),
            RefPick::SelfRef => me.unwrap_or(0),
            RefPick::Dangling(d) => 0x7000_0000u64 + (d as u64) * 8,
        }
    };

    let mut out = Vec::new();
    out.extend_from_slice(b"JAVA PROFILE 1.0.2\0");
    W::u4(&mut out, id_size as u32);
    out.extend_from_slice(&0u64.to_be_bytes());

    // Strings: class names (0x10+i) and field names (0x400+i).
    for (i, n) in CLASS_NAMES.iter().enumerate() {
        let mut b = Vec::new();
        w.id(&mut b, 0x10 + i as u64);
        b.extend_from_slice(n.as_bytes());
        W::record(&mut out, 0x01, &b);
    }
    for (i, n) in FIELD_NAMES.iter().enumerate() {
        let mut b = Vec::new();
        w.id(&mut b, 0x400 + i as u64);
        b.extend_from_slice(n.as_bytes());
        W::record(&mut out, 0x01, &b);
    }
    // LOAD_CLASS for every class (also undumped ones, like a real JVM can).
    for (i, c) in p.classes.iter().enumerate() {
        let mut b = Vec::new();
        W::u4(&mut b, (i + 1) as u32);
        w.id(&mut b, class_id(i));
        W::u4(&mut b, 0);
        w.id(&mut b, 0x10 + c.name as u64);
        W::record(&mut out, 0x02, &b);
    }
    // A STACK_TRACE per possible thread serial (1..=5) so thread roots resolve.
    for serial in 1u32..=5 {
        let mut b = Vec::new();
        W::u4(&mut b, 100 + serial); // stack trace serial
        W::u4(&mut b, serial); // thread serial
        W::u4(&mut b, 0); // frames
        W::record(&mut out, 0x05, &b);
    }

    // Full instance-field layout = own fields, then super's, then super's super…
    let layout = |ci: usize| -> Vec<u8> {
        let mut types = Vec::new();
        let mut cur = Some(ci);
        let mut guard = 0;
        while let Some(c) = cur {
            types.extend(p.classes[c].fields.iter().map(|&(_, t)| t));
            cur = p.classes[c].super_of;
            guard += 1;
            if guard > nc {
                break;
            }
        }
        types
    };

    // ── Heap sub-records ──
    let mut subs: Vec<Vec<u8>> = Vec::new();

    let class_dump = |i: usize| -> Vec<u8> {
        let c = &p.classes[i];
        let mut b = vec![0x20u8];
        w.id(&mut b, class_id(i));
        W::u4(&mut b, 0);
        // super_cycle: class 0 (the root of every acyclic chain) points at
        // the last class, closing a loop (a self-loop with one class).
        let sup = if p.super_cycle && i == 0 {
            Some(nc - 1)
        } else {
            c.super_of
        };
        w.id(&mut b, sup.map(class_id).unwrap_or(0));
        for _ in 0..5 {
            w.id(&mut b, 0); // loader, signers, domain, reserved×2
        }
        let inst_size: usize = layout(i).iter().map(|&t| type_size(t, id_size)).sum();
        W::u4(&mut b, inst_size as u32);
        W::u2(&mut b, 0); // constant pool
        W::u2(&mut b, c.statics.len() as u16);
        for &(fname, t, r) in &c.statics {
            w.id(&mut b, 0x400 + fname as u64);
            b.push(t);
            if t == T_OBJECT {
                w.id(&mut b, resolve(r, Some(class_id(i))));
            } else {
                b.extend(std::iter::repeat_n(0x5Au8, type_size(t, id_size)));
            }
        }
        W::u2(&mut b, c.fields.len() as u16);
        for &(fname, t) in &c.fields {
            w.id(&mut b, 0x400 + fname as u64);
            b.push(t);
        }
        b
    };
    for i in 0..nc {
        if p.classes[i].dumped {
            subs.push(class_dump(i));
        }
    }
    for &d in &p.dup_classes {
        let i = d % nc;
        if p.classes[i].dumped {
            subs.push(class_dump(i));
        }
    }

    let object_rec = |i: usize| -> Vec<u8> {
        let me = obj_id(i);
        match &p.objects[i] {
            ObjKind::Instance {
                class,
                refs,
                len_delta,
            } => {
                let ci = class % nc;
                let mut data = Vec::new();
                let mut ri = 0;
                for t in layout(ci) {
                    if t == T_OBJECT {
                        let r = refs.get(ri).copied().unwrap_or(RefPick::Null);
                        ri += 1;
                        w.id(&mut data, resolve(r, Some(me)));
                    } else {
                        data.extend(std::iter::repeat_n(0x11u8, type_size(t, id_size)));
                    }
                }
                if p.bad_instance_len {
                    let d = *len_delta as isize;
                    if d < 0 {
                        let keep = data.len().saturating_sub((-d) as usize);
                        data.truncate(keep);
                    } else {
                        data.extend(std::iter::repeat_n(0xEEu8, d as usize));
                    }
                }
                let mut b = vec![0x21u8];
                w.id(&mut b, me);
                W::u4(&mut b, 0);
                w.id(&mut b, class_id(ci));
                W::u4(&mut b, data.len() as u32);
                b.extend_from_slice(&data);
                b
            }
            ObjKind::ObjArray { elem_class, elems } => {
                let mut b = vec![0x22u8];
                w.id(&mut b, me);
                W::u4(&mut b, 0);
                W::u4(&mut b, elems.len() as u32);
                w.id(&mut b, class_id(elem_class % nc));
                for &e in elems {
                    w.id(&mut b, resolve(e, Some(me)));
                }
                b
            }
            ObjKind::PrimArray { ty, count } => {
                let mut b = vec![0x23u8];
                w.id(&mut b, me);
                W::u4(&mut b, 0);
                W::u4(&mut b, *count as u32);
                b.push(*ty);
                b.extend(std::iter::repeat_n(
                    0x41u8,
                    *count as usize * type_size(*ty, id_size),
                ));
                b
            }
        }
    };
    for i in 0..no {
        subs.push(object_rec(i));
    }
    for &d in &p.dup_objects {
        if no > 0 {
            subs.push(object_rec(d % no));
        }
    }

    for r in &p.roots {
        let mut b = Vec::new();
        match *r {
            RootPick::Unknown(t) => {
                b.push(0xFF);
                w.id(&mut b, resolve(t, None));
            }
            RootPick::JniGlobal(t) => {
                b.push(0x01);
                w.id(&mut b, resolve(t, None));
                w.id(&mut b, 0x9_0000);
            }
            RootPick::StickyClass(c) => {
                b.push(0x05);
                w.id(&mut b, class_id(c % nc));
            }
            RootPick::MonitorUsed(t) => {
                b.push(0x07);
                w.id(&mut b, resolve(t, None));
            }
            RootPick::Thread {
                obj,
                serial,
                locals,
                n_locals,
            } => {
                let thread_obj = if no > 0 {
                    obj_id(obj % no)
                } else {
                    0x7000_0000
                };
                b.push(0x08);
                w.id(&mut b, thread_obj);
                W::u4(&mut b, serial as u32);
                W::u4(&mut b, 100 + serial as u32);
                for (fi, &l) in locals.iter().take(n_locals as usize).enumerate() {
                    b.push(0x03); // ROOT_JAVA_FRAME
                    w.id(&mut b, resolve(l, None));
                    W::u4(&mut b, serial as u32);
                    W::u4(&mut b, fi as u32);
                }
            }
            RootPick::JavaFrame { target, serial } => {
                b.push(0x03);
                w.id(&mut b, resolve(target, None));
                W::u4(&mut b, serial as u32);
                W::u4(&mut b, 0);
            }
        }
        subs.push(b);
    }

    // Shuffle (records may appear in any order in a real dump, e.g. parallel
    // dumping merges per-thread segments) and split into segments.
    let mut st = p.shuffle_seed;
    for i in (1..subs.len()).rev() {
        let j = (xorshift(&mut st) % (i as u64 + 1)) as usize;
        subs.swap(i, j);
    }
    let nseg = (p.n_segments as usize).clamp(1, subs.len().max(1));
    let per = subs.len().div_ceil(nseg).max(1);
    let chunks: Vec<&[Vec<u8>]> = subs.chunks(per).collect();
    for (k, chunk) in chunks.iter().enumerate() {
        let body: Vec<u8> = chunk.concat();
        W::record(&mut out, 0x1C, &body); // HEAP_DUMP_SEGMENT
        if p.early_heap_dump_end && k == 0 && chunks.len() > 1 {
            W::record(&mut out, 0x2C, &[]);
        }
    }
    W::record(&mut out, 0x2C, &[]); // HEAP_DUMP_END
    out
}

// ── Running the analyzer ────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct OptPick {
    collections: bool,
    find_duplicates: bool,
    ref_paths: bool,
    obj_graph: bool,
    field_stats: bool,
}

fn opt_pick() -> impl Strategy<Value = OptPick> {
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(collections, find_duplicates, ref_paths, obj_graph, field_stats)| OptPick {
                collections,
                find_duplicates,
                ref_paths,
                obj_graph,
                field_stats,
            },
        )
}

/// `FUZZ_FORCE_OFF=ref_paths,collections,…`: force the listed options off
/// for a soak, e.g. to keep exploring past an already-reported finding that
/// lives behind one option. Default runs are unaffected.
fn force_off(name: &str) -> bool {
    std::env::var("FUZZ_FORCE_OFF")
        .map(|v| v.split(',').any(|x| x.trim() == name))
        .unwrap_or(false)
}

fn analyze_retained(bytes: Vec<u8>, o: OptPick) -> std::io::Result<Vec<u64>> {
    let mut opts = AnalyzeOptions::default();
    opts.collections = o.collections && !force_off("collections");
    opts.find_duplicates = o.find_duplicates && !force_off("find_duplicates");
    opts.ref_paths = o.ref_paths && !force_off("ref_paths");
    opts.obj_graph = o.obj_graph && !force_off("obj_graph");
    opts.field_stats = o.field_stats && !force_off("field_stats");
    let source = HprofSource::from_bytes(bytes, "fuzz_graph");
    hprof_analyzer::analyze_to_report_with_retained(&source, &opts).map(|(_, r)| r)
}

fn analyze(bytes: Vec<u8>, o: OptPick) -> std::io::Result<()> {
    analyze_retained(bytes, o).map(|_| ())
}

/// Generator sanity: a hand-written plan (root → o0 → o1 → o2 via an Object
/// field) must yield a REAL reference graph — the root object's retained size
/// covers the whole chain. Guards against a generator that silently emits
/// edge-less dumps (the blind spot of `tests/fuzzing.rs`).
#[test]
fn generator_emits_real_reference_edges() {
    let class = ClassPlan {
        name: CLASS_NAMES
            .iter()
            .position(|&n| n == "com/example/Node")
            .unwrap(),
        super_of: None,
        fields: vec![(0, T_OBJECT), (1, 10)], // Object ref + int
        statics: vec![],
        dumped: true,
    };
    let inst = |next: RefPick| ObjKind::Instance {
        class: 0,
        refs: vec![next],
        len_delta: 0,
    };
    let plan = DumpPlan {
        id8: true,
        classes: vec![class],
        objects: vec![
            inst(RefPick::Object(1)),
            inst(RefPick::Object(2)),
            inst(RefPick::Null),
        ],
        roots: vec![RootPick::Unknown(RefPick::Object(0))],
        shuffle_seed: 7,
        addr_mode: 0,
        addr_seed: 0,
        n_segments: 2,
        dup_objects: vec![],
        dup_classes: vec![],
        early_heap_dump_end: false,
        bad_instance_len: false,
        super_cycle: false,
    };
    assert!(plan.is_well_formed());
    let o = OptPick {
        collections: false,
        find_duplicates: false,
        ref_paths: false,
        obj_graph: false,
        field_stats: false,
    };
    let before = hprof_analyzer::testing::fwd_rebuilds();
    let retained = analyze_retained(serialize(&plan), o).expect("analysis must succeed");
    assert_eq!(
        hprof_analyzer::testing::fwd_rebuilds(),
        before,
        "no repair on a well-formed dump"
    );
    let mut inst_sizes: Vec<u64> = retained.iter().copied().filter(|&r| r > 0).collect();
    inst_sizes.sort_unstable();
    let max = *inst_sizes.last().expect("some object retains memory");
    let min = inst_sizes[0];
    assert!(
        max >= 3 * min,
        "root of a 3-object chain must retain the chain (retained sizes: {retained:?})"
    );
}

/// Panic → proptest failure (with shrinking). An `Err` is acceptable for
/// malformed input; only a panic fails.
fn no_panic(bytes: Vec<u8>, o: OptPick) -> Result<(), TestCaseError> {
    let saved = std::env::var_os("FUZZ_SAVE_DIR").map(|d| (d, bytes.clone()));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| analyze(bytes, o)));
    if r.is_err() {
        if let Some((dir, b)) = saved {
            save_reproducer(std::path::Path::new(&dir), &b, o);
        }
    }
    prop_assert!(r.is_ok(), "analyzer panicked");
    Ok(())
}

/// `FUZZ_SAVE_DIR=<dir>`: write each panicking input as `panic-<hash>.hprof`
/// plus a `.txt` with the analysis options, so a finding can be replayed with
/// the CLI (`hprof-analyzer <file>`, add `--collections` etc. per the .txt).
/// Proptest's regression file stores only the strategy input, not the bytes.
fn save_reproducer(dir: &std::path::Path, bytes: &[u8], o: OptPick) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a
    for &b in bytes {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    let _ = std::fs::create_dir_all(dir);
    let stem = dir.join(format!("panic-{h:016x}"));
    let _ = std::fs::write(stem.with_extension("hprof"), bytes);
    // Record the EFFECTIVE options (after FUZZ_FORCE_OFF) so a replay matches.
    let eff = OptPick {
        collections: o.collections && !force_off("collections"),
        find_duplicates: o.find_duplicates && !force_off("find_duplicates"),
        ref_paths: o.ref_paths && !force_off("ref_paths"),
        obj_graph: o.obj_graph && !force_off("obj_graph"),
        field_stats: o.field_stats && !force_off("field_stats"),
    };
    let _ = std::fs::write(stem.with_extension("txt"), format!("{eff:?}\n"));
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

/// Hunting mode (`FUZZ_FORK=1`): run each case in a child process with a
/// timeout, so aborts (stack overflow) and hangs (unbounded loops) become
/// ordinary, shrinkable failures instead of killing or stalling the run.
fn config(default_cases: u32) -> ProptestConfig {
    let fork = std::env::var_os("FUZZ_FORK").is_some();
    ProptestConfig {
        cases: cases(default_cases),
        max_shrink_iters: 2000,
        fork,
        timeout: if fork { 10_000 } else { 0 },
        ..Default::default()
    }
}

fn cases(default: u32) -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

proptest! {
    #![proptest_config(config(256))]

    #[test]
    fn prop_no_panic_well_formed(plan in dump_plan(true), o in opt_pick()) {
        no_panic(serialize(&plan), o)?;
    }

    #[test]
    fn prop_no_panic_structural_oddities(plan in dump_plan(false), o in opt_pick()) {
        no_panic(serialize(&plan), o)?;
    }

    /// Gzip-wrapped (the production crash was on a `.hprof.gz`), optionally
    /// truncated inside the compressed stream.
    #[test]
    fn prop_no_panic_gzip(plan in dump_plan(false), o in opt_pick(), cut in prop::option::weighted(0.3, any::<prop::sample::Index>())) {
        let mut gz = gzip(&serialize(&plan));
        if let Some(c) = cut {
            let keep = 10 + c.index(gz.len().saturating_sub(10).max(1));
            gz.truncate(keep.min(gz.len()));
        }
        no_panic(gz, o)?;
    }

    /// Byte-level mutation of a well-formed dump: reaches deep parser and
    /// graph code, unlike random bytes (which die at the header).
    #[test]
    fn prop_no_panic_mutated(
        plan in dump_plan(true),
        o in opt_pick(),
        muts in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
    ) {
        let mut bytes = serialize(&plan);
        let header = 31; // never mutate the magic/id-size header
        if bytes.len() > header {
            for (idx, v) in muts {
                let i = header + idx.index(bytes.len() - header);
                bytes[i] = v;
            }
        }
        no_panic(bytes, o)?;
    }

    /// The root-cause hunter: on a well-formed dump the 2a counts and the 2b
    /// fill must agree, so the forward-CSR mismatch repair must not run.
    #[test]
    fn prop_well_formed_dump_needs_no_fwd_rebuild(plan in dump_plan(true), o in opt_pick()) {
        prop_assert!(plan.is_well_formed(), "strategy produced a non-well-formed plan");
        let before = hprof_analyzer::testing::fwd_rebuilds();
        let r = analyze(serialize(&plan), o);
        prop_assert!(r.is_ok(), "well-formed dump failed to analyze: {:?}", r.err());
        prop_assert_eq!(
            hprof_analyzer::testing::fwd_rebuilds(),
            before,
            "2a/2b forward edge-count divergence on a well-formed dump"
        );
    }
}

/// Oracle self-test: `prop_well_formed_dump_needs_no_fwd_rebuild` is only
/// meaningful if a real 2a/2b divergence is visible through `fwd_rebuilds()`
/// from this test binary. Inject one (the production miscount) and require
/// the counter to move — and the repaired result to equal the clean one.
#[test]
fn oracle_detects_injected_fwd_divergence() {
    use hprof_analyzer::testing::{FwdCountFault, fwd_rebuilds, set_fwd_count_fault};
    let class = ClassPlan {
        name: CLASS_NAMES
            .iter()
            .position(|&n| n == "com/example/Node")
            .unwrap(),
        super_of: None,
        fields: vec![(0, T_OBJECT)],
        statics: vec![],
        dumped: true,
    };
    let inst = |next: RefPick| ObjKind::Instance {
        class: 0,
        refs: vec![next],
        len_delta: 0,
    };
    let plan = DumpPlan {
        id8: true,
        classes: vec![class],
        objects: vec![
            inst(RefPick::Object(1)),
            inst(RefPick::Object(2)),
            inst(RefPick::Null),
        ],
        roots: vec![RootPick::Unknown(RefPick::Object(0))],
        shuffle_seed: 3,
        addr_mode: 0,
        addr_seed: 0,
        n_segments: 2,
        dup_objects: vec![],
        dup_classes: vec![],
        early_heap_dump_end: false,
        bad_instance_len: false,
        super_cycle: false,
    };
    let o = OptPick {
        collections: false,
        find_duplicates: false,
        ref_paths: false,
        obj_graph: false,
        field_stats: false,
    };
    let clean = analyze_retained(serialize(&plan), o).expect("clean run");
    for fault in [
        FwdCountFault::UndercountLast,
        FwdCountFault::ShiftFirstToLast,
    ] {
        let before = fwd_rebuilds();
        set_fwd_count_fault(fault);
        let r = std::panic::catch_unwind(|| analyze_retained(serialize(&plan), o));
        set_fwd_count_fault(FwdCountFault::None);
        let repaired = r.expect("must not panic").expect("must analyze");
        assert_eq!(
            fwd_rebuilds(),
            before + 1,
            "{fault:?}: divergence must be detected"
        );
        assert_eq!(
            repaired, clean,
            "{fault:?}: repaired result must equal clean run"
        );
    }
}

/// Replay a captured input: `FUZZ_REPLAY=<file.hprof>` and optionally
/// `FUZZ_REPLAY_OPTS=collections,ref_paths,…` (options from the `.txt` that
/// `FUZZ_SAVE_DIR` wrote). No-op unless `FUZZ_REPLAY` is set.
#[test]
fn replay_file_from_env() {
    let Some(path) = std::env::var_os("FUZZ_REPLAY") else {
        return;
    };
    let on = |name: &str| {
        std::env::var("FUZZ_REPLAY_OPTS")
            .map(|v| v.split(',').any(|x| x.trim() == name))
            .unwrap_or(false)
    };
    let o = OptPick {
        collections: on("collections"),
        find_duplicates: on("find_duplicates"),
        ref_paths: on("ref_paths"),
        obj_graph: on("obj_graph"),
        field_stats: on("field_stats"),
    };
    let bytes = std::fs::read(&path).expect("read FUZZ_REPLAY file");
    let _ = analyze(bytes, o);
}
