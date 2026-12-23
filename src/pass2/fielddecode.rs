//! Always-on field-decode deep-scan: computes five collection/array views
//! (collection fill ratio, collections-by-size histogram, object-array fill
//! ratio, map-collision proxy, constant primitive arrays) and three reference
//! views (soft/weak/phantom referent statistics) in ONE shared full-file scan
//! (instances, primitive arrays, and object arrays fused via `scan_all_records`).
//!
//! Every aggregate is bounded by an explicit cap (see the consts below) so RSS
//! stays within the grant on multi-GB dumps: no per-object Vec is ever retained.
//! Unknown/missing fields resolve to `None` via [`field_offset`] and the
//! collection is silently skipped (graceful, never panics).

#![allow(dead_code)]

use std::collections::HashMap;

use crate::{
    collections::{CollDesc, CollKind, SizeRule, match_coll_desc},
    id_map::IndexCache,
    pass1::Pass1,
    report::{
        ArrayFillRatio, CollectionFillRatio, CollectionKindStat, CollectionKindSummary,
        CollectionsAnalysis, CollectionsBySize, ConstantArrayRow, ConstantPrimitiveArrays,
        FillRatioBucket, MapCollisionRatio, RefStatClassRow, ReferenceStats, ReferencesAnalysis,
        SizeHistogramBucket, pretty_class_name,
    },
    types::HprofType,
};

use super::{
    AttributionRaw, CollValuesRaw, FieldSizeRaw, Record, field_offset, prim_array_class_name,
    read_ref, scan_all_records,
};

// ── Caps (bound every aggregate) ─────────────────────────────────────────────

/// Max distinct backing-array addresses tracked for the collection fill-ratio /
/// map-collision folds. Beyond this the fill views stop growing `tracked`
/// (`total` keeps counting), so RSS is O(WANTED_CAP) entries.
const WANTED_CAP: usize = 1_500_000;
/// Max distinct (type,len,value) groups tracked for constant primitive arrays.
/// Beyond this remaining groups fold into one "other" row (truncated=true).
const CONST_ARRAY_CAP: usize = 100_000;
/// Max member array addresses sampled per constant-array group for owner
/// attribution. The dominant `Class#field` is picked from this sample; a small
/// cap keeps memory bounded while still identifying the common holder.
const CONST_ARRAY_OWNER_SAMPLE: usize = 64;
/// Max referent object indices pushed per reference kind for the later
/// only-weakly-retained computation.
const REFERENT_CAP: usize = 1_000_000;
/// Max distinct referent classes retained per reference kind's histogram.
const REFERENT_HIST_CAP: usize = 200;
/// Max (is_stale, value_dense_idx) records captured for ThreadLocalMap$Entry
/// objects. Typical JVM heaps have hundreds to low thousands; this is a safety
/// cap to avoid unbounded allocation on pathological dumps.
const TL_ENTRY_CAP: usize = 500_000;

/// Max (dense_idx, capacity) records retained for NIO buffer owner attribution.
/// Top-50 by capacity; trimmed/sorted in finish().
const DBB_TOP_CAP: usize = 50;

/// Max pool instance records captured (one entry per live pool instance).
/// Capped to bound memory on pathological dumps with thousands of pool objects.
const POOL_CAP: usize = 1000;

/// Pool sentinels: (slash_class_name, human_label, slot).
/// Slot 0 = ThreadPoolExecutor, slot 1 = HikariPool.
const POOL_SENTINELS: &[(&str, &str)] = &[
    (
        "java/util/concurrent/ThreadPoolExecutor",
        "ThreadPoolExecutor",
    ),
    ("com/zaxxer/hikari/pool/HikariPool", "HikariCP"),
];

/// Max holder→pointee edges collected under --collections (16 B each → 160 MB).
const FIELD_REF_CAP: usize = 10_000_000;
/// Max container records collected under --collections (~32 B each → ~48 MB).
const CONTAINER_CAP: usize = 1_500_000;
/// Fixed top-N for both attribution rankings (documented, used by AREA C).
pub(crate) const ATTRIBUTION_TOP_N: usize = 25;
/// Max distinct `Class#field` groups kept for the fields-by-size ranking.
const FIELD_SIZE_GROUP_CAP: usize = 200_000;
/// Max distinct pointees retained per `Class#field` group (bounds the summed
/// retained work + memory; groups beyond this are marked truncated).
const FIELD_SIZE_POINTEES_PER_GROUP: usize = 100_000;
/// Max element slots sampled per collection for the value-type breakdown.
/// 256 samples is enough to identify the dominant type; the report shows
/// at most 4-5 type buckets per collection, so extra samples add no value.
const COLL_VALUES_PER_COLLECTION: usize = 256;
/// Max distinct collections whose element types are tallied.
/// Reduced from 200_000 — the report shows top-25 by retained size, so 50k
/// collections provides ample coverage while capping the slot-target Vec pool.
const COLL_VALUES_GROUP_CAP: usize = 50_000;
/// Max node/entry wrapper objects stored in the node-KV map (dense idx →
/// (key dense idx, value dense idx)). Entries beyond this cap are silently
/// dropped; callers fall back to showing the wrapper class name.
const NODE_KV_CAP: usize = 5_000_000;

/// Runtime caps for collection-detail capture. Built from [`crate::opts::ReportSize`]
/// and passed to [`FieldDecodeState::new`] so caps scale with `--size`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CollCaps {
    pub(crate) field_ref_cap: usize,
    pub(crate) container_cap: usize,
    pub(crate) node_kv_cap: usize,
    pub(crate) coll_values_per_collection: usize,
    pub(crate) coll_values_group_cap: usize,
}

impl CollCaps {
    /// Caps from `ReportSize`.
    pub(crate) fn from_size(size: crate::opts::ReportSize) -> Self {
        Self {
            field_ref_cap: size.field_ref_cap(),
            container_cap: size.container_cap(),
            node_kv_cap: size.node_kv_cap(),
            coll_values_per_collection: size.coll_values_per_collection(),
            coll_values_group_cap: size.coll_values_group_cap(),
        }
    }
}

impl Default for CollCaps {
    fn default() -> Self {
        Self::from_size(crate::opts::ReportSize::Default)
    }
}

/// Reference class names, indexed 0=soft, 1=weak, 2=phantom.
static REF_CLASSES: [&str; 3] = [
    "java/lang/ref/SoftReference",
    "java/lang/ref/WeakReference",
    "java/lang/ref/PhantomReference",
];

// ── Per-class memoized classifier ────────────────────────────────────────────

/// Resolved role of an instance's class, computed at most once per distinct
/// class-object address (there are only thousands of classes, so this is
/// bounded).
#[derive(Clone, Copy)]
enum ClassRole {
    /// Nothing to decode for this class.
    Plain,
    Collection {
        desc_idx: usize,
        size_off: Option<(u32, HprofType)>,
        array_off: Option<(u32, HprofType)>,
        /// Derived-size rule with resolved field offsets (see `SizeRule`).
        rule: Option<RuleOff>,
    },
    /// AtomicInteger / AtomicLong / ConcurrentHashMap$CounterCell: its `value`
    /// is captured so derived collection sizes can be resolved after the scan.
    ScalarHolder {
        value_off: (u32, HprofType),
        /// CounterCells are always captured (few); atomics are captured when
        /// wanted or while under `SCALAR_EARLY_CAP`.
        always: bool,
    },
    Reference {
        kind_idx: usize,
        referent_off: (u32, HprofType),
        /// True iff this class is a `ThreadLocal$ThreadLocalMap$Entry` — used to
        /// count entries whose weak referent (the ThreadLocal key) is null.
        is_tl_entry: bool,
        /// Byte offset of the `value` field in `ThreadLocalMap$Entry`, or `None`
        /// for non-TL-entry reference objects. Present only when `is_tl_entry`.
        tl_value_off: Option<(u32, HprofType)>,
    },
}

/// `SizeRule` with its field offsets resolved for one concrete class.
#[derive(Clone, Copy, Debug)]
enum RuleOff {
    Delegate(u32),
    ArrayLen(u32),
    Atomic(u32),
    BitCount(u32),
    Chm { base: u32, cells: u32 },
}

/// A collection whose size is resolved in `finish()`.
struct PendingSize {
    coll_addr: u64,
    class_id: u64,
    kind: u8,
    is_map: bool,
    coll_shallow: u64,
    rule: PendingRule,
}

enum PendingRule {
    /// Size of the collection at this address (per-object only).
    Delegate(u64),
    /// Length of the object array at this address.
    ArrayLen(u64),
    /// `value` of the atomic at this address.
    Atomic(u64),
    /// `baseCount` + Σ value of the CounterCells in the array at `cells`.
    Chm { base: i64, cells: u64 },
}

/// Collections awaiting a derived size (bounded; beyond it sizes stay unknown).
const PENDING_CAP: usize = 1 << 21;
/// Atomics captured before any collection asked for them (dump order is not
/// guaranteed); bounds memory on heaps with millions of unrelated atomics.
const SCALAR_EARLY_CAP: usize = 1 << 18;

fn read_i64_at(blob: &[u8], off: u32) -> Option<i64> {
    let o = off as usize;
    let b = blob.get(o..o + 8)?;
    Some(i64::from_be_bytes(b.try_into().ok()?))
}

fn read_i32_at(blob: &[u8], off: u32) -> Option<i32> {
    let o = off as usize;
    let b = blob.get(o..o + 4)?;
    Some(i32::from_be_bytes(b.try_into().ok()?))
}

fn read_ref_at(blob: &[u8], off: u32, w: usize) -> Option<u64> {
    let o = off as usize;
    (o + w <= blob.len()).then(|| read_ref(&blob[o..], w))
}

/// Resolve a `SizeRule`'s fields for `class_id`; `None` if any field is
/// missing or has an unexpected type (unknown layout → no derived size).
fn resolve_rule(
    r: SizeRule,
    class_id: u64,
    class_map: &HashMap<u64, crate::pass1::ClassInfo>,
    strings: &HashMap<u64, String>,
    w: usize,
) -> Option<RuleOff> {
    let off = |f: &str, o: &str, want: HprofType| {
        field_offset(class_id, f, o, class_map, strings, w)
            .filter(|&(_, t)| t == want)
            .map(|(off, _)| off)
    };
    const CHM: &str = "java/util/concurrent/ConcurrentHashMap";
    Some(match r {
        SizeRule::Delegate { field, owner } => {
            RuleOff::Delegate(off(field, owner, HprofType::Object)?)
        }
        SizeRule::ArrayLen { field, owner } => {
            RuleOff::ArrayLen(off(field, owner, HprofType::Object)?)
        }
        SizeRule::AtomicValue { field, owner } => {
            RuleOff::Atomic(off(field, owner, HprofType::Object)?)
        }
        SizeRule::BitCount { field, owner } => {
            RuleOff::BitCount(off(field, owner, HprofType::Long)?)
        }
        SizeRule::ChmCount => RuleOff::Chm {
            base: off("baseCount", CHM, HprofType::Long)?,
            cells: off("counterCells", CHM, HprofType::Object)?,
        },
    })
}

/// Walk `class_id`'s super-chain (child-first) and return the first non-None
/// result of `f` applied to each class's HPROF name, or None if the chain is
/// exhausted. Used by the reference-class matcher.
fn walk_superchain<T>(
    class_id: u64,
    class_map: &HashMap<u64, crate::pass1::ClassInfo>,
    strings: &HashMap<u64, String>,
    mut f: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    let mut cur = class_id;
    loop {
        let ci = class_map.get(&cur)?;
        let cname = strings.get(&ci.name_id).map(|s| s.as_str()).unwrap_or("");
        if let Some(hit) = f(cname) {
            return Some(hit);
        }
        if ci.super_id == 0 {
            return None;
        }
        cur = ci.super_id;
    }
}

/// Walk `class_id`'s super-chain (child-first) and return the ref-kind index
/// (0 soft / 1 weak / 2 phantom) of the FIRST matching REF_CLASSES entry, else
/// None.
fn match_ref_kind(
    class_id: u64,
    class_map: &HashMap<u64, crate::pass1::ClassInfo>,
    strings: &HashMap<u64, String>,
) -> Option<usize> {
    walk_superchain(class_id, class_map, strings, |cname| {
        REF_CLASSES.iter().position(|&r| r == cname)
    })
}

/// Classify a class-object address once, resolving the field offsets it needs.
fn classify(
    class_id: u64,
    class_map: &HashMap<u64, crate::pass1::ClassInfo>,
    strings: &HashMap<u64, String>,
    obj_ref_width: usize,
    descs: &[CollDesc],
) -> ClassRole {
    // References take priority (a Reference is never a collection).
    if let Some(kind_idx) = match_ref_kind(class_id, class_map, strings) {
        if let Some(referent_off) = field_offset(
            class_id,
            "referent",
            "java/lang/ref/Reference",
            class_map,
            strings,
            obj_ref_width,
        ) {
            // A ThreadLocalMap$Entry directly extends WeakReference, so its own
            // class name carries the marker (no super-chain walk needed).
            let is_tl_entry = class_map
                .get(&class_id)
                .and_then(|ci| strings.get(&ci.name_id))
                .map(|name| name.ends_with("ThreadLocal$ThreadLocalMap$Entry"))
                .unwrap_or(false);
            // Capture the `value` field offset for TL entries so we can record
            // the dense index of the stored value object at scan time.
            let tl_value_off = if is_tl_entry {
                field_offset(
                    class_id,
                    "value",
                    "java/lang/ThreadLocal$ThreadLocalMap$Entry",
                    class_map,
                    strings,
                    obj_ref_width,
                )
            } else {
                None
            };
            return ClassRole::Reference {
                kind_idx,
                referent_off,
                is_tl_entry,
                tl_value_off,
            };
        }
        // referent field missing → cannot decode; treat as plain.
        return ClassRole::Plain;
    }
    if let Some(name) = class_map
        .get(&class_id)
        .and_then(|ci| strings.get(&ci.name_id))
    {
        let always = name == "java/util/concurrent/ConcurrentHashMap$CounterCell";
        if always
            || name == "java/util/concurrent/atomic/AtomicInteger"
            || name == "java/util/concurrent/atomic/AtomicLong"
        {
            return match field_offset(class_id, "value", name, class_map, strings, obj_ref_width) {
                Some(value_off) => ClassRole::ScalarHolder { value_off, always },
                None => ClassRole::Plain,
            };
        }
    }
    if let Some(desc_idx) = match_coll_desc(class_id, class_map, strings, descs) {
        let desc = &descs[desc_idx];
        let rule = desc
            .size_rule
            .and_then(|r| resolve_rule(r, class_id, class_map, strings, obj_ref_width));
        let size_off = desc.size_field.as_ref().and_then(|(name, owner)| {
            field_offset(class_id, name, owner, class_map, strings, obj_ref_width)
        });
        let array_off = desc.array_field.as_ref().and_then(|(name, owner)| {
            field_offset(class_id, name, owner, class_map, strings, obj_ref_width)
        });
        // Only track collections we can extract SOMETHING useful from (a size
        // for the size histogram, or a backing array for the fill ratio).
        if size_off.is_some() || array_off.is_some() || rule.is_some() {
            return ClassRole::Collection {
                desc_idx,
                size_off,
                array_off,
                rule,
            };
        }
        return ClassRole::Plain;
    }
    ClassRole::Plain
}

// ── Bucketing helpers (pure, unit-tested) ────────────────────────────────────

/// 11 fixed fill-ratio buckets, in basis points. The last bucket is the
/// (9000,10000] band; anything >100% is clamped into it.
const RATIO_BOUNDS: [(u32, u32); 11] = [
    (0, 1000),
    (1000, 2000),
    (2000, 3000),
    (3000, 4000),
    (4000, 5000),
    (5000, 6000),
    (6000, 7000),
    (7000, 8000),
    (8000, 9000),
    (9000, 10000),
    (10000, 10000), // exactly-full sentinel band (used == capacity)
];

/// Map (used, capacity) to a fill-ratio bucket index in RATIO_BOUNDS. Ratio is
/// used/capacity in basis points (0..=10000, clamped). A ratio landing exactly
/// on a bound goes to the LOWER bucket (half-open `(lower, upper]` bands) except
/// ratio 0 which is bucket 0 and ratio 10000 which is the last bucket.
fn ratio_bucket_index(used: u64, capacity: u64) -> usize {
    if capacity == 0 {
        return 0;
    }
    // basis points, clamped to [0, 10000].
    let bp = ((used.saturating_mul(10000)) / capacity).min(10000) as u32;
    if bp >= 10000 {
        return RATIO_BOUNDS.len() - 1;
    }
    // Find the band whose (lower, upper] contains bp; bp==0 → band 0.
    for (i, &(lower, upper)) in RATIO_BOUNDS.iter().enumerate() {
        if bp == 0 {
            return 0;
        }
        if bp > lower && bp <= upper {
            return i;
        }
    }
    0
}

/// Power-of-two upper bound for a length (inclusive). len 0 → 1; len in 5..=8 → 8.
fn size_hist_upper(len: u64) -> u64 {
    if len <= 1 {
        1
    } else {
        len.checked_next_power_of_two().unwrap_or(u64::MAX)
    }
}

// ── Fold accumulators ────────────────────────────────────────────────────────

/// 11-bucket fill-ratio accumulator (objects/shallow/wasted).
#[derive(Default)]
struct FillAcc {
    objects: [u64; 11],
    shallow: [u64; 11],
    wasted: [u64; 11],
}

impl FillAcc {
    fn add(&mut self, used: u64, capacity: u64, shallow: u64, wasted: u64) {
        let i = ratio_bucket_index(used, capacity);
        self.objects[i] += 1;
        self.shallow[i] += shallow;
        self.wasted[i] += wasted;
    }
    fn into_buckets(self) -> Vec<FillRatioBucket> {
        RATIO_BOUNDS
            .iter()
            .enumerate()
            .map(|(i, &(lower, upper))| FillRatioBucket {
                lower_ratio_bp: lower,
                upper_ratio_bp: upper,
                objects: self.objects[i],
                shallow: self.shallow[i],
                wasted: self.wasted[i],
            })
            .collect()
    }
}

/// What we remember about one wanted backing array between scan 1 and scan 3.
struct ArrayWant {
    size: u64,
    is_map: bool,
    /// Shallow size of the COLLECTION instance (not the backing array), carried
    /// from scan 1 so scan 3 can attribute it to the collection fill views.
    coll_shallow: u64,
    /// Dense object index of the OWNING collection instance (for value tally);
    /// `u32::MAX` when the collection has no dense index.
    coll_idx: u32,
    /// Collection kind byte (0=list..5=tree) of the owning collection.
    coll_kind: u8,
    /// Pretty class name of the owning collection instance.
    coll_class: String,
    /// Heap address of the owning collection instance (for ContainerRecord capacity update).
    coll_addr: u64,
}

/// Number of individual arrays and array classes surfaced per category.
const TOP_ARRAYS_N: usize = 10;

/// One candidate for the individual top-arrays min-heap. Ordered by shallow so
/// the heap's smallest (via `Reverse`) is the eviction target. `class_key` is
/// the array's class identity (elem type code for prim, array-class object id
/// for obj) so names can be resolved at assembly WITHOUT the freed `class_ids`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TopArrayCand {
    shallow: u64,
    obj_index: u32,
    length: u64,
    class_key: u64,
    /// Non-null slot count for object arrays; `u64::MAX` signals "primitive
    /// array" (render as `None` in the model).
    non_null: u64,
}
impl PartialOrd for TopArrayCand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TopArrayCand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Order by shallow, then obj_index for a total, deterministic order.
        self.shallow
            .cmp(&other.shallow)
            .then(self.obj_index.cmp(&other.obj_index))
    }
}

/// Accumulates the top individual arrays (bounded min-heap) and per-class
/// aggregates (map keyed by the array class identity, bounded by #array
/// classes) for one array category (primitive OR object). No per-object Vec is
/// retained.
#[derive(Default)]
struct TopArrayAcc {
    /// Min-heap of the largest arrays by shallow; capped at TOP_ARRAYS_N.
    heap: std::collections::BinaryHeap<std::cmp::Reverse<TopArrayCand>>,
    /// class identity → (objects, aggregate shallow).
    by_class: HashMap<u64, (u64, u64)>,
}
impl TopArrayAcc {
    fn add(&mut self, obj_index: u32, class_key: u64, length: u64, shallow: u64, non_null: u64) {
        let e = self.by_class.entry(class_key).or_insert((0, 0));
        e.0 += 1;
        e.1 += shallow;

        let cand = TopArrayCand {
            shallow,
            obj_index,
            length,
            class_key,
            non_null,
        };
        if self.heap.len() < TOP_ARRAYS_N {
            self.heap.push(std::cmp::Reverse(cand));
        } else if let Some(std::cmp::Reverse(min)) = self.heap.peek() {
            if cand > *min {
                self.heap.pop();
                self.heap.push(std::cmp::Reverse(cand));
            }
        }
    }
    /// `name_of(class_key, p1)` resolves the array class name — differs for
    /// primitive vs object arrays (see call sites).
    fn into_top_arrays(
        self,
        p1: &Pass1,
        name_of: impl Fn(u64, &Pass1) -> String,
        owner_by_addr: Option<&HashMap<u64, String>>,
    ) -> crate::report::TopArrays {
        // Individual: drain heap, resolve names, sort shallow desc / class asc /
        // index asc.
        let mut individual: Vec<crate::report::TopArrayRow> = self
            .heap
            .into_iter()
            .map(|std::cmp::Reverse(c)| {
                // Owner: resolve the array's address from its dense index, then
                // look up its primary `Class#field` referrer (first-wins).
                let owner = owner_by_addr.and_then(|m| {
                    let addr = p1.id_map.addr_at(c.obj_index as usize);
                    m.get(&addr).cloned()
                });
                crate::report::TopArrayRow {
                    array_class: name_of(c.class_key, p1),
                    length: c.length,
                    shallow: c.shallow,
                    obj_index_1based: c.obj_index as u64 + 1,
                    object_index: c.obj_index as u64,
                    non_null: if c.non_null == u64::MAX {
                        None
                    } else {
                        Some(c.non_null)
                    },
                    owner,
                }
            })
            .collect();
        individual.sort_by(|a, b| {
            b.shallow
                .cmp(&a.shallow)
                .then_with(|| a.array_class.cmp(&b.array_class))
                .then_with(|| a.obj_index_1based.cmp(&b.obj_index_1based))
        });

        // By class: resolve names, sort shallow desc / class asc, keep top-N.
        let mut by_class: Vec<crate::report::TopArrayClassRow> = self
            .by_class
            .into_iter()
            .map(
                |(key, (objects, shallow))| crate::report::TopArrayClassRow {
                    array_class: name_of(key, p1),
                    objects,
                    shallow,
                },
            )
            .collect();
        by_class.sort_by(|a, b| {
            b.shallow
                .cmp(&a.shallow)
                .then_with(|| a.array_class.cmp(&b.array_class))
        });
        by_class.truncate(TOP_ARRAYS_N);

        crate::report::TopArrays {
            top_individual: individual,
            top_by_class: by_class,
        }
    }
}

/// Resolve a primitive-array class name from an element type code (the
/// `class_key` used by the primitive [`TopArrayAcc`]).
fn prim_array_name_of_key(elem_type: u64, _p1: &Pass1) -> String {
    crate::report::pretty_class_name(prim_array_class_name(elem_type as u8))
}

/// Resolve an object-array class name from its array-class object id (the
/// `class_key` used by the object [`TopArrayAcc`]). `class_map`/`strings` are
/// still alive at assembly time.
fn obj_array_name_of_key(array_class_id: u64, p1: &Pass1) -> String {
    p1.class_map
        .get(&array_class_id)
        .and_then(|ci| p1.strings.get(&ci.name_id))
        .map(|raw| crate::report::pretty_class_name(raw))
        .unwrap_or_else(|| format!("0x{array_class_id:x}"))
}

/// One holder→pointee edge collected under `--collections`: a non-null object
/// field of some instance. Names are INTERNED by key to keep each edge at 16
/// bytes. Joined post-scan against [`ContainerRecord`]s.
struct HolderEdge {
    pointee: u64,
    holder_class_key: u32,
    field_key: u32,
}

/// A container (collection/obj-array/prim-array) seen under `--collections`,
/// keyed by its address; carries its dense object index + element count + kind
/// (0=List,1=Map,2=Set,3=Deque,4=Queue,5=Tree,6=object array,7=primitive array)
/// + resolved class name.
struct ContainerRecord {
    container_idx: u32,
    elements: u64,
    kind: u8,
    container_class: String,
    /// Backing-array length (slots): `elements` = used, `capacity` = slots.
    /// Arrays carry their real length; classified collections set this equal to
    /// `elements` (see the collection-insert note).
    capacity: u64,
}

/// Join holder edges against container records: for each edge whose `pointee`
/// matches a container's address, emit one [`AttributionRaw`] (resolving the
/// interned holder-class/field keys to owned Strings). Retained size is NOT set
/// here — build_model fills it via `container_idx`.
fn join_attribution(
    edges: &[HolderEdge],
    container_records: &HashMap<u64, ContainerRecord>,
    holder_class_names: &[String],
    field_names: &[String],
) -> Vec<AttributionRaw> {
    let mut out: Vec<AttributionRaw> = Vec::new();
    for e in edges {
        if let Some(rec) = container_records.get(&e.pointee) {
            out.push(AttributionRaw {
                container_idx: rec.container_idx,
                holder_class: holder_class_names
                    .get(e.holder_class_key as usize)
                    .cloned()
                    .unwrap_or_default(),
                field: field_names
                    .get(e.field_key as usize)
                    .cloned()
                    .unwrap_or_default(),
                container_kind: rec.kind,
                container_class: rec.container_class.clone(),
                elements: rec.elements,
                capacity: rec.capacity,
            });
        }
    }
    out
}

/// Group holder edges by `(holder_class, field)` into [`FieldSizeRaw`] records,
/// collecting the DENSE object index of each distinct pointee (deduped). Bounded
/// by [`FIELD_SIZE_GROUP_CAP`] distinct groups and [`FIELD_SIZE_POINTEES_PER_GROUP`]
/// pointees per group. Names are resolved from the interner tables; addresses
/// are mapped to dense indices via `id_map` (edges whose pointee is not a live
/// object are skipped). Retained size + dominant runtime type are computed later
/// in build_model.
fn assemble_field_size_raw(
    edges: &[HolderEdge],
    holder_class_names: &[String],
    field_names: &[String],
    p1: &Pass1,
) -> Vec<FieldSizeRaw> {
    // (holder_class_key, field_key) → set of distinct pointee dense indices.
    let mut groups: HashMap<(u32, u32), std::collections::HashSet<u32>> = HashMap::new();
    for e in edges {
        let Some(idx) = p1.id_map.index_of(e.pointee) else {
            continue;
        };
        let key = (e.holder_class_key, e.field_key);
        // Cap the number of distinct groups; existing groups keep growing.
        if !groups.contains_key(&key) && groups.len() >= FIELD_SIZE_GROUP_CAP {
            continue;
        }
        let set = groups.entry(key).or_default();
        if set.len() < FIELD_SIZE_POINTEES_PER_GROUP {
            set.insert(idx as u32);
        }
    }
    let mut out: Vec<FieldSizeRaw> = groups
        .into_iter()
        .map(|((hk, fk), set)| {
            let mut pointee_indices: Vec<u32> = set.into_iter().collect();
            // HashSet iteration order is nondeterministic; sort so the pointee
            // list (and any first-wins owner join against it) is stable run to run.
            pointee_indices.sort_unstable();
            FieldSizeRaw {
                holder_class: holder_class_names
                    .get(hk as usize)
                    .cloned()
                    .unwrap_or_default(),
                field: field_names.get(fk as usize).cloned().unwrap_or_default(),
                pointee_indices,
            }
        })
        .collect();
    // HashMap iteration order is nondeterministic; sort the groups by
    // (holder_class, field) so downstream "first writer wins" owner attribution
    // (build.rs `biggest_owner`) picks the same label every run.
    out.sort_by(|a, b| {
        a.holder_class
            .cmp(&b.holder_class)
            .then(a.field.cmp(&b.field))
    });
    out
}

/// Enumerate every Object-type instance field of `class_id`, returning
/// `(field_name_id, byte_offset)` for each. The layout mirrors
/// [`build_field_plans`]/[`field_offset`]: walk the super-chain CHILD-FIRST (as
/// collected, NOT reversed — HPROF stores instance field VALUES subclass-first),
/// accumulating byte offsets where Object fields are `obj_ref_width` wide and
/// primitives use `t.byte_size()`. Used by the `--collections` holder-edge scan
/// (memoized per class) and unit-tested directly.
fn enumerate_object_fields(
    class_id: u64,
    class_map: &HashMap<u64, crate::pass1::ClassInfo>,
    obj_ref_width: usize,
) -> Vec<(u64, u32)> {
    // Collect the super-chain child-first.
    let mut chain: Vec<u64> = Vec::new();
    let mut cur = class_id;
    loop {
        match class_map.get(&cur) {
            None => break,
            Some(ci) => {
                chain.push(cur);
                if ci.super_id == 0 {
                    break;
                }
                cur = ci.super_id;
            }
        }
    }
    let mut out: Vec<(u64, u32)> = Vec::new();
    let mut byte_offset = 0usize;
    for &caddr in chain.iter() {
        let ci = match class_map.get(&caddr) {
            Some(c) => c,
            None => break,
        };
        for &(fname_id, t) in &ci.fields {
            if t == HprofType::Object {
                out.push((fname_id, byte_offset as u32));
                byte_offset += obj_ref_width;
            } else {
                byte_offset += t.byte_size();
            }
        }
    }
    out
}

/// Format a pretty class name (HPROF `/`-separated → `.`-separated).
fn pretty_name(class_id: u64, p1: &Pass1) -> String {
    p1.class_map
        .get(&class_id)
        .and_then(|ci| p1.strings.get(&ci.name_id))
        .map(|s| pretty_class_name(s))
        .unwrap_or_else(|| format!("0x{class_id:x}"))
}

/// Classes whose EMPTY instances are known shared read-only singleton
/// sentinels (JDK / Scala / Kotlin / Guava runtime constants). An empty
/// collection of one of these classes is an EXPECTED empty — created once at
/// class-init and shared — not pre-allocated application waste, so the
/// empty-collection signal (`CollectionsBySize.empty_count` +
/// `EmptyCollectionCemetery`) excludes it and reports it separately in
/// `singleton_sentinels` instead.
///
/// Only empty instances count: we only consult this predicate when `size == 0`,
/// so a class listed here with a genuinely populated instance is unaffected.
/// The JDK 9+ `ImmutableCollections$ListN/SetN/MapN` classes are safe to list
/// because a zero-element instance is by construction the shared `EMPTY_LIST`/
/// `EMPTY_SET`/`EMPTY_MAP` constant (the factory APIs cannot build an empty
/// `*N` instance any other way).
fn is_singleton_sentinel_class(class_id: u64, p1: &Pass1) -> bool {
    match p1
        .class_map
        .get(&class_id)
        .and_then(|ci| p1.strings.get(&ci.name_id))
    {
        Some(name) => is_singleton_sentinel_name(name),
        None => false,
    }
}

/// Pure name-based half of [`is_singleton_sentinel_class`] (slash-form class
/// name), so it can be unit-tested without a `Pass1` fixture.
fn is_singleton_sentinel_name(name: &str) -> bool {
    matches!(
        name,
        "scala/collection/immutable/Nil$" // scala.Nil$ — the shared empty List
            | "kotlin/collections/EmptyList"
            | "kotlin/collections/EmptySet"
            | "kotlin/collections/EmptyMap"
            | "java/util/ImmutableCollections$ListN"
            | "java/util/ImmutableCollections$SetN"
            | "java/util/ImmutableCollections$MapN"
    ) || name.starts_with("java/util/Collections$Empty")
        || name.starts_with("java/util/ImmutableCollections$Empty")
        || name.starts_with("com/google/common/collect/EmptyImmutable")
}

/// Resolve the pretty class NAME of the object at dense index `i` in the id_map.
/// kind 2 objects are primitive arrays (class_ids holds the element type code);
/// kinds 0/1/3 index `class_addr_table` for the class-object address.
fn class_name_of_index(i: usize, p1: &Pass1) -> String {
    let kind = p1.kind.get(i).copied().unwrap_or(0);
    let raw = p1.class_ids.get(i).copied().unwrap_or(0);
    if kind == 2 {
        prim_array_class_name(raw as u8).to_string()
    } else {
        let class_addr = p1.class_addr_table.get(raw as usize).copied().unwrap_or(0);
        pretty_name(class_addr, p1)
    }
}

// ── FieldDecodeState: fusable scan state ─────────────────────────────────────

const ARRAY_OWNER_CAP: usize = 500_000;

/// All mutable scan state for the field-decode deep scan. Callers can either
/// drive it via [`build_field_decode_views`] (standalone HPROF rescan) or fuse
/// it into an existing HPROF walk by calling `on_instance`, `on_prim_array`,
/// `on_obj_array` per record, then `finish()`.
pub(crate) struct FieldDecodeState {
    collect_attribution: bool,
    obj_ref_width: usize,
    caps: CollCaps,

    // caches
    role_cache: HashMap<u64, ClassRole>,
    pretty_name_cache: HashMap<u64, String>,
    /// class_id → true iff the class is a known JDK/Kotlin/Scala/Guava
    /// singleton-sentinel class (shared read-only empty constant). Lazily
    /// resolved on the first size-0 collection instance of that class; see
    /// [`is_singleton_sentinel_class`].
    sentinel_cache: HashMap<u64, bool>,
    ic: IndexCache,

    // collection views
    coll_size_acc: SizeHistAcc,
    coll_fill: FillAcc,
    map_collision: FillAcc,
    /// Treeified hash bins (real collisions); see [`super::treeified`].
    treeified: super::treeified::TreeifiedAcc,
    coll_total: u64,
    map_total: u64,
    kind_stats: [(u64, u64, u64, u64); 6],
    wanted_arrays: HashMap<u64, ArrayWant>,

    // reference views
    ref_instances: [u64; 3],
    ref_hist: [HashMap<String, (u64, u64)>; 3],
    ref_hist_other: [(u64, u64); 3],
    referent_idx: [Vec<u32>; 3],
    null_referent_count: [u64; 3],
    tl_null_key_count: u64,
    tl_entry_records: Vec<(bool, u32)>,

    // array views
    top_prim: TopArrayAcc,
    top_obj: TopArrayAcc,

    // attribution state (--collections only)
    edges: Vec<HolderEdge>,
    edges_truncated: bool,
    holder_class_names: Vec<String>,
    holder_class_map: HashMap<u64, u32>,
    field_names: Vec<String>,
    field_name_map: HashMap<u64, u32>,
    obj_field_layout: HashMap<u64, Vec<(u32, u32)>>,
    container_records: HashMap<u64, ContainerRecord>,
    containers_truncated: bool,

    // array owner map (unconditional)
    array_owner_by_addr: HashMap<u64, String>,
    light_field_layout: HashMap<u64, Vec<(u64, u32)>>,

    // node-KV (--collections only)
    node_kv_layout: HashMap<u64, Option<(u32, u32)>>,
    node_kv_raw: HashMap<u32, (u32, u32)>,

    // DirectByteBuffer capacity (lazily resolved on first on_instance call)
    dbb_resolved: bool,
    dbb_class_addr_opt: Option<u64>,
    dbb_cap_off_opt: Option<(u32, crate::types::HprofType)>,
    dbb_capacity_sum: u64,
    /// Instance count of DirectByteBuffers seen so far.
    dbb_count: u64,
    /// Capacity distribution buckets:
    /// [<1KB, 1–4KB, 4–16KB, 16–64KB, 64–256KB, 256KB–1MB, 1–16MB, ≥16MB].
    dbb_cap_buckets: [u64; 8],
    /// Top-N (dense_idx, capacity) records by capacity descending, capped at DBB_TOP_CAP.
    dbb_top_records: Vec<(u32, u64)>,

    // prim/obj array accumulators
    const_groups: HashMap<(u8, u64, i64), (u64, u64)>,
    const_other: (u64, u64),
    const_truncated: bool,
    const_owner_samples: HashMap<(u8, u64, i64), Vec<u64>>,
    array_fill: FillAcc,
    /// Compact per-obj-array record (addr, non_null, count) for ALL obj arrays.
    obj_array_raw_compact: Vec<(u64, u64, u64)>,
    /// Slot-target lists for obj arrays whose address is in `wanted_arrays` at
    /// scan time, capped at COLL_VALUES_GROUP_CAP. Arrays seen before their
    /// owning instance (rare; HPROF usually orders instances first) are added to
    /// `obj_array_deferred_slots` instead and resolved in `finish()`.
    obj_array_wanted_slots: HashMap<u64, Vec<u32>>,
    /// Slot-target lists captured before `wanted_arrays` was populated for this
    /// address; drained in `finish()`.
    obj_array_deferred_slots: HashMap<u64, Vec<u32>>,
    /// `(dense_idx, element count)` per recognized collection object, in
    /// record order until `sort_coll_sizes` sorts it by index (last record
    /// per index wins). Sparse on purpose: a dense per-object `Vec<u32>`
    /// cost 4 bytes for EVERY heap object (232 MB on a 58M-object dump)
    /// to describe the comparatively few collections.
    coll_sizes: Vec<(u32, u32)>,
    /// Collections whose element count is derived from another object;
    /// resolved at the start of `finish()` (record order independent).
    pending_sizes: Vec<PendingSize>,
    /// addr → `value` of captured AtomicInteger/AtomicLong/CounterCell objects.
    scalar_values: HashMap<u64, i64>,
    /// Atomics referenced by a pending collection (captured beyond the cap).
    wanted_scalars: std::collections::HashSet<u64>,
    /// CounterCell[] array addr → its non-null element addresses.
    counter_cell_arrays: HashMap<u64, Vec<u64>>,
    /// array class id → is a `ConcurrentHashMap$CounterCell[]`.
    counter_cell_class_cache: HashMap<u64, bool>,

    // Finalizer referent class tally (populated during scan, consumed in finish())
    /// True after the first on_instance call that attempted to resolve Finalizer.
    finalizer_resolved: bool,
    /// Class-object address of `java/lang/ref/Finalizer`, or None if not found.
    finalizer_class_addr_opt: Option<u64>,
    /// Byte offset of the `referent` Object field within a Finalizer instance blob.
    finalizer_referent_off_opt: Option<usize>,
    /// Per-referent-class tally: class_name → (count, shallow_size_sum).
    finalizer_tally: HashMap<String, (u64, u64)>,
    /// Per-Finalizer instance: (finalizer_dense_idx, referent_dense_idx).
    /// `referent_dense_idx` is `u32::MAX` when referent is null or unresolvable.
    /// Capped at `FIN_INSTANCES_CAP` to bound memory on pathological dumps.
    finalizer_instances: Vec<(u32, u32)>,

    // Pool state snapshot capture (P1): ThreadPoolExecutor + HikariPool
    /// True after the first on_instance call that attempted to resolve pool classes.
    pool_resolved: bool,
    /// Captured pool instance records: (dense_idx, slot, core_pool_size, max_pool_size).
    /// `slot` = index into POOL_SENTINELS. `core_pool_size`/`max_pool_size` = i32::MIN when
    /// unreadable. Capped at POOL_CAP to bound memory.
    pool_raw_records: Vec<(u32, u8, i32, i32)>,
    /// Class addresses for each POOL_SENTINELS slot (0 = not found).
    pool_class_addrs: Vec<u64>,
    /// corePoolSize field offset for ThreadPoolExecutor (slot 0).
    pool_core_off: Option<u32>,
    /// maximumPoolSize field offset for ThreadPoolExecutor (slot 0).
    pool_max_off: Option<u32>,
    /// maximumPoolSize field offset for HikariPool (slot 1).
    hikari_max_off: Option<u32>,
    /// minimumIdle field offset for HikariPool (slot 1).
    hikari_min_idle_off: Option<u32>,
    /// totalConnections field offset for HikariPool (slot 1).
    hikari_total_off: Option<u32>,
    /// activeConnections field offset for HikariPool (slot 1).
    hikari_active_off: Option<u32>,
    /// idleConnections field offset for HikariPool (slot 1).
    hikari_idle_off: Option<u32>,
}

/// Sort `(dense_idx, size)` records by index, keeping the LAST record per
/// index (a later record overwrote an earlier one in the old dense layout).
fn sort_coll_sizes(v: &mut Vec<(u32, u32)>) {
    if v.is_sorted_by(|a, b| a.0 < b.0) {
        return;
    }
    // Stable sort keeps record order within an index; reverse first so the
    // last record comes first and `dedup_by_key` keeps it.
    v.reverse();
    v.sort_by_key(|&(i, _)| i);
    v.dedup_by_key(|&mut (i, _)| i);
}

impl FieldDecodeState {
    pub(crate) fn new(id_size: u8, collect_attribution: bool, caps: CollCaps) -> Self {
        let obj_ref_width = id_size as usize;

        Self {
            collect_attribution,
            obj_ref_width,
            caps,
            dbb_resolved: false,
            role_cache: HashMap::new(),
            pretty_name_cache: HashMap::new(),
            sentinel_cache: HashMap::new(),
            ic: IndexCache::new(),
            coll_size_acc: SizeHistAcc::default(),
            coll_fill: FillAcc::default(),
            map_collision: FillAcc::default(),
            treeified: Default::default(),
            coll_total: 0,
            map_total: 0,
            kind_stats: [(0, 0, 0, 0); 6],
            wanted_arrays: HashMap::new(),
            ref_instances: [0u64; 3],
            ref_hist: [HashMap::new(), HashMap::new(), HashMap::new()],
            ref_hist_other: [(0u64, 0u64); 3],
            referent_idx: [Vec::new(), Vec::new(), Vec::new()],
            null_referent_count: [0u64; 3],
            tl_null_key_count: 0,
            tl_entry_records: Vec::new(),
            top_prim: TopArrayAcc::default(),
            top_obj: TopArrayAcc::default(),
            edges: Vec::new(),
            edges_truncated: false,
            holder_class_names: Vec::new(),
            holder_class_map: HashMap::new(),
            field_names: Vec::new(),
            field_name_map: HashMap::new(),
            obj_field_layout: HashMap::new(),
            container_records: HashMap::new(),
            containers_truncated: false,
            array_owner_by_addr: HashMap::new(),
            light_field_layout: HashMap::new(),
            node_kv_layout: HashMap::new(),
            node_kv_raw: HashMap::new(),
            dbb_class_addr_opt: None,
            dbb_cap_off_opt: None,
            dbb_capacity_sum: 0,
            dbb_count: 0,
            dbb_cap_buckets: [0; 8],
            dbb_top_records: Vec::new(),
            const_groups: HashMap::new(),
            const_other: (0, 0),
            const_truncated: false,
            const_owner_samples: HashMap::new(),
            array_fill: FillAcc::default(),
            obj_array_raw_compact: Vec::new(),
            obj_array_wanted_slots: HashMap::new(),
            obj_array_deferred_slots: HashMap::new(),
            coll_sizes: Vec::new(),
            pending_sizes: Vec::new(),
            scalar_values: HashMap::new(),
            wanted_scalars: std::collections::HashSet::new(),
            counter_cell_arrays: HashMap::new(),
            counter_cell_class_cache: HashMap::new(),
            finalizer_resolved: false,
            finalizer_class_addr_opt: None,
            finalizer_referent_off_opt: None,
            finalizer_tally: HashMap::new(),
            finalizer_instances: Vec::new(),
            pool_resolved: false,
            pool_raw_records: Vec::new(),
            pool_class_addrs: vec![0u64; POOL_SENTINELS.len()],
            pool_core_off: None,
            pool_max_off: None,
            hikari_max_off: None,
            hikari_min_idle_off: None,
            hikari_total_off: None,
            hikari_active_off: None,
            hikari_idle_off: None,
        }
    }

    pub(crate) fn on_instance(
        &mut self,
        addr: u64,
        class_id: u64,
        blob: &[u8],
        p1: &Pass1,
        shallow: &[u32],
        descs: &[CollDesc],
    ) {
        let collect_attribution = self.collect_attribution;
        let obj_ref_width = self.obj_ref_width;
        let class_map = &p1.class_map;
        let strings = &p1.strings;

        self.treeified.on_instance(
            addr,
            class_id,
            blob,
            p1,
            shallow,
            &mut self.ic,
            obj_ref_width,
        );

        // Lazily resolve DirctByteBuffer class address and capacity offset once.
        if !self.dbb_resolved {
            self.dbb_resolved = true;
            let target_dbb_class = "java/nio/DirectByteBuffer";
            self.dbb_class_addr_opt = p1
                .class_map
                .iter()
                .find(|(_, ci)| {
                    p1.strings
                        .get(&ci.name_id)
                        .map(|s| s.as_str())
                        .unwrap_or("")
                        == target_dbb_class
                })
                .map(|(addr, _)| *addr);
            self.dbb_cap_off_opt = self.dbb_class_addr_opt.and_then(|class_addr| {
                field_offset(
                    class_addr,
                    "capacity",
                    "java/nio/Buffer",
                    class_map,
                    strings,
                    obj_ref_width,
                )
            });
        }
        if let (Some(dbb_addr), Some((cap_off, cap_ty))) =
            (self.dbb_class_addr_opt, self.dbb_cap_off_opt)
        {
            if class_id == dbb_addr {
                self.dbb_count += 1;
                let o = cap_off as usize;
                // F-03: dispatch by field type — capacity may be int or long.
                let cap: u64 = match cap_ty {
                    crate::types::HprofType::Long if o + 8 <= blob.len() => {
                        let v = i64::from_be_bytes(blob[o..o + 8].try_into().unwrap_or([0; 8]));
                        v.max(0) as u64
                    }
                    _ if o + 4 <= blob.len() => {
                        let v =
                            i32::from_be_bytes([blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]);
                        v.max(0) as u64
                    }
                    _ => 0,
                };
                self.dbb_capacity_sum += cap;
                let bucket = match cap {
                    0..=1023 => 0,
                    1024..=4095 => 1,
                    4096..=16383 => 2,
                    16384..=65535 => 3,
                    65536..=262143 => 4,
                    262144..=1_048_575 => 5,
                    1_048_576..=16_777_215 => 6,
                    _ => 7,
                };
                self.dbb_cap_buckets[bucket] += 1;
                if let Some(dense_idx) = self.ic.index_of(&p1.id_map, addr) {
                    let rec = (dense_idx as u32, cap);
                    if self.dbb_top_records.len() < DBB_TOP_CAP {
                        self.dbb_top_records.push(rec);
                    } else if let Some(min_pos) = self
                        .dbb_top_records
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, r)| r.1)
                        .map(|(i, _)| i)
                    {
                        if cap > self.dbb_top_records[min_pos].1 {
                            self.dbb_top_records[min_pos] = rec;
                        }
                    }
                }
            }
        }

        // Finalizer referent tally: detect java/lang/ref/Finalizer instances and
        // record the class of their `referent` field target. Done at scan time because
        // fwd_offsets/fwd_targets are consumed before build_model runs.
        if !self.finalizer_resolved {
            self.finalizer_resolved = true;
            self.finalizer_class_addr_opt = p1
                .class_map
                .iter()
                .find(|(_, ci)| {
                    p1.strings
                        .get(&ci.name_id)
                        .map(|s| s.as_str())
                        .unwrap_or("")
                        == "java/lang/ref/Finalizer"
                })
                .map(|(addr, _)| *addr);
            self.finalizer_referent_off_opt =
                self.finalizer_class_addr_opt.and_then(|class_addr| {
                    field_offset(
                        class_addr,
                        "referent",
                        "java/lang/ref/Reference",
                        class_map,
                        strings,
                        obj_ref_width,
                    )
                    .map(|(off, _ty)| off as usize)
                });
        }
        if let (Some(fin_addr), Some(ref_off)) = (
            self.finalizer_class_addr_opt,
            self.finalizer_referent_off_opt,
        ) {
            if class_id == fin_addr {
                if ref_off + obj_ref_width <= blob.len() {
                    let referent_addr = read_ref(&blob[ref_off..], obj_ref_width);
                    let fin_dense = self.ic.index_of(&p1.id_map, addr).map(|i| i as u32);
                    let (class_name, sh, referent_dense) = if referent_addr != 0 {
                        if let Some(ridx) = self.ic.index_of(&p1.id_map, referent_addr) {
                            let cname = p1
                                .class_ids
                                .get(ridx)
                                .and_then(|&cidx| p1.class_addr_table.get(cidx as usize))
                                .and_then(|&caddr| p1.class_map.get(&caddr))
                                .and_then(|ci| p1.strings.get(&ci.name_id))
                                .map(|n| crate::report::pretty_class_name(n))
                                .unwrap_or_else(|| "<unknown>".to_string());
                            let sh = shallow.get(ridx).copied().unwrap_or(0) as u64;
                            (cname, sh, ridx as u32)
                        } else {
                            ("<unknown>".to_string(), 0u64, u32::MAX)
                        }
                    } else {
                        ("<null>".to_string(), 0u64, u32::MAX)
                    };
                    const FIN_TALLY_CAP: usize = 200;
                    if self.finalizer_tally.contains_key(&class_name)
                        || self.finalizer_tally.len() < FIN_TALLY_CAP
                    {
                        let e = self.finalizer_tally.entry(class_name).or_insert((0, 0));
                        e.0 += 1;
                        e.1 += sh;
                    }
                    const FIN_INSTANCES_CAP: usize = 500_000;
                    if self.finalizer_instances.len() < FIN_INSTANCES_CAP {
                        if let Some(fidx) = fin_dense {
                            self.finalizer_instances.push((fidx, referent_dense));
                        }
                    }
                }
            }
        }

        // Pool state snapshot (P1): detect ThreadPoolExecutor and HikariPool instances,
        // read their integer configuration fields at scan time (before fwd CSR is consumed).
        if !self.pool_resolved {
            self.pool_resolved = true;
            for (slot, &(sentinel, _)) in POOL_SENTINELS.iter().enumerate() {
                let addr = p1
                    .class_map
                    .iter()
                    .find(|(_, ci)| {
                        p1.strings
                            .get(&ci.name_id)
                            .map(|s| s.as_str())
                            .unwrap_or("")
                            == sentinel
                    })
                    .map(|(a, _)| *a)
                    .unwrap_or(0);
                self.pool_class_addrs[slot] = addr;
            }
            // ThreadPoolExecutor (slot 0): corePoolSize + maximumPoolSize both in TPE
            let tpe_addr = self.pool_class_addrs[0];
            if tpe_addr != 0 {
                self.pool_core_off = field_offset(
                    tpe_addr,
                    "corePoolSize",
                    "java/util/concurrent/ThreadPoolExecutor",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
                self.pool_max_off = field_offset(
                    tpe_addr,
                    "maximumPoolSize",
                    "java/util/concurrent/ThreadPoolExecutor",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
            }
            // HikariPool (slot 1): maximumPoolSize + minimumIdle in HikariConfigMXBean /
            // HikariConfig (superclass); totalConnections / activeConnections /
            // idleConnections directly on HikariPool.
            let hikari_addr = self.pool_class_addrs[1];
            if hikari_addr != 0 {
                self.hikari_max_off = field_offset(
                    hikari_addr,
                    "maximumPoolSize",
                    "com/zaxxer/hikari/HikariConfig",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
                self.hikari_min_idle_off = field_offset(
                    hikari_addr,
                    "minimumIdle",
                    "com/zaxxer/hikari/HikariConfig",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
                self.hikari_total_off = field_offset(
                    hikari_addr,
                    "totalConnections",
                    "com/zaxxer/hikari/pool/HikariPool",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
                self.hikari_active_off = field_offset(
                    hikari_addr,
                    "activeConnections",
                    "com/zaxxer/hikari/pool/HikariPool",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
                self.hikari_idle_off = field_offset(
                    hikari_addr,
                    "idleConnections",
                    "com/zaxxer/hikari/pool/HikariPool",
                    class_map,
                    strings,
                    obj_ref_width,
                )
                .map(|(off, _)| off);
            }
        }

        // Check if this instance is a pool and capture fields.
        for (slot, &pool_addr) in self.pool_class_addrs.iter().enumerate() {
            if pool_addr != 0 && class_id == pool_addr {
                if self.pool_raw_records.len() < POOL_CAP {
                    let dense_idx = self
                        .ic
                        .index_of(&p1.id_map, addr)
                        .map(|i| i as u32)
                        .unwrap_or(u32::MAX);
                    let (f1, f2) = match slot {
                        0 => {
                            // ThreadPoolExecutor
                            let core = self
                                .pool_core_off
                                .and_then(|off| {
                                    let o = off as usize;
                                    if o + 4 <= blob.len() {
                                        Some(i32::from_be_bytes([
                                            blob[o],
                                            blob[o + 1],
                                            blob[o + 2],
                                            blob[o + 3],
                                        ]))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(i32::MIN);
                            let max_ps = self
                                .pool_max_off
                                .and_then(|off| {
                                    let o = off as usize;
                                    if o + 4 <= blob.len() {
                                        Some(i32::from_be_bytes([
                                            blob[o],
                                            blob[o + 1],
                                            blob[o + 2],
                                            blob[o + 3],
                                        ]))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(i32::MIN);
                            (core, max_ps)
                        }
                        1 => {
                            // HikariPool: f1 = maximumPoolSize, f2 = minimumIdle
                            let max_ps = self
                                .hikari_max_off
                                .and_then(|off| {
                                    let o = off as usize;
                                    if o + 4 <= blob.len() {
                                        Some(i32::from_be_bytes([
                                            blob[o],
                                            blob[o + 1],
                                            blob[o + 2],
                                            blob[o + 3],
                                        ]))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(i32::MIN);
                            let min_idle = self
                                .hikari_min_idle_off
                                .and_then(|off| {
                                    let o = off as usize;
                                    if o + 4 <= blob.len() {
                                        Some(i32::from_be_bytes([
                                            blob[o],
                                            blob[o + 1],
                                            blob[o + 2],
                                            blob[o + 3],
                                        ]))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(i32::MIN);
                            (max_ps, min_idle)
                        }
                        _ => (i32::MIN, i32::MIN),
                    };
                    self.pool_raw_records.push((dense_idx, slot as u8, f1, f2));
                }
                break;
            }
        }

        let role = *self
            .role_cache
            .entry(class_id)
            .or_insert_with(|| classify(class_id, class_map, strings, obj_ref_width, descs));
        match role {
            ClassRole::Plain => {}
            ClassRole::ScalarHolder { value_off, always } => {
                let v = match value_off.1 {
                    HprofType::Int => read_i32_at(blob, value_off.0).map(i64::from),
                    HprofType::Long => read_i64_at(blob, value_off.0),
                    _ => None,
                };
                if let Some(v) = v {
                    if always
                        || self.wanted_scalars.contains(&addr)
                        || self.scalar_values.len() < SCALAR_EARLY_CAP
                    {
                        self.scalar_values.insert(addr, v);
                    }
                }
            }
            ClassRole::Collection {
                desc_idx,
                size_off,
                array_off,
                rule,
            } => {
                let is_map = descs[desc_idx].kind == CollKind::Map;
                let coll_shallow = self
                    .ic
                    .index_of(&p1.id_map, addr)
                    .map(|i| shallow[i] as u64)
                    .unwrap_or(0);
                let kind = descs[desc_idx].kind.discriminant();
                let mut size = size_off.and_then(|(off, ty)| read_int_field(blob, off, ty));
                if size.is_none() {
                    if let Some(r) = rule {
                        size = self.note_size_rule(
                            r,
                            blob,
                            addr,
                            class_id,
                            kind,
                            is_map,
                            coll_shallow,
                        );
                    }
                }
                if let Some(size) = size {
                    self.record_coll_size(
                        addr,
                        class_id,
                        kind,
                        is_map,
                        coll_shallow,
                        size,
                        true,
                        p1,
                    );
                }
                if collect_attribution {
                    if let Some(cidx) = self.ic.index_of(&p1.id_map, addr) {
                        if self.container_records.len() < self.caps.container_cap {
                            self.container_records.insert(
                                addr,
                                ContainerRecord {
                                    container_idx: cidx as u32,
                                    elements: size.unwrap_or(0),
                                    kind: descs[desc_idx].kind.discriminant(),
                                    container_class: pretty_name(class_id, p1),
                                    capacity: size.unwrap_or(0),
                                },
                            );
                        } else {
                            self.containers_truncated = true;
                        }
                    }
                }
                if let Some((aoff, _)) = array_off {
                    let ao = aoff as usize;
                    if ao + obj_ref_width <= blob.len() {
                        let arr_addr = read_ref(&blob[ao..], obj_ref_width);
                        if arr_addr != 0 && self.wanted_arrays.len() < WANTED_CAP {
                            self.wanted_arrays.insert(
                                arr_addr,
                                ArrayWant {
                                    size: size.unwrap_or(0),
                                    is_map,
                                    coll_shallow,
                                    coll_idx: self
                                        .ic
                                        .index_of(&p1.id_map, addr)
                                        .map(|i| i as u32)
                                        .unwrap_or(u32::MAX),
                                    coll_kind: descs[desc_idx].kind.discriminant(),
                                    coll_class: pretty_name(class_id, p1),
                                    coll_addr: addr,
                                },
                            );
                        }
                    }
                }
            }
            ClassRole::Reference {
                kind_idx,
                referent_off,
                is_tl_entry,
                tl_value_off,
            } => {
                self.ref_instances[kind_idx] += 1;
                let (off, _ty) = referent_off;
                let o = off as usize;
                if o + obj_ref_width <= blob.len() {
                    let referent = read_ref(&blob[o..], obj_ref_width);
                    if referent == 0 {
                        self.null_referent_count[kind_idx] += 1;
                        if is_tl_entry {
                            self.tl_null_key_count += 1;
                            if self.tl_entry_records.len() < TL_ENTRY_CAP {
                                let val_idx = tl_value_off
                                    .and_then(|(voff, _)| {
                                        let vo = voff as usize;
                                        if vo + obj_ref_width <= blob.len() {
                                            let val_addr = read_ref(&blob[vo..], obj_ref_width);
                                            if val_addr != 0 {
                                                self.ic
                                                    .index_of(&p1.id_map, val_addr)
                                                    .map(|i| i as u32)
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        }
                                    })
                                    .unwrap_or(u32::MAX);
                                self.tl_entry_records.push((true, val_idx));
                            }
                        }
                    } else if let Some(ridx) = self.ic.index_of(&p1.id_map, referent) {
                        let name = class_name_of_index(ridx, p1);
                        let sh = shallow[ridx] as u64;
                        let hist = &mut self.ref_hist[kind_idx];
                        if hist.contains_key(&name) || hist.len() < REFERENT_HIST_CAP {
                            let e = hist.entry(name).or_insert((0, 0));
                            e.0 += 1;
                            e.1 += sh;
                        } else {
                            self.ref_hist_other[kind_idx].0 += 1;
                            self.ref_hist_other[kind_idx].1 += sh;
                        }
                        if self.referent_idx[kind_idx].len() < REFERENT_CAP {
                            self.referent_idx[kind_idx].push(ridx as u32);
                        }
                        if is_tl_entry && self.tl_entry_records.len() < TL_ENTRY_CAP {
                            let val_idx = tl_value_off
                                .and_then(|(voff, _)| {
                                    let vo = voff as usize;
                                    if vo + obj_ref_width <= blob.len() {
                                        let val_addr = read_ref(&blob[vo..], obj_ref_width);
                                        if val_addr != 0 {
                                            self.ic.index_of(&p1.id_map, val_addr).map(|i| i as u32)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(u32::MAX);
                            self.tl_entry_records.push((false, val_idx));
                        }
                    }
                }
            }
        }

        if collect_attribution && self.edges.len() < self.caps.field_ref_cap {
            // Borrow check: we need to call or_insert_with but the closure
            // references self.field_name_map and self.field_names which are
            // disjoint from self.obj_field_layout. Use a local flag to detect
            // whether we need to insert a new layout entry.
            if !self.obj_field_layout.contains_key(&class_id) {
                let raw = enumerate_object_fields(class_id, class_map, obj_ref_width);
                let mut layout: Vec<(u32, u32)> = Vec::with_capacity(raw.len());
                for (fname_id, off) in raw {
                    let field_key = if let Some(&k) = self.field_name_map.get(&fname_id) {
                        k
                    } else {
                        let key = self.field_names.len() as u32;
                        let fname = strings
                            .get(&fname_id)
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        self.field_names.push(fname);
                        self.field_name_map.insert(fname_id, key);
                        key
                    };
                    layout.push((field_key, off));
                }
                self.obj_field_layout.insert(class_id, layout);
            }
            let holder_class_key = if let Some(&k) = self.holder_class_map.get(&class_id) {
                k
            } else {
                let key = self.holder_class_names.len() as u32;
                self.holder_class_names.push(pretty_name(class_id, p1));
                self.holder_class_map.insert(class_id, key);
                key
            };
            // F-08: clone the layout to avoid aliasing `self` through a raw pointer
            // while also pushing to `self.edges` below.
            let layout = self.obj_field_layout[&class_id].clone();
            for &(field_key, offset) in &layout {
                if self.edges.len() >= self.caps.field_ref_cap {
                    self.edges_truncated = true;
                    break;
                }
                let o = offset as usize;
                if o + obj_ref_width <= blob.len() {
                    let pointee = read_ref(&blob[o..], obj_ref_width);
                    if pointee != 0 {
                        self.edges.push(HolderEdge {
                            pointee,
                            holder_class_key,
                            field_key,
                        });
                    }
                }
            }
        }

        if self.array_owner_by_addr.len() < ARRAY_OWNER_CAP {
            self.light_field_layout
                .entry(class_id)
                .or_insert_with(|| enumerate_object_fields(class_id, class_map, obj_ref_width));
            // F-08: clone layout and holder_name to avoid aliasing `self` through raw pointers.
            let layout = self.light_field_layout[&class_id].clone();
            let holder_name: String = if let Some(n) = self.pretty_name_cache.get(&class_id) {
                n.clone()
            } else {
                let n = pretty_name(class_id, p1);
                self.pretty_name_cache.insert(class_id, n.clone());
                n
            };
            for &(fname_id, offset) in &layout {
                let o = offset as usize;
                if o + obj_ref_width <= blob.len() {
                    let pointee = read_ref(&blob[o..], obj_ref_width);
                    if pointee != 0 && !self.array_owner_by_addr.contains_key(&pointee) {
                        let fname = strings.get(&fname_id).map(|s| s.as_str()).unwrap_or("");
                        self.array_owner_by_addr
                            .insert(pointee, format!("{}#{}", holder_name, fname));
                    }
                }
                if self.array_owner_by_addr.len() >= ARRAY_OWNER_CAP {
                    break;
                }
            }
        }

        if collect_attribution && self.node_kv_raw.len() < self.caps.node_kv_cap {
            self.node_kv_layout.entry(class_id).or_insert_with(|| {
                let raw_name = class_map
                    .get(&class_id)
                    .and_then(|ci| strings.get(&ci.name_id))
                    .map(|s| s.as_str())
                    .unwrap_or("");
                let is_wrapper = raw_name.ends_with("$Node")
                    || raw_name.ends_with("$Entry")
                    || raw_name.ends_with("$MapEntry")
                    || raw_name.ends_with("$HashEntry")
                    || raw_name.ends_with("$KeyValueHolder");
                if !is_wrapper {
                    return None;
                }
                let mut key_off: Option<u32> = None;
                let mut val_off: Option<u32> = None;
                let mut byte_offset: u32 = 0;
                let mut cur = class_id;
                'outer: while let Some(ci) = class_map.get(&cur) {
                    for &(fname_id, ftype) in &ci.fields {
                        let fsize = if ftype == crate::types::HprofType::Object {
                            obj_ref_width as u32
                        } else {
                            ftype.byte_size() as u32
                        };
                        if ftype == crate::types::HprofType::Object {
                            let fname = strings.get(&fname_id).map(|s| s.as_str()).unwrap_or("");
                            if fname == "key" {
                                key_off = Some(byte_offset);
                            } else if fname == "value" || fname == "val" {
                                val_off = Some(byte_offset);
                            }
                        }
                        byte_offset += fsize;
                        if key_off.is_some() && val_off.is_some() {
                            break 'outer;
                        }
                    }
                    if ci.super_id == 0 {
                        break;
                    }
                    cur = ci.super_id;
                }
                match (key_off, val_off) {
                    (Some(k), Some(v)) => Some((k, v)),
                    _ => None,
                }
            });
            if let Some((key_off, val_off)) = self.node_kv_layout[&class_id] {
                if let Some(self_idx) = self.ic.index_of(&p1.id_map, addr) {
                    let ko = key_off as usize;
                    let vo = val_off as usize;
                    let key_dense = if ko + obj_ref_width <= blob.len() {
                        let r = read_ref(&blob[ko..], obj_ref_width);
                        if r != 0 {
                            self.ic
                                .index_of(&p1.id_map, r)
                                .map(|i| i as u32)
                                .unwrap_or(u32::MAX)
                        } else {
                            u32::MAX
                        }
                    } else {
                        u32::MAX
                    };
                    let val_dense = if vo + obj_ref_width <= blob.len() {
                        let r = read_ref(&blob[vo..], obj_ref_width);
                        if r != 0 {
                            self.ic
                                .index_of(&p1.id_map, r)
                                .map(|i| i as u32)
                                .unwrap_or(u32::MAX)
                        } else {
                            u32::MAX
                        }
                    } else {
                        u32::MAX
                    };
                    self.node_kv_raw
                        .insert(self_idx as u32, (key_dense, val_dense));
                }
            }
        }
    }

    pub(crate) fn on_prim_array(
        &mut self,
        addr: u64,
        elem_type: u8,
        count: u64,
        bytes: &[u8],
        p1: &Pass1,
        shallow: &[u32],
    ) {
        let collect_attribution = self.collect_attribution;
        let (idx, sh) = match self.ic.index_of(&p1.id_map, addr) {
            Some(i) => (i as u32, shallow[i] as u64),
            None => (u32::MAX, 0),
        };
        if idx != u32::MAX {
            self.top_prim
                .add(idx, elem_type as u64, count, sh, u64::MAX);
        }
        if collect_attribution && idx != u32::MAX {
            if self.container_records.len() < CONTAINER_CAP {
                self.container_records.insert(
                    addr,
                    ContainerRecord {
                        container_idx: idx,
                        elements: count,
                        kind: 7,
                        container_class: prim_array_class_name(elem_type).to_string(),
                        capacity: count,
                    },
                );
            } else {
                self.containers_truncated = true;
            }
        }
        if count < 2 {
            return;
        }
        let esz = match HprofType::from_code(elem_type) {
            Some(t) => t.byte_size(),
            None => return,
        };
        if esz == 0 || bytes.len() < esz * 2 {
            return;
        }
        let first = &bytes[0..esz];
        let all_equal = bytes
            .chunks_exact(esz)
            .take(count as usize)
            .all(|c| c == first);
        if !all_equal {
            return;
        }
        let value = decode_prim_value(elem_type, first);
        let key = (elem_type, count, value);
        if self.const_groups.contains_key(&key) || self.const_groups.len() < CONST_ARRAY_CAP {
            let e = self.const_groups.entry(key).or_insert((0, 0));
            e.0 += 1;
            e.1 += sh;
            if collect_attribution {
                let s = self.const_owner_samples.entry(key).or_default();
                if s.len() < CONST_ARRAY_OWNER_SAMPLE {
                    s.push(addr);
                }
            }
        } else {
            self.const_truncated = true;
            self.const_other.0 += 1;
            self.const_other.1 += sh;
        }
    }

    pub(crate) fn on_obj_array(
        &mut self,
        addr: u64,
        array_class_id: u64,
        count: u64,
        elem_ref_bytes: &[u8],
        p1: &Pass1,
        shallow: &[u32],
    ) {
        if count == 0 {
            return;
        }
        self.treeified.on_obj_array(
            addr,
            array_class_id,
            count,
            elem_ref_bytes,
            p1,
            &mut self.ic,
            self.obj_ref_width,
        );
        let is_counter_cells = *self
            .counter_cell_class_cache
            .entry(array_class_id)
            .or_insert_with(|| {
                p1.class_map
                    .get(&array_class_id)
                    .and_then(|ci| p1.strings.get(&ci.name_id))
                    .is_some_and(|n| n.contains("ConcurrentHashMap$CounterCell"))
            });
        if is_counter_cells {
            let w = self.obj_ref_width;
            let cells: Vec<u64> = elem_ref_bytes
                .chunks_exact(w)
                .map(|c| read_ref(c, w))
                .filter(|&a| a != 0)
                .collect();
            self.counter_cell_arrays.insert(addr, cells);
        }
        let collect_attribution = self.collect_attribution;
        let obj_ref_width = self.obj_ref_width;
        let mut non_null: u64 = 0;
        // Only decode slot targets when collect_attribution is on. We eagerly
        // check wanted_arrays to avoid allocating a Vec for arrays that will
        // never be joined (the common case: most arrays are not backing arrays
        // of a tracked collection). When the owning instance hasn't been seen
        // yet (addr not in wanted_arrays), we speculatively store in
        // obj_array_deferred_slots so finish() can move them over.
        let mut slot_targets: Option<Vec<u32>> = None;
        let in_wanted = collect_attribution && self.wanted_arrays.contains_key(&addr);
        let slots_cap = self.obj_array_wanted_slots.len() + self.obj_array_deferred_slots.len();
        let capture_slots =
            collect_attribution && (in_wanted || slots_cap < self.caps.coll_values_group_cap);
        for slot in 0..count as usize {
            let off = slot * obj_ref_width;
            if off + obj_ref_width > elem_ref_bytes.len() {
                break;
            }
            let r = read_ref(&elem_ref_bytes[off..], obj_ref_width);
            if r != 0 {
                non_null += 1;
                if capture_slots {
                    let tgts = slot_targets.get_or_insert_with(Vec::new);
                    if tgts.len() < self.caps.coll_values_per_collection {
                        if let Some(ti) = self.ic.index_of(&p1.id_map, r) {
                            tgts.push(ti as u32);
                        }
                    }
                }
            }
        }
        let (arr_idx, arr_shallow) = match self.ic.index_of(&p1.id_map, addr) {
            Some(i) => (i as u32, shallow[i] as u64),
            None => (u32::MAX, 0),
        };
        let arr_wasted = count
            .saturating_sub(non_null)
            .saturating_mul(obj_ref_width as u64);
        self.array_fill
            .add(non_null, count, arr_shallow, arr_wasted);
        if arr_idx != u32::MAX {
            self.top_obj
                .add(arr_idx, array_class_id, count, arr_shallow, non_null);
        }
        if collect_attribution && arr_idx != u32::MAX {
            if self.container_records.len() < CONTAINER_CAP {
                self.container_records.insert(
                    addr,
                    ContainerRecord {
                        container_idx: arr_idx,
                        elements: non_null,
                        kind: 6,
                        container_class: pretty_name(array_class_id, p1),
                        capacity: count,
                    },
                );
            } else {
                self.containers_truncated = true;
            }
        }
        // Always push compact (addr, non_null, count) for finish()-time joins.
        self.obj_array_raw_compact.push((addr, non_null, count));
        // Stash slot targets if captured.
        if let Some(tgts) = slot_targets {
            if in_wanted {
                self.obj_array_wanted_slots.insert(addr, tgts);
            } else {
                self.obj_array_deferred_slots.insert(addr, tgts);
            }
        }
    }

    /// Apply a derived-size rule at scan time: an immediate size for rules
    /// that need only this object (BitCount), otherwise queue for `finish()`.
    #[allow(clippy::too_many_arguments)]
    fn note_size_rule(
        &mut self,
        r: RuleOff,
        blob: &[u8],
        addr: u64,
        class_id: u64,
        kind: u8,
        is_map: bool,
        coll_shallow: u64,
    ) -> Option<u64> {
        let w = self.obj_ref_width;
        let rule = match r {
            RuleOff::BitCount(off) => {
                return read_i64_at(blob, off).map(|v| u64::from(v.count_ones()));
            }
            RuleOff::Delegate(off) => PendingRule::Delegate(read_ref_at(blob, off, w)?),
            RuleOff::ArrayLen(off) => PendingRule::ArrayLen(read_ref_at(blob, off, w)?),
            RuleOff::Atomic(off) => {
                let a = read_ref_at(blob, off, w)?;
                if a != 0 && self.pending_sizes.len() < PENDING_CAP {
                    self.wanted_scalars.insert(a);
                }
                PendingRule::Atomic(a)
            }
            RuleOff::Chm { base, cells } => PendingRule::Chm {
                base: read_i64_at(blob, base)?,
                cells: read_ref_at(blob, cells, w)?,
            },
        };
        if self.pending_sizes.len() < PENDING_CAP {
            self.pending_sizes.push(PendingSize {
                coll_addr: addr,
                class_id,
                kind,
                is_map,
                coll_shallow,
                rule,
            });
        }
        None
    }

    /// Record one collection's element count. `aggregate` = false records it
    /// per object only (@collectionSize, container attribution): used for
    /// wrappers, whose wrapped collection is already in the aggregate views.
    #[allow(clippy::too_many_arguments)]
    fn record_coll_size(
        &mut self,
        addr: u64,
        class_id: u64,
        kind: u8,
        is_map: bool,
        coll_shallow: u64,
        size: u64,
        aggregate: bool,
        p1: &Pass1,
    ) {
        if aggregate {
            // I5: a size-0 collection whose class is a known singleton
            // sentinel (`Collections.emptyList()`, `scala.Nil$`, …) is
            // an EXPECTED runtime constant, not pre-allocated waste.
            // Tally it separately so the empty-collection signal
            // doesn't claim the 70–80% sentinel share as app waste.
            let is_sentinel = size == 0
                && *self
                    .sentinel_cache
                    .entry(class_id)
                    .or_insert_with(|| is_singleton_sentinel_class(class_id, p1));
            self.coll_size_acc.add(size, coll_shallow, is_sentinel);
            self.coll_total += 1;
            if is_map {
                self.map_total += 1;
            }
            let ks = &mut self.kind_stats[kind as usize];
            ks.0 += 1;
            ks.1 = ks.1.saturating_add(size);
            ks.2 = ks.2.saturating_add(coll_shallow);
            ks.3 = ks.3.max(size);
        }
        // Capture per-object size for @collectionSize OQL attribute.
        if let Some(cidx) = self.ic.index_of(&p1.id_map, addr) {
            self.coll_sizes
                .push((cidx as u32, size.try_into().unwrap_or(u32::MAX - 1)));
        }
        // Derived sizes arrive after the scan-time container record exists.
        if let Some(rec) = self.container_records.get_mut(&addr) {
            rec.elements = size;
            if rec.capacity == 0 {
                rec.capacity = size;
            }
        }
    }

    /// Resolve derived collection sizes queued during the scan.
    fn resolve_pending_sizes(&mut self, p1: &Pass1) {
        if self.pending_sizes.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_sizes);
        let want_len: std::collections::HashSet<u64> = pending
            .iter()
            .filter_map(|p| match p.rule {
                PendingRule::ArrayLen(a) => Some(a),
                _ => None,
            })
            .collect();
        let mut arr_len: HashMap<u64, u64> = HashMap::new();
        if !want_len.is_empty() {
            for &(a, _non_null, count) in &self.obj_array_raw_compact {
                if want_len.contains(&a) {
                    arr_len.insert(a, count);
                }
            }
        }
        let clamp = |v: i64| v.clamp(0, i32::MAX as i64) as u64;
        let mut delegates: Vec<PendingSize> = Vec::new();
        for p in pending {
            let size = match p.rule {
                PendingRule::Delegate(_) => {
                    delegates.push(p);
                    continue;
                }
                // A null backing array means an empty collection.
                PendingRule::ArrayLen(0) => Some(0),
                PendingRule::ArrayLen(a) => arr_len.get(&a).copied(),
                PendingRule::Atomic(a) => self.scalar_values.get(&a).map(|&v| clamp(v)),
                PendingRule::Chm { base, cells } => {
                    let mut sum = base;
                    if cells != 0 {
                        if let Some(cs) = self.counter_cell_arrays.get(&cells) {
                            for c in cs {
                                sum = sum.saturating_add(*self.scalar_values.get(c).unwrap_or(&0));
                            }
                        }
                    }
                    Some(clamp(sum))
                }
            };
            if let Some(size) = size {
                self.record_coll_size(
                    p.coll_addr,
                    p.class_id,
                    p.kind,
                    p.is_map,
                    p.coll_shallow,
                    size,
                    true,
                    p1,
                );
            }
        }
        // Wrappers: chains (Properties → CHM, unmodifiable(synchronized(x)))
        // resolve over a few rounds; a cycle or unknown target stays unsized.
        for _ in 0..8 {
            if delegates.is_empty() {
                break;
            }
            sort_coll_sizes(&mut self.coll_sizes);
            let mut rest = Vec::new();
            let before = delegates.len();
            for p in delegates {
                let PendingRule::Delegate(t) = p.rule else {
                    unreachable!()
                };
                let tsize = self
                    .ic
                    .index_of(&p1.id_map, t)
                    .and_then(|i| crate::pass2::coll_size_of(&self.coll_sizes, i as u32));
                match tsize {
                    Some(sz) => self.record_coll_size(
                        p.coll_addr,
                        p.class_id,
                        p.kind,
                        p.is_map,
                        p.coll_shallow,
                        u64::from(sz),
                        false,
                        p1,
                    ),
                    None => rest.push(p),
                }
            }
            delegates = rest;
            if delegates.len() == before {
                break;
            }
        }
    }

    pub(crate) fn finish(mut self, p1: &Pass1) -> std::io::Result<FieldDecodeViews> {
        self.resolve_pending_sizes(p1);
        sort_coll_sizes(&mut self.coll_sizes);
        self.coll_sizes.shrink_to_fit();
        let obj_ref_width = self.obj_ref_width;
        let collect_attribution = self.collect_attribution;

        let mut coll_fill_tracked: u64 = 0;
        let mut map_collision_tracked: u64 = 0;
        let mut coll_values: Vec<CollValuesRaw> = Vec::new();
        let mut coll_values_truncated = false;

        // Move any deferred slot-targets that turned out to be in wanted_arrays
        // into obj_array_wanted_slots. Deferred entries whose address never
        // appeared as a backing array are simply discarded (slot targets unused).
        for (addr, tgts) in self.obj_array_deferred_slots.drain() {
            if self.wanted_arrays.contains_key(&addr) {
                if self.obj_array_wanted_slots.len() < self.caps.coll_values_group_cap {
                    self.obj_array_wanted_slots.insert(addr, tgts);
                }
            }
            // else: not a wanted array; discard slot targets (never used)
        }

        for (addr, non_null, count) in self.obj_array_raw_compact.drain(..) {
            if let Some(want) = self.wanted_arrays.get(&addr) {
                let used = if want.size > 0 { want.size } else { non_null };
                let wasted = count
                    .saturating_sub(used.min(count))
                    .saturating_mul(obj_ref_width as u64);
                self.coll_fill.add(used, count, want.coll_shallow, wasted);
                coll_fill_tracked += 1;
                if collect_attribution {
                    if let Some(rec) = self.container_records.get_mut(&want.coll_addr) {
                        rec.elements = used;
                        rec.capacity = count;
                    }
                }
                if want.is_map {
                    self.map_collision
                        .add(non_null, count, want.coll_shallow, 0);
                    map_collision_tracked += 1;
                }
                // coll_idx is u32::MAX when the collection itself is not in the
                // IdMap (field decode visits every instance); there is no
                // container to attribute to, as at the other container sites.
                if collect_attribution && want.coll_idx != u32::MAX {
                    if let Some(slot_targets) = self.obj_array_wanted_slots.remove(&addr) {
                        if !slot_targets.is_empty() {
                            if coll_values.len() < self.caps.coll_values_group_cap {
                                coll_values.push(CollValuesRaw {
                                    container_idx: want.coll_idx,
                                    kind: want.coll_kind,
                                    container_class: want.coll_class.clone(),
                                    owner: None,
                                    value_indices: slot_targets,
                                });
                            } else {
                                coll_values_truncated = true;
                            }
                        }
                    }
                }
            }
        }

        let attribution_raw = if collect_attribution {
            Some(join_attribution(
                &self.edges,
                &self.container_records,
                &self.holder_class_names,
                &self.field_names,
            ))
        } else {
            None
        };
        let attribution_truncated =
            self.edges_truncated || self.containers_truncated || coll_values_truncated;

        let owner_by_addr: HashMap<u64, String> = if collect_attribution {
            let mut m = self.array_owner_by_addr;
            for e in &self.edges {
                m.entry(e.pointee).or_insert_with(|| {
                    format!(
                        "{}#{}",
                        self.holder_class_names
                            .get(e.holder_class_key as usize)
                            .map(|s| s.as_str())
                            .unwrap_or("?"),
                        self.field_names
                            .get(e.field_key as usize)
                            .map(|s| s.as_str())
                            .unwrap_or("?"),
                    )
                });
            }
            m
        } else {
            self.array_owner_by_addr
        };

        let fields_by_size_raw: Option<Vec<FieldSizeRaw>> = if collect_attribution {
            Some(assemble_field_size_raw(
                &self.edges,
                &self.holder_class_names,
                &self.field_names,
                p1,
            ))
        } else {
            None
        };

        let coll_values_raw: Option<Vec<CollValuesRaw>> = if collect_attribution {
            for c in &mut coll_values {
                let addr = p1.id_map.addr_at(c.container_idx as usize);
                c.owner = owner_by_addr.get(&addr).cloned();
            }
            Some(coll_values)
        } else {
            None
        };

        const KIND_ORDER: [CollKind; 6] = [
            CollKind::List,
            CollKind::Map,
            CollKind::Set,
            CollKind::Deque,
            CollKind::Queue,
            CollKind::Tree,
        ];
        let kind_summary = CollectionKindSummary {
            kinds: KIND_ORDER
                .iter()
                .filter_map(|&k| {
                    let (count, total_elements, total_shallow, max_elements) =
                        self.kind_stats[k.discriminant() as usize];
                    (count > 0).then(|| CollectionKindStat {
                        kind: k.label().to_string(),
                        count,
                        total_elements,
                        total_shallow,
                        max_elements,
                    })
                })
                .collect(),
        };
        let treeified_bins = {
            let wanted = &self.wanted_arrays;
            let sizes = &self.coll_sizes;
            std::mem::take(&mut self.treeified).finish(
                p1,
                |arr| {
                    wanted.get(&arr).filter(|w| w.is_map).map(|w| {
                        let entries = (w.coll_idx != u32::MAX)
                            .then(|| crate::pass2::coll_size_of(sizes, w.coll_idx))
                            .flatten()
                            .map(u64::from)
                            .unwrap_or(w.size);
                        (w.coll_idx, w.coll_class.clone(), entries, w.coll_addr)
                    })
                },
                |map_addr| owner_by_addr.get(&map_addr).cloned(),
            )
        };
        let collections = CollectionsAnalysis {
            collection_fill_ratio: CollectionFillRatio {
                tracked: coll_fill_tracked,
                total: self.coll_total,
                buckets: self.coll_fill.into_buckets(),
            },
            collections_by_size: self.coll_size_acc.into_by_size(),
            array_fill_ratio: ArrayFillRatio {
                tracked: self.array_fill.total_objects(),
                buckets: self.array_fill.into_buckets(),
            },
            map_collision_ratio: MapCollisionRatio {
                tracked: map_collision_tracked,
                total: self.map_total,
                buckets: self.map_collision.into_buckets(),
            },
            treeified_bins,
            constant_primitive_arrays: assemble_const_arrays(
                self.const_groups,
                self.const_owner_samples,
                Some(&owner_by_addr),
                self.const_other,
                self.const_truncated,
            ),
            top_prim_arrays: self.top_prim.into_top_arrays(
                p1,
                prim_array_name_of_key,
                Some(&owner_by_addr),
            ),
            top_obj_arrays: self.top_obj.into_top_arrays(
                p1,
                obj_array_name_of_key,
                Some(&owner_by_addr),
            ),
            kind_summary,
        };

        let references = ReferencesAnalysis {
            soft: assemble_ref_stats(
                "Soft",
                self.ref_instances[0],
                &self.ref_hist[0],
                self.ref_hist_other[0],
            ),
            weak: assemble_ref_stats(
                "Weak",
                self.ref_instances[1],
                &self.ref_hist[1],
                self.ref_hist_other[1],
            ),
            phantom: assemble_ref_stats(
                "Phantom",
                self.ref_instances[2],
                &self.ref_hist[2],
                self.ref_hist_other[2],
            ),
        };

        Ok((
            collections,
            references,
            self.referent_idx,
            self.null_referent_count,
            attribution_raw,
            fields_by_size_raw,
            coll_values_raw,
            if collect_attribution {
                Some(self.node_kv_raw)
            } else {
                None
            },
            attribution_truncated,
            self.dbb_capacity_sum,
            self.dbb_count,
            self.dbb_cap_buckets,
            {
                let mut top = self.dbb_top_records;
                top.sort_unstable_by_key(|b| std::cmp::Reverse(b.1));
                top
            },
            self.tl_null_key_count,
            self.tl_entry_records,
            self.coll_sizes,
            {
                // Sort by count desc, convert to Vec<(String, u64, u64)>.
                let mut v: Vec<(String, u64, u64)> = self
                    .finalizer_tally
                    .into_iter()
                    .map(|(name, (count, sh))| (name, count, sh))
                    .collect();
                v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                v
            },
            self.finalizer_instances,
            self.pool_raw_records,
            self.pool_class_addrs,
        ))
    }
}

// ── Main entry point ─────────────────────────────────────────────────────────

/// Return type of [`build_field_decode_views`]: the collection & reference
/// views, the per-kind referent indices, the optional raw attribution records
/// (`Some` only under `--collections`), the optional raw fields-by-size groups
/// (`Some` only under `--collections`), a truncation flag, and the sum/count of
/// `capacity` fields across all `java/nio/DirectByteBuffer` instances.
type FieldDecodeViews = (
    CollectionsAnalysis,
    ReferencesAnalysis,
    [Vec<u32>; 3],
    [u64; 3], // null_referent_count per kind
    Option<Vec<AttributionRaw>>,
    Option<Vec<FieldSizeRaw>>,
    Option<Vec<CollValuesRaw>>,
    Option<HashMap<u32, (u32, u32)>>, // node_kv: wrapper dense idx → (key, val)
    bool,
    u64,                      // direct_byte_buffer_capacity_sum
    u64,                      // direct_byte_buffer_count
    [u64; 8], // dbb_cap_buckets: [<1KB, 1–4KB, 4–16KB, 16–64KB, 64–256KB, 256KB–1MB, 1–16MB, ≥16MB]
    Vec<(u32, u64)>, // dbb_top_records: (dense_idx, capacity) top-50 by capacity desc
    u64,      // thread_local_null_key_count
    Vec<(bool, u32)>, // tl_entry_records: (is_stale, value_dense_idx)
    Vec<(u32, u32)>, // coll_sizes: (dense_idx, element count), sorted by dense_idx
    Vec<(String, u64, u64)>, // finalizer_referent_class_tally: (class_name, count, shallow_sum), sorted by count desc
    Vec<(u32, u32)>,         // finalizer_instances: (finalizer_dense_idx, referent_dense_idx)
    Vec<(u32, u8, i32, i32)>, // pool_raw_records: (dense_idx, slot, field1, field2)
    Vec<u64>,                // pool_class_addrs: class-object address per POOL_SENTINELS slot
);

/// Compute the collection/array/reference views in exactly THREE full-file
/// scans. Returns `(collections, references, reference_referent_idx)`; the
/// caller computes `only_weakly_retained` later from the referent indices +
/// `idom`. Must run while `p1.class_map` / `p1.strings` are still alive.
pub(crate) fn build_field_decode_views<O>(
    open: O,
    p1: &Pass1,
    shallow: &[u32],
    collect_attribution: bool,
    caps: CollCaps,
    descs: &[CollDesc],
) -> std::io::Result<FieldDecodeViews>
where
    O: Fn() -> std::io::Result<crate::reader::HprofReader>,
{
    let mut state = FieldDecodeState::new(p1.id_size, collect_attribution, caps);
    scan_all_records(&open, p1.id_size, |rec| match rec {
        Record::Instance(addr, class_id, blob) => {
            state.on_instance(addr, class_id, blob, p1, shallow, descs)
        }
        Record::PrimArray(addr, elem_type, count, bytes) => {
            state.on_prim_array(addr, elem_type, count, bytes, p1, shallow)
        }
        Record::ObjArray(addr, class_id, count, refs) => {
            state.on_obj_array(addr, class_id, count, refs, p1, shallow)
        }
    })?;
    state.finish(p1)
}

/// Size-histogram accumulator (power-of-two upper bounds + empty count).
/// `sentinel` empties (known JDK/Kotlin/Scala/Guava singleton constants) are
/// tallied separately from plain empties — see [`is_singleton_sentinel_class`].
#[derive(Default)]
struct SizeHistAcc {
    tracked: u64,
    empty: u64,
    /// Shallow bytes of the plain (non-sentinel) empties.
    empty_shallow: u64,
    /// Empty collections whose class is a recognized singleton sentinel.
    sentinel_empty: u64,
    /// upper_len → (objects, shallow).
    buckets: std::collections::BTreeMap<u64, (u64, u64)>,
}

impl SizeHistAcc {
    fn add(&mut self, size: u64, shallow: u64, sentinel: bool) {
        self.tracked += 1;
        if size == 0 {
            if sentinel {
                self.sentinel_empty += 1;
            } else {
                self.empty += 1;
                self.empty_shallow += shallow;
            }
            return;
        }
        let upper = size_hist_upper(size);
        let e = self.buckets.entry(upper).or_insert((0, 0));
        e.0 += 1;
        e.1 += shallow;
    }
    fn into_by_size(self) -> CollectionsBySize {
        let buckets = self
            .buckets
            .into_iter()
            .map(|(upper_len, (objects, shallow))| SizeHistogramBucket {
                upper_len,
                objects,
                shallow,
            })
            .collect();
        CollectionsBySize {
            tracked: self.tracked,
            empty_count: self.empty,
            singleton_sentinels: self.sentinel_empty,
            empty_shallow: self.empty_shallow,
            buckets,
        }
    }
}

impl FillAcc {
    fn total_objects(&self) -> u64 {
        self.objects.iter().sum()
    }
}

/// Build the ConstantPrimitiveArrays view, sorting rows deterministically
/// (objects desc, then array_class asc, then length asc) and appending an
/// "other" fold row when the cap was hit.
fn assemble_const_arrays(
    groups: HashMap<(u8, u64, i64), (u64, u64)>,
    owner_samples: HashMap<(u8, u64, i64), Vec<u64>>,
    owner_by_addr: Option<&HashMap<u64, String>>,
    other: (u64, u64),
    truncated: bool,
) -> ConstantPrimitiveArrays {
    let mut rows: Vec<ConstantArrayRow> = groups
        .into_iter()
        .map(|((elem_type, length, value), (objects, shallow))| {
            // Dominant `Class#field` across this group's sampled member
            // arrays: tally owners, pick the most frequent (ties broken by
            // lexicographically smallest owner for determinism).
            let owner = owner_by_addr.and_then(|m| {
                let sample = owner_samples.get(&(elem_type, length, value))?;
                let mut counts: HashMap<&str, u64> = HashMap::new();
                for addr in sample {
                    if let Some(o) = m.get(addr) {
                        *counts.entry(o.as_str()).or_insert(0) += 1;
                    }
                }
                counts
                    .into_iter()
                    .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
                    .map(|(o, _)| o.to_string())
            });
            let array_class = crate::report::pretty_class_name(prim_array_class_name(elem_type));
            let is_jdk = is_jdk_array(&array_class);
            ConstantArrayRow {
                array_class,
                length,
                value,
                objects,
                shallow,
                owner,
                is_jdk,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.shallow
            .cmp(&a.shallow)
            .then(b.objects.cmp(&a.objects))
            .then(a.array_class.cmp(&b.array_class))
            .then(a.length.cmp(&b.length))
            .then(a.value.cmp(&b.value))
    });
    if truncated && other.0 > 0 {
        rows.push(ConstantArrayRow {
            array_class: "<other>".to_string(),
            length: 0,
            value: 0,
            objects: other.0,
            shallow: other.1,
            owner: None,
            is_jdk: false,
        });
    }
    ConstantPrimitiveArrays { rows, truncated }
}

fn is_jdk_array(array_class: &str) -> bool {
    // Primitive arrays (byte[], int[], etc.) have no dot — always JDK
    !array_class.contains('.')
        || array_class.starts_with("java.")
        || array_class.starts_with("javax.")
        || array_class.starts_with("jdk.")
        || array_class.starts_with("sun.")
        || array_class.starts_with("com.sun.")
}

/// Build one ReferenceStats, or None when the kind is absent. Rows sorted
/// objects desc then class asc; an "<other>" row folds classes beyond the cap.
fn assemble_ref_stats(
    kind: &str,
    instances: u64,
    hist: &HashMap<String, (u64, u64)>,
    other: (u64, u64),
) -> Option<ReferenceStats> {
    if instances == 0 {
        return None;
    }
    let mut rows: Vec<RefStatClassRow> = hist
        .iter()
        .map(|(name, &(objects, shallow))| RefStatClassRow {
            pretty_class: name.clone(),
            objects,
            shallow,
            retained: 0, // back-filled by build_references() after dominator pass
        })
        .collect();
    rows.sort_by(|a, b| {
        b.objects
            .cmp(&a.objects)
            .then(a.pretty_class.cmp(&b.pretty_class))
    });
    if other.0 > 0 {
        rows.push(RefStatClassRow {
            pretty_class: "<other>".to_string(),
            objects: other.0,
            shallow: other.1,
            retained: 0, // back-filled by build_references()
        });
    }
    Some(ReferenceStats {
        kind: kind.to_string(),
        reference_instances: instances,
        null_referent_count: 0, // populated by build_references()
        referent_histogram: rows,
        only_weakly_retained: Vec::new(),
    })
}

/// Read an integer instance field from a big-endian INSTANCE_DUMP blob at
/// `off`, interpreting per `ty`. Returns the value as u64 (sign not needed for
/// a collection size). None when the field type is non-integral or out of range.
fn read_int_field(blob: &[u8], off: u32, ty: HprofType) -> Option<u64> {
    let o = off as usize;
    match ty {
        HprofType::Int => {
            if o + 4 > blob.len() {
                return None;
            }
            let v = i32::from_be_bytes([blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]);
            Some(v.max(0) as u64)
        }
        HprofType::Short => {
            if o + 2 > blob.len() {
                return None;
            }
            let v = i16::from_be_bytes([blob[o], blob[o + 1]]);
            Some(v.max(0) as u64)
        }
        HprofType::Long => {
            if o + 8 > blob.len() {
                return None;
            }
            let v = i64::from_be_bytes([
                blob[o],
                blob[o + 1],
                blob[o + 2],
                blob[o + 3],
                blob[o + 4],
                blob[o + 5],
                blob[o + 6],
                blob[o + 7],
            ]);
            // A Java collection's element count is an `int` (`size()`), even
            // when backed by a `long` counter (ConcurrentHashMap.baseCount).
            // Clamp so per-kind sums over many objects cannot overflow u64 on
            // a malformed/odd layout (fuzz finding: `size:long` = 0x1111…).
            Some(v.clamp(0, i32::MAX as i64) as u64)
        }
        _ => None,
    }
}

/// Decode a single primitive-array element (big-endian) to an i64 for the
/// constant-array row's `value`. Floating types are bit-cast into the i64 so a
/// constant fill is still recorded exactly.
fn decode_prim_value(elem_type: u8, bytes: &[u8]) -> i64 {
    match HprofType::from_code(elem_type) {
        Some(HprofType::Boolean) | Some(HprofType::Byte) => {
            if bytes.is_empty() {
                0
            } else {
                bytes[0] as i8 as i64
            }
        }
        Some(HprofType::Char) => {
            // Java `char` is an unsigned 16-bit value (0..=65535); decode as u16
            // so a high-code-point fill (e.g. '￿') is not recorded negative.
            if bytes.len() < 2 {
                0
            } else {
                u16::from_be_bytes([bytes[0], bytes[1]]) as i64
            }
        }
        Some(HprofType::Short) => {
            if bytes.len() < 2 {
                0
            } else {
                i16::from_be_bytes([bytes[0], bytes[1]]) as i64
            }
        }
        Some(HprofType::Int) | Some(HprofType::Float) => {
            if bytes.len() < 4 {
                0
            } else {
                i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64
            }
        }
        Some(HprofType::Long) | Some(HprofType::Double) => {
            if bytes.len() < 8 {
                0
            } else {
                i64::from_be_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                ])
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fuzz finding (tests/fuzz_graph.rs): a collection class with a `long` size
    // field yielded ~0x1111_1111_1111_1111 per object and overflowed the
    // per-kind u64 size sum. Element counts are Java ints; clamp to i32::MAX.
    #[test]
    fn read_int_field_clamps_long_size_to_int_range() {
        let huge = 0x1111_1111_1111_1111i64.to_be_bytes();
        assert_eq!(
            read_int_field(&huge, 0, HprofType::Long),
            Some(i32::MAX as u64)
        );
        let neg = (-5i64).to_be_bytes();
        assert_eq!(read_int_field(&neg, 0, HprofType::Long), Some(0));
        let ok = 42i64.to_be_bytes();
        assert_eq!(read_int_field(&ok, 0, HprofType::Long), Some(42));
    }
    use crate::collections::builtin_coll_descs;
    use crate::pass1::ClassInfo;

    fn strid(map: &mut HashMap<u64, String>, id: u64, name: &str) {
        map.insert(id, name.to_string());
    }

    /// Build a minimal class_map + strings for HashMap/ArrayList and a subclass
    /// of ArrayList, so offset resolution can be tested hermetically.
    fn fixture() -> (HashMap<u64, ClassInfo>, HashMap<u64, String>) {
        let mut strings: HashMap<u64, String> = HashMap::new();
        // string ids
        strid(&mut strings, 1, "java/util/HashMap");
        strid(&mut strings, 2, "java/util/ArrayList");
        strid(&mut strings, 3, "size");
        strid(&mut strings, 4, "table");
        strid(&mut strings, 5, "elementData");
        strid(&mut strings, 6, "MyList"); // subclass of ArrayList
        strid(&mut strings, 7, "extra");
        strid(&mut strings, 8, "java/lang/Object");

        let mut class_map: HashMap<u64, ClassInfo> = HashMap::new();
        // java/lang/Object @ 0x10 (root; super_id 0, no fields)
        class_map.insert(
            0x10,
            ClassInfo {
                name_id: 8,
                super_id: 0,
                ..Default::default()
            },
        );
        // java/util/HashMap @ 0x20: fields size(Int), table(Object).
        class_map.insert(
            0x20,
            ClassInfo {
                name_id: 1,
                super_id: 0x10,
                fields: vec![(3, HprofType::Int), (4, HprofType::Object)],
                ..Default::default()
            },
        );
        // java/util/ArrayList @ 0x30: fields size(Int), elementData(Object).
        class_map.insert(
            0x30,
            ClassInfo {
                name_id: 2,
                super_id: 0x10,
                fields: vec![(3, HprofType::Int), (5, HprofType::Object)],
                ..Default::default()
            },
        );
        // MyList @ 0x40 extends ArrayList: adds extra(Int) declared child-first.
        class_map.insert(
            0x40,
            ClassInfo {
                name_id: 6,
                super_id: 0x30,
                fields: vec![(7, HprofType::Int)],
                ..Default::default()
            },
        );
        (class_map, strings)
    }

    #[test]
    fn resolves_hashmap_offsets() {
        let (class_map, strings) = fixture();
        let descs = builtin_coll_descs();
        let role = classify(0x20, &class_map, &strings, 8, &descs);
        match role {
            ClassRole::Collection {
                size_off,
                array_off,
                desc_idx,
                ..
            } => {
                assert_eq!(descs[desc_idx].class_name, "java/util/HashMap");
                // size Int at offset 0; table Object at offset 4.
                assert_eq!(size_off, Some((0, HprofType::Int)));
                assert_eq!(array_off, Some((4, HprofType::Object)));
            }
            _ => panic!("HashMap should classify as Collection"),
        }
    }

    #[test]
    fn resolves_arraylist_offsets() {
        let (class_map, strings) = fixture();
        let descs = builtin_coll_descs();
        let role = classify(0x30, &class_map, &strings, 8, &descs);
        match role {
            ClassRole::Collection {
                size_off,
                array_off,
                desc_idx,
                ..
            } => {
                assert_eq!(descs[desc_idx].class_name, "java/util/ArrayList");
                assert_eq!(size_off, Some((0, HprofType::Int)));
                assert_eq!(array_off, Some((4, HprofType::Object)));
            }
            _ => panic!("ArrayList should classify as Collection"),
        }
    }

    #[test]
    fn subclass_resolves_via_super_chain() {
        let (class_map, strings) = fixture();
        let descs = builtin_coll_descs();
        // MyList (0x40) is not itself in descs, but its super ArrayList is.
        let role = classify(0x40, &class_map, &strings, 8, &descs);
        match role {
            ClassRole::Collection {
                size_off,
                array_off,
                desc_idx,
                ..
            } => {
                assert_eq!(descs[desc_idx].class_name, "java/util/ArrayList");
                assert_eq!(descs[desc_idx].kind, CollKind::List);
                // MyList lays out its own `extra`(Int, off 0) first, then the
                // inherited ArrayList fields: size(Int) at 4, elementData at 8.
                assert_eq!(size_off, Some((4, HprofType::Int)));
                assert_eq!(array_off, Some((8, HprofType::Object)));
            }
            _ => panic!("MyList should classify as Collection via ArrayList"),
        }
    }

    #[test]
    fn bucket_quantization() {
        // 0/10 → ratio 0 → bucket 0.
        assert_eq!(ratio_bucket_index(0, 10), 0);
        // 5/10 → 5000 bp → band (4000,5000] → bucket 4.
        assert_eq!(ratio_bucket_index(5, 10), 4);
        // 10/10 → 10000 bp → last bucket.
        assert_eq!(ratio_bucket_index(10, 10), RATIO_BOUNDS.len() - 1);
        // 1/10 → 1000 bp → band (0,1000] → bucket 0.
        assert_eq!(ratio_bucket_index(1, 10), 0);
        // 1.5/10 → 1500 bp → band (1000,2000] → bucket 1.
        assert_eq!(ratio_bucket_index(3, 20), 1);
        // capacity 0 → bucket 0 (defensive).
        assert_eq!(ratio_bucket_index(5, 0), 0);
        // >100% clamps to last bucket.
        assert_eq!(ratio_bucket_index(15, 10), RATIO_BOUNDS.len() - 1);
    }

    #[test]
    fn size_hist_upper_bounds() {
        assert_eq!(size_hist_upper(0), 1);
        assert_eq!(size_hist_upper(1), 1);
        assert_eq!(size_hist_upper(2), 2);
        assert_eq!(size_hist_upper(3), 4);
        assert_eq!(size_hist_upper(8), 8);
        assert_eq!(size_hist_upper(9), 16);
    }

    #[test]
    fn new_descriptors_match_by_name() {
        // builtin_coll_descs() carries the Eclipse/Trove rows with the expected kinds.
        let descs = builtin_coll_descs();
        for (name, kind) in [
            (
                "org/eclipse/collections/impl/list/mutable/FastList",
                CollKind::List,
            ),
            (
                "org/eclipse/collections/impl/map/mutable/UnifiedMap",
                CollKind::Map,
            ),
            (
                "org/eclipse/collections/impl/set/mutable/UnifiedSet",
                CollKind::Set,
            ),
            ("gnu/trove/map/hash/THashMap", CollKind::Map),
            ("gnu/trove/set/hash/THashSet", CollKind::Set),
            ("gnu/trove/map/hash/TIntObjectHashMap", CollKind::Map),
        ] {
            let idx = descs
                .iter()
                .position(|d| d.class_name == name)
                .unwrap_or_else(|| panic!("{name} missing from builtin_coll_descs()"));
            assert_eq!(descs[idx].kind, kind, "{name} kind");
        }
    }

    #[test]
    fn top_array_heap_keeps_largest_by_shallow() {
        let mut acc = TopArrayAcc::default();
        // Feed more than TOP_ARRAYS_N candidates with increasing shallow; the
        // heap must retain only the TOP_ARRAYS_N largest.
        for i in 0..(TOP_ARRAYS_N as u32 + 5) {
            acc.add(i, 0, i as u64, (i as u64) * 100, u64::MAX);
        }
        assert_eq!(acc.heap.len(), TOP_ARRAYS_N);
        // The retained candidates are the TOP_ARRAYS_N largest shallows.
        let mut shallows: Vec<u64> = acc.heap.iter().map(|r| r.0.shallow).collect();
        shallows.sort_unstable();
        let smallest_kept = shallows[0];
        // Anything with shallow < smallest_kept was evicted; the top N are 5..=14.
        assert_eq!(smallest_kept, 5 * 100);
        // by_class aggregated ALL candidates (not just the kept ones).
        let (objects, _) = acc.by_class[&0];
        assert_eq!(objects, TOP_ARRAYS_N as u64 + 5);
    }

    /// Resolve field name_id → name via the fixture strings for readable asserts.
    fn resolve_layout(
        class_id: u64,
        class_map: &HashMap<u64, ClassInfo>,
        strings: &HashMap<u64, String>,
    ) -> Vec<(String, u32)> {
        enumerate_object_fields(class_id, class_map, 8)
            .into_iter()
            .map(|(name_id, off)| (strings.get(&name_id).cloned().unwrap_or_default(), off))
            .collect()
    }

    #[test]
    fn enumerate_object_fields_hashmap() {
        let (class_map, strings) = fixture();
        // HashMap@0x20: size(Int)@0, table(Object)@4 → only the Object field.
        let layout = resolve_layout(0x20, &class_map, &strings);
        assert_eq!(layout, vec![("table".to_string(), 4)]);
    }

    #[test]
    fn enumerate_object_fields_subclass_super_chain() {
        let (class_map, strings) = fixture();
        // MyList@0x40 extends ArrayList: own extra(Int)@0, then inherited
        // size(Int)@4, elementData(Object)@8. Only elementData is an Object field.
        let layout = resolve_layout(0x40, &class_map, &strings);
        assert_eq!(layout, vec![("elementData".to_string(), 8)]);
    }

    #[test]
    fn join_matches_edge_to_container() {
        // One container at address 0x1000 (dense idx 7, kind 1, "java.util.X",
        // 42 elements) and two edges: one hits it, one points elsewhere.
        let holder_class_names = vec!["com.example.Holder".to_string()];
        let field_names = vec!["items".to_string()];
        let edges = vec![
            HolderEdge {
                pointee: 0x1000,
                holder_class_key: 0,
                field_key: 0,
            },
            HolderEdge {
                pointee: 0x2000, // no matching container
                holder_class_key: 0,
                field_key: 0,
            },
        ];
        let mut container_records: HashMap<u64, ContainerRecord> = HashMap::new();
        container_records.insert(
            0x1000,
            ContainerRecord {
                container_idx: 7,
                elements: 42,
                kind: 1, // round-trip value only; 1 now denotes Map
                container_class: "java.util.X".to_string(),
                capacity: 64,
            },
        );
        let out = join_attribution(
            &edges,
            &container_records,
            &holder_class_names,
            &field_names,
        );
        assert_eq!(out.len(), 1);
        let row = &out[0];
        assert_eq!(row.container_idx, 7);
        assert_eq!(row.holder_class, "com.example.Holder");
        assert_eq!(row.field, "items");
        assert_eq!(row.container_kind, 1);
        assert_eq!(row.container_class, "java.util.X");
        assert_eq!(row.elements, 42);
        assert_eq!(row.capacity, 64);
    }

    #[test]
    fn decode_prim_value_char_is_unsigned() {
        // Java `char` is unsigned 16-bit: a high-code-point fill like '￿'
        // must decode to 65535, not -1. `short` stays signed.
        let char_code = 5u8; // HprofType::Char
        let short_code = 9u8; // HprofType::Short
        assert_eq!(decode_prim_value(char_code, &[0xFF, 0xFF]), 65535);
        assert_eq!(decode_prim_value(char_code, &[0x80, 0x00]), 32768);
        assert_eq!(decode_prim_value(char_code, &[0x00, 0x41]), 65); // 'A'
        // Short with the same high-bit bytes is negative.
        assert_eq!(decode_prim_value(short_code, &[0xFF, 0xFF]), -1);
    }

    // ── I5: singleton-sentinel exclusion from the empty-collection tally ────

    #[test]
    fn singleton_sentinel_names_recognized() {
        for name in [
            "scala/collection/immutable/Nil$",
            "kotlin/collections/EmptyList",
            "kotlin/collections/EmptySet",
            "kotlin/collections/EmptyMap",
            "java/util/Collections$EmptyList",
            "java/util/Collections$EmptySet",
            "java/util/Collections$EmptyMap",
            "java/util/Collections$EmptyNavigableSet",
            "java/util/ImmutableCollections$EmptyImmutableList",
            "java/util/ImmutableCollections$ListN",
            "com/google/common/collect/EmptyImmutableList",
        ] {
            assert!(is_singleton_sentinel_name(name), "should match: {name}");
        }
        for name in [
            "java/util/ArrayList",
            "scala/collection/immutable/Vector",
            "java/util/Collections$UnmodifiableList",
            "java/util/ImmutableCollections$SubList",
        ] {
            assert!(
                !is_singleton_sentinel_name(name),
                "should NOT match: {name}"
            );
        }
    }

    #[test]
    fn size_hist_acc_splits_sentinel_empties() {
        let mut acc = SizeHistAcc::default();
        // Two app-empty collections, three JDK sentinel empties, one populated.
        acc.add(0, 80, false);
        acc.add(0, 80, false);
        acc.add(0, 64, true);
        acc.add(0, 64, true);
        acc.add(0, 64, true);
        acc.add(3, 120, false);
        let cbs = acc.into_by_size();
        assert_eq!(cbs.tracked, 6);
        assert_eq!(cbs.empty_count, 2, "sentinels must not inflate empty_count");
        assert_eq!(cbs.singleton_sentinels, 3);
        // Only the populated collection lands in a bucket.
        assert_eq!(cbs.buckets.len(), 1);
        assert_eq!(cbs.buckets[0].objects, 1);
    }

    #[test]
    fn coll_sizes_sort_keeps_the_last_record_per_object() {
        // Record order: object 7 recorded twice (the later record wins, as an
        // overwrite did in the dense layout), objects out of index order.
        let mut v = vec![(7, 1), (2, 5), (7, 9), (0, 3), (2, 6)];
        sort_coll_sizes(&mut v);
        assert_eq!(v, vec![(0, 3), (2, 6), (7, 9)]);
        let look = |i| crate::pass2::coll_size_of(&v, i);
        assert_eq!(look(0), Some(3));
        assert_eq!(look(2), Some(6));
        assert_eq!(look(7), Some(9));
        assert_eq!(look(1), None, "not a collection");
        assert_eq!(look(u32::MAX), None);
        // Already sorted input is left untouched.
        let mut w = vec![(1, 1), (4, 2)];
        sort_coll_sizes(&mut w);
        assert_eq!(w, vec![(1, 1), (4, 2)]);
        assert_eq!(crate::pass2::coll_size_of(&[], 0), None);
    }
}
