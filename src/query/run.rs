//! Live `ClassResolver` over pass2's in-memory class metadata, plus a driver
//! that fans each per-object callback out to the active SingleScan executors.
//! Built and driven inside `Pass2::build` during the 2a heap scan.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::id_map::IdMap;
use crate::pass1::ClassInfo;
use crate::query::ObjectVisitor;
use crate::query::ast::{Predicate, Query};
use crate::query::execute::{ClassResolver, SingleScanExecutor, canonical_distinct_key_pub};
use crate::query::model::{QueryResult, QueryValue};
use crate::query::plan::QueryPlan;
use crate::types::HprofType;

/// Resolves a class-object address (`class_id`) to its dotted class name and,
/// for named fields, to the `(offset, type)` within an INSTANCE_DUMP blob. Also
/// serves per-object `@objectAddress` (via `id_map`) and `@usedHeapSize` (via
/// the dense `shallow` size array). Borrows pass2's live tables immutably for
/// the scan's lifetime.
#[allow(clippy::type_complexity)]
pub struct LiveResolver<'a> {
    class_map: &'a HashMap<u64, ClassInfo>,
    strings: &'a HashMap<u64, String>,
    id_size: usize,
    names: HashMap<u64, String>,
    id_map: &'a IdMap,
    shallow: &'a [u32],
    field_cache: RefCell<HashMap<(u64, String), Option<(u32, HprofType)>>>,
}

impl<'a> LiveResolver<'a> {
    pub fn new(
        class_map: &'a HashMap<u64, ClassInfo>,
        strings: &'a HashMap<u64, String>,
        id_size: usize,
        id_map: &'a IdMap,
        shallow: &'a [u32],
    ) -> Self {
        let mut names = HashMap::with_capacity(class_map.len());
        for (&addr, ci) in class_map {
            if let Some(raw) = strings.get(&ci.name_id) {
                names.insert(addr, raw.replace('/', "."));
            }
        }
        Self {
            class_map,
            strings,
            id_size,
            names,
            id_map,
            shallow,
            field_cache: RefCell::new(HashMap::new()),
        }
    }

    /// Walk the super-chain from `class_id`, returning the SLASH-form name of the
    /// first class that declares a field named `name` (so `field_offset`'s
    /// `owner_class` filter selects the right declaring class, not a shadowing
    /// subclass field of the same simple name).
    fn owner_of(&self, class_id: u64, name: &str) -> Option<String> {
        let mut cur = class_id;
        loop {
            let ci = self.class_map.get(&cur)?;
            for &(fname_id, _t) in &ci.fields {
                if self.strings.get(&fname_id).map(String::as_str) == Some(name) {
                    return self.strings.get(&ci.name_id).cloned();
                }
            }
            if ci.super_id == 0 {
                return None;
            }
            cur = ci.super_id;
        }
    }
}

impl<'a> ClassResolver for LiveResolver<'a> {
    fn class_name(&self, class_id: u64) -> Option<&str> {
        self.names.get(&class_id).map(String::as_str)
    }

    /// `FROM INSTANCEOF C` / `WHERE x INSTANCEOF C`: match the object's class AND
    /// every superclass. Walk the `super_id` chain from `class_id` (mirroring
    /// `owner_of`), testing each class's dot-form name against `spec`. Returns
    /// true on the first match; false once the chain terminates (`super_id == 0`)
    /// or a link is missing. `spec.instanceof` is ignored here — this method is
    /// only reached WHEN instanceof is requested, and it always walks the chain.
    fn is_instance_of(
        &self,
        class_id: u64,
        spec: &crate::query::ast::ClassSpec,
        from_regex: Option<&regex::Regex>,
    ) -> bool {
        let mut cur = class_id;
        loop {
            if let Some(name) = self.names.get(&cur) {
                if crate::query::execute::class_name_matches_spec(name, spec, from_regex) {
                    return true;
                }
            }
            match self.class_map.get(&cur) {
                Some(ci) if ci.super_id != 0 => cur = ci.super_id,
                _ => return false,
            }
        }
    }

    fn field(&self, class_id: u64, name: &str) -> Option<(u32, HprofType)> {
        let key = (class_id, name.to_string());
        if let Some(cached) = self.field_cache.borrow().get(&key) {
            return *cached;
        }
        let resolved = self.owner_of(class_id, name).and_then(|owner_slash| {
            crate::pass2::sizing::field_offset(
                class_id,
                name,
                &owner_slash,
                self.class_map,
                self.strings,
                self.id_size,
            )
        });
        self.field_cache.borrow_mut().insert(key, resolved);
        resolved
    }

    fn addr_of(&self, src_idx: usize) -> Option<u64> {
        (src_idx < self.id_map.len()).then(|| self.id_map.addr_at(src_idx))
    }

    fn shallow_of(&self, src_idx: usize) -> Option<u32> {
        self.shallow.get(src_idx).copied()
    }

    fn index_of_addr(&self, addr: u64) -> Option<usize> {
        self.id_map.index_of(addr)
    }

    fn ref_width(&self) -> usize {
        self.id_size
    }
}

impl<'a> crate::query::plan::FieldSchema for LiveResolver<'a> {
    fn class_field_names(&self, exact_class_name: &str) -> Option<Vec<String>> {
        // `names` is dot-form; the FROM class as written may be dot- or
        // slash-form, so normalize both to dots before matching.
        let want = exact_class_name.replace('/', ".");
        let (&class_id, _) = self.names.iter().find(|(_, n)| **n == want)?;

        let mut fields = Vec::new();
        let mut cur = class_id;
        while let Some(ci) = self.class_map.get(&cur) {
            for &(fname_id, _t) in &ci.fields {
                if let Some(name) = self.strings.get(&fname_id) {
                    if !fields.iter().any(|f| f == name) {
                        fields.push(name.clone());
                    }
                }
            }
            if ci.super_id == 0 {
                break;
            }
            cur = ci.super_id;
        }
        Some(fields)
    }
}

/// Fans each `visit_instance` out to every active SingleScan executor. Each
/// executor is tagged with its `slot` (the original index in the caller's query
/// list) so `finish_state` can reassemble results in input order and route
/// cross-phase (carry) executors to the late stage.
pub struct ScanDriver<'q, R: ClassResolver> {
    execs: Vec<SingleScanExecutor<'q, R>>,
    slots: Vec<usize>,
    /// Armed only when at least one exec's plan has `needs.ref_walk`. Holds the
    /// interned hop-field table + the resolver used to decode ref fields from
    /// each instance blob. `None` on non-RefWalk runs → zero capture cost.
    refwalk: Option<RefWalkState<'q, R>>,
    /// Armed only when at least one exec's plan has `needs.string_values`.
    /// Captures `dense_idx → (arr_addr, coder)` during the scan; resolved to
    /// `String` values post-scan via a single `scan_prim_arrays` pass.
    /// `None` on non-toString runs → zero capture cost.
    string_capture: Option<StringCaptureState<'q, R>>,
    /// When true, each row-mode executor is armed to capture its per-row source
    /// dense index (for GC-reachability pruning). Set ONLY on `--reachable-only`
    /// runs; false everywhere else so the sidecar is never allocated and behavior
    /// stays byte/RSS-identical.
    capture_src: bool,
}

/// Sidecar edge-capture state for RefWalk queries (see `refwalk.rs`).
struct RefWalkState<'q, R: ClassResolver> {
    edges: crate::query::refwalk::RefWalkEdges,
    /// Interned hop field names; `field_id` is the index into this table.
    field_names: Vec<String>,
    /// Tail (projected) field names captured per resolved-target object.
    tail_names: Vec<String>,
    /// `dense_idx -> tail field value`, decoded at scan time (blob is gone in
    /// the late window). Keyed by the object that OWNS the tail field.
    tails: crate::query::refwalk::RefWalkTails,
    /// Armed when a RefPath tail is `@length` (e.g. `s.value.@length`). The late
    /// window can't derive an array's element count from its dense index alone,
    /// so each visited array's length is captured into `tails` keyed by the
    /// array's own dense index. Left `false` (no capture) otherwise so
    /// non-Length runs stay byte/RSS-identical.
    needs_length_tail: bool,
    /// Armed when a RefPath tail is `@objectAddress` (e.g. `e.getKey()` lowered to
    /// `RefPath{hops:["key"], tail:ObjectAddress}`). The dense→address table is
    /// compressed away before the late window (`IdMap::new(&[])`), so each visited
    /// object's OWN address is captured into `tails` keyed by its own dense index;
    /// the walk resolves to that index and the late window reads the address back.
    /// Left `false` (no capture) otherwise so non-address runs stay
    /// byte/RSS-identical.
    needs_address_tail: bool,
    /// Armed when any FROM ENTRIES query is present. The expansion in the late
    /// window needs array→element edges in the refwalk CSR to iterate collection
    /// backing arrays; without them expand_list_array returns no rows. Triggers
    /// visit_arrays so pass2 calls visit_object_array_elements.
    needs_array_elements: bool,
    resolver: &'q R,
    /// `Some` when edge capture is SCOPED (see [`ScopePlan`]); `None` keeps the
    /// legacy capture of every hop field from every instance.
    scope: Option<ScopePlan>,
    /// Memo for scoped capture: class id -> field ids to capture from its instances
    /// at level 0, plus the later-level `(blob offset, field id)` slots to record
    /// inline (see [`InlineLater`]).
    #[allow(clippy::type_complexity)]
    class_fids: HashMap<u64, (Vec<u32>, Vec<(usize, u32)>)>,
    /// Later-level edges captured during the main scan (no re-scan), when cheap.
    inline: Option<InlineLater>,
    /// Scoped capture: dense indices reached by the level-0 edges (the next
    /// level's sources).
    frontier: Bitset,
    /// Every interned field id, for the unscoped path.
    all_fids: Vec<u32>,
}

/// Max later-level edges recorded inline during the main scan before giving up
/// and re-scanning per level (a field name shared by millions of objects).
const INLINE_LATER_BUDGET: usize = 4_000_000;

/// Later hop levels (`x.a.b.c`: `b`, `c`) captured during the SAME scan as level
/// 0, restricted to the classes that declare those fields, instead of one extra
/// full dump read per level. Afterwards `extend_scoped_refwalk` keeps only the
/// edges whose source the previous level reached, so the edge table is identical
/// to what the per-level scans produce. Gives up (re-scan, same result) when more
/// than [`INLINE_LATER_BUDGET`] edges would be recorded.
struct InlineLater {
    /// Union of the field ids read at levels >= 1.
    fids: Vec<u32>,
    /// `(src_dense, field_id, dst_dense)` of every captured edge.
    raw: Vec<(u32, u32, u32)>,
    overflowed: bool,
    /// `java.lang.String.value` is served from the toString capture (every String
    /// is already recorded there), not recorded as one edge per String.
    string_value_fid: Option<u32>,
}

/// Which fields scoped capture records, and from which objects. A query's path
/// `x.a.b.c` reads `a` from the FROM object, `b` from what `a` reached, and `c`
/// from what `b` reached. Capturing by field NAME from every instance floods the
/// edge table on a real dump (hundreds of millions of `HashMap$Node.key/value`),
/// so instead: level 0 only from instances of the owning query's FROM class, and
/// each later level from a second scan restricted to the objects the previous
/// level reached.
struct ScopePlan {
    /// Per participating executor: (index into `execs`, field ids read at level 0).
    level0: Vec<(usize, Vec<u32>)>,
    /// `later[k - 1]` = field ids read at level `k >= 1`, unioned over executors.
    later: Vec<Vec<u32>>,
}

/// Growable bitset over dense object indices.
#[derive(Default)]
pub(crate) struct Bitset(Vec<u64>);

impl Bitset {
    pub(crate) fn set(&mut self, i: u32) {
        let w = (i >> 6) as usize;
        if w >= self.0.len() {
            self.0.resize(w + 1, 0);
        }
        self.0[w] |= 1u64 << (i & 63);
    }
    pub(crate) fn get(&self, i: u32) -> bool {
        self.0
            .get((i >> 6) as usize)
            .is_some_and(|w| w & (1u64 << (i & 63)) != 0)
    }
    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }
    fn count(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }
}

/// Sidecar capture state for toString(s) queries. Armed only when at least one
/// query has `needs.string_values`. Captures (dense_idx → (arr_addr, coder))
/// during the scan so a post-scan array decode pass can resolve the text values.
struct StringCaptureState<'q, R: ClassResolver> {
    capture: crate::query::stringvals::StringCapture,
    /// Memoized per-class String field offsets: class_id → Option<(value_off, coder_off)>.
    /// `None` means "not a String class or field not found".
    off_cache: HashMap<u64, Option<(usize, Option<usize>)>>,
    resolver: &'q R,
}

impl<'q, R: ClassResolver> ScanDriver<'q, R> {
    /// Construct a driver from `(slot, executor)` pairs. `slot` is the query's
    /// index in the caller's list. Arms RefWalk edge capture iff any executor's
    /// plan requests it. Arms string-values capture iff any executor's plan
    /// requests toString(s).
    pub fn new(entries: Vec<(usize, SingleScanExecutor<'q, R>)>) -> Self {
        let mut execs = Vec::with_capacity(entries.len());
        let mut slots = Vec::with_capacity(entries.len());
        for (slot, ex) in entries {
            slots.push(slot);
            execs.push(ex);
        }
        let refwalk = Self::arm_refwalk(&execs);
        let string_capture = Self::arm_string_capture(&execs);
        Self {
            execs,
            slots,
            refwalk,
            string_capture,
            capture_src: false,
        }
    }

    /// Enable per-row source-index capture (for `--reachable-only` pruning).
    /// Chainable after `new`. Arms each executor's sidecar NOW — before the scan
    /// runs — so the per-row source index is captured during `visit_instance` /
    /// `visit_array` (arming only takes effect on row-mode executors; carry /
    /// aggregate executors ignore it). When `capture` is false (the default),
    /// nothing is armed and every run stays byte/RSS-identical.
    /// Arm the reachable-only re-aggregation log of aggregate executors (GROUP
    /// BY, field-argument aggregates). Only the full scan pipeline resolves
    /// reachability afterwards (`prune_cross_phase_reachable`), so only it asks.
    pub fn with_group_log(mut self, capture: bool) -> Self {
        if capture {
            for ex in &mut self.execs {
                ex.arm_group_log();
            }
        }
        self
    }

    pub fn with_src_capture(mut self, capture: bool) -> Self {
        self.capture_src = capture;
        if capture {
            for ex in &mut self.execs {
                ex.arm_row_capture();
            }
        }
        self
    }

    /// True when every executor has reached its `scan_limit` and no further
    /// visits can produce new rows. When `true`, the outer scan loop can break
    /// early rather than visiting every remaining object. Safe to call after
    /// each `visit_instance`/`visit_array` call.
    pub fn is_done(&self) -> bool {
        !self.execs.is_empty() && self.execs.iter().all(|e| e.scan_satisfied())
    }

    /// Build the string-capture sidecar if any exec has `needs.string_values`.
    /// Returns `None` when no toString(s) query is present.
    fn arm_string_capture(
        execs: &[SingleScanExecutor<'q, R>],
    ) -> Option<StringCaptureState<'q, R>> {
        let needs_any = execs.iter().any(|e| e.plan().needs.string_values);
        if !needs_any {
            return None;
        }
        let resolver = execs.first().map(|e| e.resolver())?;
        Some(StringCaptureState {
            capture: crate::query::stringvals::StringCapture::new(
                crate::query::stringvals::string_values_cap(),
            ),
            off_cache: HashMap::new(),
            resolver,
        })
    }

    /// Decide whether edge capture can be scoped, and to what. Scoping needs every
    /// RefWalk query to read plain `x.a.b` paths from a class-pattern FROM; the
    /// collection/array machinery (`FROM ENTRIES`, `@fillRatio`, array elements)
    /// and FROM-subquery / `FROM OBJECTS` sources keep the legacy capture.
    fn plan_scope(
        execs: &[SingleScanExecutor<'q, R>],
        field_names: &[String],
        needs_array_elements: bool,
    ) -> Option<ScopePlan> {
        // Escape hatch for debugging / A-B comparison against the legacy capture.
        if needs_array_elements || std::env::var_os("HPROF_UNSCOPED_REFWALK").is_some() {
            return None;
        }
        let mut level0 = Vec::new();
        let mut later: Vec<Vec<u32>> = Vec::new();
        for (i, ex) in execs.iter().enumerate() {
            if !ex.plan().needs.ref_walk {
                continue;
            }
            let from = &ex.query().from;
            if from.class_spec().is_none()
                || from.as_subquery().is_some()
                || matches!(from, crate::query::ast::FromSource::Entries { .. })
            {
                return None;
            }
            let mut l0: Vec<u32> = Vec::new();
            for (lvl, name) in crate::query::refwalk::refwalk_field_levels(ex.query()) {
                let fid = field_names.iter().position(|n| *n == name)? as u32;
                if lvl == 0 {
                    if !l0.contains(&fid) {
                        l0.push(fid);
                    }
                } else {
                    if later.len() < lvl {
                        later.resize(lvl, Vec::new());
                    }
                    if !later[lvl - 1].contains(&fid) {
                        later[lvl - 1].push(fid);
                    }
                }
            }
            level0.push((i, l0));
        }
        if level0.is_empty() {
            return None;
        }
        Some(ScopePlan { level0, later })
    }

    /// Scoped capture, levels >= 1: one dump read per extra hop level. Each reads
    /// every instance, but records edges only from the objects the previous
    /// level reached, so the edge table stays proportional to the queried paths.
    /// A no-op for unscoped runs and for single-hop queries.
    pub(crate) fn extend_scoped_refwalk<O>(
        &mut self,
        open: O,
        id_size: u8,
        seek: Option<&crate::pass2::seekread::SeekCtx>,
    ) -> std::io::Result<()>
    where
        O: Fn() -> std::io::Result<crate::reader::HprofReader>,
    {
        let Some(state) = self.refwalk.as_mut() else {
            return Ok(());
        };
        let Some(scope) = state.scope.as_ref() else {
            return Ok(());
        };
        let later = scope.later.clone();
        let width = state.resolver.ref_width();
        let mut frontier = std::mem::take(&mut state.frontier);
        // Later levels already captured during the main scan: derive them in
        // memory, no further dump read.
        if let Some(inl) = state.inline.take() {
            let strings = self.string_capture.as_ref().map(|s| &s.capture);
            let servable = !inl.overflowed
                && inl
                    .string_value_fid
                    .is_none_or(|_| strings.is_some_and(|c| !c.truncated));
            if servable {
                for ids in &later {
                    if ids.is_empty() || frontier.is_empty() {
                        break;
                    }
                    let mut next = Bitset::default();
                    for &(src, fid, dst) in &inl.raw {
                        if frontier.get(src) && ids.contains(&fid) {
                            state.edges.push(src, fid, dst);
                            next.set(dst);
                        }
                    }
                    if let (Some(vf), Some(c)) = (inl.string_value_fid, strings) {
                        if ids.contains(&vf) {
                            for (sidx, arr) in c.entries() {
                                if !frontier.get(sidx) {
                                    continue;
                                }
                                if let Some(dst) = state.resolver.index_of_addr(arr) {
                                    state.edges.push(sidx, vf, dst as u32);
                                    next.set(dst as u32);
                                }
                            }
                        }
                    }
                    frontier = next;
                }
                state.edges.dedup_field_edges();
                return Ok(());
            }
        }
        for ids in &later {
            if ids.is_empty() || frontier.is_empty() {
                break;
            }
            let mut next = Bitset::default();
            let mut memo: HashMap<u64, Vec<(usize, u32)>> = HashMap::new();
            let resolver = state.resolver;
            let names = &state.field_names;
            // One object's edges for this level: shared by the seek and scan paths.
            let mut visit = |src: usize,
                             class_id: u64,
                             blob: &[u8],
                             out: &mut Vec<(u32, u32, u32)>,
                             next: &mut Bitset| {
                let plan = memo.entry(class_id).or_insert_with(|| {
                    ids.iter()
                        .filter_map(|&fid| {
                            let (off, ty) = resolver.field(class_id, &names[fid as usize])?;
                            (ty == HprofType::Object).then_some((off as usize, fid))
                        })
                        .collect()
                });
                for &(off, fid) in plan.iter() {
                    if off + width > blob.len() {
                        continue;
                    }
                    let addr = blob[off..off + width]
                        .iter()
                        .fold(0u64, |a, &b| (a << 8) | b as u64);
                    if addr == 0 {
                        continue;
                    }
                    if let Some(dst) = resolver.index_of_addr(addr) {
                        out.push((src as u32, fid, dst as u32));
                        next.set(dst as u32);
                    }
                }
            };
            // Few frontier objects and offsets available: read just those records.
            let mut done = false;
            if let Some(sk) = seek {
                let count = frontier.count();
                if count <= crate::pass2::seekread::SEEK_MAX_OBJECTS {
                    if let Some(offs) = sk.offsets_of(&|i| frontier.get(i)) {
                        let mut out: Vec<(u32, u32, u32)> = Vec::new();
                        let mut seek_next = Bitset::default();
                        let mut consistent = true;
                        let ok = sk
                            .instances(&offs, |dense, addr, class_id, blob| {
                                // Offsets from another dump would land here.
                                if resolver.index_of_addr(addr) == Some(dense as usize) {
                                    visit(dense as usize, class_id, blob, &mut out, &mut seek_next);
                                } else {
                                    consistent = false;
                                }
                            })
                            .is_ok();
                        if ok && consistent {
                            for (s, f, d) in out {
                                state.edges.push(s, f, d);
                            }
                            next = seek_next;
                            done = true;
                        }
                    }
                }
            }
            if !done {
                let edges = &mut state.edges;
                let mut out: Vec<(u32, u32, u32)> = Vec::new();
                crate::pass2::scan_all_instances(&open, id_size, |obj_addr, class_id, blob| {
                    let Some(src) = resolver.index_of_addr(obj_addr) else {
                        return;
                    };
                    if !frontier.get(src as u32) {
                        return;
                    }
                    out.clear();
                    visit(src, class_id, blob, &mut out, &mut next);
                    for &(s, f, d) in &out {
                        edges.push(s, f, d);
                    }
                })?;
            }
            frontier = next;
        }
        // Level-0 edges may be recorded again by a later level's scan.
        state.edges.dedup_field_edges();
        Ok(())
    }

    /// Build the RefWalk sidecar if any exec needs it: intern the union of hop
    /// field names across all RefWalk queries, and grab a resolver reference for
    /// blob decoding. Returns `None` (no capture) when no query walks references.
    fn arm_refwalk(execs: &[SingleScanExecutor<'q, R>]) -> Option<RefWalkState<'q, R>> {
        let mut per_query_hops: Vec<Vec<String>> = Vec::new();
        let mut per_query_tails: Vec<Vec<String>> = Vec::new();
        let mut needs_length_tail = false;
        let mut needs_address_tail = false;
        let mut needs_array_elements = false;
        for ex in execs {
            if ex.plan().needs.ref_walk {
                per_query_hops.push(crate::query::refwalk::refwalk_field_names(ex.query()));
                per_query_tails.push(crate::query::refwalk::refwalk_tail_field_names(ex.query()));
                needs_length_tail |= crate::query::refwalk::refwalk_has_length_tail(ex.query());
                needs_address_tail |= crate::query::refwalk::refwalk_has_address_tail(ex.query());
                if let crate::query::ast::FromSource::Entries { class } = &ex.query().from {
                    needs_array_elements = true;
                    // The late EntriesExpand phase looks up backing-array fields
                    // (e.g. "elementData") via fwd_edge_by_name, which requires
                    // those names to be interned in the refwalk CSR's field_names
                    // table. Collect them from the built-in collection descriptors
                    // so capture_refwalk records those edges during the instance scan.
                    let slash = class.replace('.', "/");
                    let coll_descs = crate::collections::builtin_coll_descs();
                    if let Some(di) = crate::collections::find_desc_by_name(&slash, &coll_descs) {
                        let mut extra: Vec<String> = Vec::new();
                        if let Some((ref f, _)) = coll_descs[di].array_field {
                            if !extra.iter().any(|x| x == f) {
                                extra.push(f.clone());
                            }
                        }
                        if let Some((ref f, _)) = coll_descs[di].nested_map_field {
                            if !extra.iter().any(|x| x == f) {
                                extra.push(f.clone());
                            }
                        }
                        if !extra.is_empty() {
                            per_query_hops.push(extra);
                        }
                    }
                }
                if ex.plan().needs.fill_ratio {
                    // `@fillRatio` resolves a collection's backing array via
                    // compute_fill_ratio (ctx.field_id) and counts non-null array
                    // slots, which requires BOTH the backing-array field edge AND
                    // the array→element edges. Intern the backing-array / nested-map
                    // field names of EVERY built-in collection descriptor so the
                    // field edge is captured, and flag array-element capture so the
                    // fill count can be derived.
                    needs_array_elements = true;
                    let coll_descs = crate::collections::builtin_coll_descs();
                    let mut extra: Vec<String> = Vec::new();
                    for d in &coll_descs {
                        if let Some((ref f, _)) = d.array_field {
                            if !extra.iter().any(|x| x == f) {
                                extra.push(f.clone());
                            }
                        }
                        if let Some((ref f, _)) = d.nested_map_field {
                            if !extra.iter().any(|x| x == f) {
                                extra.push(f.clone());
                            }
                        }
                    }
                    if !extra.is_empty() {
                        per_query_hops.push(extra);
                    }
                }
            }
        }
        if per_query_hops.is_empty() && !needs_array_elements {
            return None;
        }
        let field_names = crate::query::refwalk::intern_hop_fields(&per_query_hops);
        let tail_names = crate::query::refwalk::intern_hop_fields(&per_query_tails);
        let resolver = execs.first().map(|e| e.resolver())?;
        let all_fids: Vec<u32> = (0..field_names.len() as u32).collect();
        let scope = Self::plan_scope(execs, &field_names, needs_array_elements);
        let strings_armed = execs.iter().any(|e| e.plan().needs.string_values);
        let inline = scope.as_ref().and_then(|sc| {
            if std::env::var_os("HPROF_NO_INLINE_LATER").is_some() {
                return None;
            }
            let mut fids: Vec<u32> = Vec::new();
            for ids in &sc.later {
                for &f in ids {
                    if !fids.contains(&f) {
                        fids.push(f);
                    }
                }
            }
            if fids.is_empty() {
                return None;
            }
            let string_value_fid = if strings_armed {
                fids.iter()
                    .copied()
                    .find(|&f| field_names[f as usize] == "value")
            } else {
                None
            };
            Some(InlineLater {
                fids,
                raw: Vec::new(),
                overflowed: false,
                string_value_fid,
            })
        });
        Some(RefWalkState {
            scope,
            inline,
            class_fids: HashMap::new(),
            frontier: Bitset::default(),
            all_fids,
            edges: crate::query::refwalk::RefWalkEdges::new(crate::query::refwalk::edge_cap()),
            field_names,
            tail_names,
            tails: crate::query::refwalk::RefWalkTails::new(crate::query::refwalk::edge_cap()),
            needs_length_tail,
            needs_address_tail,
            needs_array_elements,
            resolver,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.execs.is_empty()
    }
    /// True if any armed executor's FROM pattern can match an array class, OR a
    /// RefWalk query needs an `@length` tail (e.g. `s.value.@length`) or an
    /// `@objectAddress` tail that may land on an array (e.g. a `getValue()` hop).
    /// The latter two walk from a non-array FROM to an array target only observable
    /// via `visit_array`, so the scan must deliver arrays even though no executor's
    /// FROM is an array class. Lets the pass2 scan skip per-array class-name
    /// construction entirely when no query targets arrays (the common case),
    /// keeping the multi-GB array path allocation-free for instance-only query
    /// sets.
    pub fn wants_arrays(&self) -> bool {
        self.execs.iter().any(|e| e.wants_arrays())
            || self.refwalk.as_ref().is_some_and(|s| {
                s.needs_length_tail || s.needs_address_tail || s.needs_array_elements
            })
    }
    /// Finalize every executor into a `QueryExecState`, each tagged with its
    /// original `slot` (the query's index in the caller's list): row-mode
    /// executors push a finished `QueryResult`; carry-mode (cross-phase)
    /// executors push their carried indices as a pending entry for the late
    /// stage. Name/OQL labels are filled by the caller once results are
    /// reassembled in slot order, so they are left empty here.
    pub fn finish_state(self) -> crate::query::execute::QueryExecState {
        let mut state = crate::query::execute::QueryExecState::new();
        let slots = self.slots;
        let capture_src = self.capture_src;
        for (i, mut ex) in self.execs.into_iter().enumerate() {
            let slot = slots[i];
            if let Some(log) = ex.take_group_log() {
                state.push_group_log(slot, log);
            }
            if ex.is_carry() {
                let plan = ex.plan().clone();
                let carry = ex.take_carry();
                state.push_cross_phase(slot, String::new(), plan, carry);
            } else if capture_src {
                // Row-mode executor on a `--reachable-only` run: it was armed
                // before the scan (see `with_src_capture`), so take the captured
                // per-row source dense-index sidecar alongside the result so the
                // caller can prune unreachable rows by EXACT source index.
                let (r, src) = ex.finish_with_src("");
                state.push_finished_with_src(slot, r, src);
            } else {
                let r = ex.finish("");
                state.push_finished(slot, r);
            }
        }
        state
    }

    /// True if RefWalk edge OR tail capture overflowed its cap (owning query
    /// results must be marked truncated — the per-field CSR / tail table is
    /// incomplete so N-hop projections may miss rows).
    pub fn refwalk_truncated(&self) -> bool {
        self.refwalk
            .as_ref()
            .map(|s| s.edges.truncated() || s.tails.truncated())
            .unwrap_or(false)
    }

    /// Fold the captured field-labeled edges into a per-src forward CSR over `n`
    /// nodes: `(fwd_off[n+1], fwd_tgt, fwd_field)`. Returns `None` when RefWalk
    /// was never armed (non-RefWalk run → the late window keeps empty slices).
    /// Takes `&mut self` so it can run before `finish_state` consumes the driver.
    pub fn take_refwalk_csr(&mut self, n: usize) -> Option<(Vec<u32>, Vec<u32>, Vec<u32>)> {
        let edges = std::mem::replace(
            &mut self.refwalk.as_mut()?.edges,
            crate::query::refwalk::RefWalkEdges::new(0),
        );
        Some(edges.into_csr(n))
    }

    /// Take the captured tail-value side table (`dense_idx -> QueryValue`), or
    /// `None` when RefWalk was never armed. Takes `&mut self` for the same
    /// ordering reason as `take_refwalk_csr`.
    pub fn take_refwalk_tails(
        &mut self,
    ) -> Option<std::collections::HashMap<u64, crate::query::model::QueryValue>> {
        let tails = std::mem::replace(
            &mut self.refwalk.as_mut()?.tails,
            crate::query::refwalk::RefWalkTails::new(0),
        );
        Some(tails.into_map())
    }

    /// Take the interned hop field-name table (`field_id` → name), parallel to
    /// the CSR's `fwd_field` column. `None` when RefWalk was never armed. Takes
    /// `&mut self` for the same ordering reason as `take_refwalk_csr`.
    pub fn take_refwalk_field_names(&mut self) -> Option<Vec<String>> {
        Some(std::mem::take(&mut self.refwalk.as_mut()?.field_names))
    }

    /// True when the string-values capture overflowed its cap during the scan,
    /// meaning some String instances were not captured and results may be partial.
    pub fn string_capture_truncated(&self) -> bool {
        self.string_capture
            .as_ref()
            .map(|s| s.capture.truncated)
            .unwrap_or(false)
    }

    /// Dense indices the late stage will read decoded text for as query SEEDS
    /// (`toString(s)` / `WHERE toString(s)` on the FROM objects themselves).
    /// `None` when some toString query is not carry-mode: its needs are not
    /// known up front, so the caller must decode every captured String.
    pub fn string_seed_indices(&self) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        for ex in &self.execs {
            if !ex.plan().needs.string_values {
                continue;
            }
            if !ex.is_carry() {
                return None;
            }
            out.extend(ex.carry_indices());
        }
        Some(out)
    }

    /// Take the string-capture side table for post-scan decoding.
    /// `None` when toString(s) was never armed (non-toString run).
    pub fn take_string_capture(&mut self) -> Option<crate::query::stringvals::StringCapture> {
        let state = self.string_capture.as_mut()?;
        Some(std::mem::replace(
            &mut state.capture,
            crate::query::stringvals::StringCapture::new(0),
        ))
    }

    pub(crate) fn string_capture_armed(&self) -> bool {
        self.string_capture.is_some()
    }

    /// `None` when no reference walk is armed, else whether its edge capture is
    /// scoped (level 0 only from FROM-class instances). The warm targeted path
    /// serves only scoped walks: it never sees the non-FROM instances an
    /// unscoped capture would read.
    pub(crate) fn refwalk_scoped(&self) -> Option<bool> {
        self.refwalk.as_ref().map(|s| s.scope.is_some())
    }

    /// Drop the inline later-level edge capture. It is recorded from every
    /// instance the scan visits, which on the warm targeted path is only the
    /// FROM class, so it would be incomplete; the per-level seeks of
    /// `extend_scoped_refwalk` produce the same edges.
    pub(crate) fn disable_inline_refwalk(&mut self) {
        if let Some(s) = self.refwalk.as_mut() {
            s.inline = None;
        }
    }

    /// True when a walk's tail is a plain field of the object it lands on, whose
    /// value `capture_refwalk` records while that object is visited.
    pub(crate) fn has_refwalk_tails(&self) -> bool {
        self.refwalk
            .as_ref()
            .is_some_and(|s| !s.tail_names.is_empty())
    }

    /// Record only the tail field values of one instance (the walk's landing
    /// objects are not visited on the warm targeted path; they are read by seek).
    pub(crate) fn capture_refwalk_tails_only(
        &mut self,
        src_idx: usize,
        class_id: u64,
        blob: &[u8],
    ) {
        let Some(state) = self.refwalk.as_mut() else {
            return;
        };
        for name in &state.tail_names {
            let Some((off, ty)) = state.resolver.field(class_id, name) else {
                continue;
            };
            if let Some(v) = crate::query::refwalk::decode_primitive_tail(off, ty, blob) {
                state
                    .tails
                    .insert(src_idx as u32, crate::query::refwalk::field_kind(name), v);
            }
        }
    }

    /// Decode the needed reference fields from one instance blob and record their
    /// edges; also capture any tail field this object owns. No-op when unarmed.
    fn capture_refwalk(&mut self, src_idx: usize, class_id: u64, blob: &[u8]) {
        let Some(state) = self.refwalk.as_mut() else {
            return;
        };
        let width = state.resolver.ref_width();
        if let Some(scope) = state.scope.as_ref() {
            if !state.class_fids.contains_key(&class_id) {
                let mut ids: Vec<u32> = Vec::new();
                for (ei, l0) in &scope.level0 {
                    if self.execs[*ei].class_matches(class_id) {
                        for f in l0 {
                            if !ids.contains(f) {
                                ids.push(*f);
                            }
                        }
                    }
                }
                let mut later_slots: Vec<(usize, u32)> = Vec::new();
                if let Some(inl) = state.inline.as_ref() {
                    let is_string = inl.string_value_fid.is_some()
                        && state
                            .resolver
                            .class_name(class_id)
                            .is_some_and(crate::query::stringvals::is_string_class_name);
                    for &fid in &inl.fids {
                        if is_string && Some(fid) == inl.string_value_fid {
                            continue;
                        }
                        if let Some((off, HprofType::Object)) = state
                            .resolver
                            .field(class_id, &state.field_names[fid as usize])
                        {
                            later_slots.push((off as usize, fid));
                        }
                    }
                }
                state.class_fids.insert(class_id, (ids, later_slots));
            }
        }
        let empty_fids: (Vec<u32>, Vec<(usize, u32)>) = (Vec::new(), Vec::new());
        let (fids, later_slots): (&[u32], &[(usize, u32)]) = if state.scope.is_some() {
            let e = &state.class_fids[&class_id];
            (&e.0, &e.1)
        } else {
            (&state.all_fids, &empty_fids.1)
        };
        if !later_slots.is_empty() {
            if let Some(inl) = state.inline.as_mut() {
                if !inl.overflowed {
                    for &(off, fid) in later_slots {
                        let end = off + width;
                        if end > blob.len() {
                            continue;
                        }
                        let mut addr: u64 = 0;
                        for &b in &blob[off..end] {
                            addr = (addr << 8) | b as u64;
                        }
                        if addr == 0 {
                            continue;
                        }
                        if let Some(dst) = state.resolver.index_of_addr(addr) {
                            if inl.raw.len() >= INLINE_LATER_BUDGET {
                                inl.overflowed = true;
                                inl.raw = Vec::new();
                                break;
                            }
                            inl.raw.push((src_idx as u32, fid, dst as u32));
                        }
                    }
                }
            }
        }
        let scoped = state.scope.is_some();
        for &field_id in fids {
            let name = &state.field_names[field_id as usize];
            let Some((off, ty)) = state.resolver.field(class_id, name) else {
                continue;
            };
            if ty != HprofType::Object {
                continue;
            }
            let start = off as usize;
            let end = start + width;
            if end > blob.len() {
                continue;
            }
            let mut addr: u64 = 0;
            for &b in &blob[start..end] {
                addr = (addr << 8) | b as u64;
            }
            if addr == 0 {
                continue; // null reference → no edge
            }
            if let Some(dst) = state.resolver.index_of_addr(addr) {
                state.edges.push(src_idx as u32, field_id, dst as u32);
                if scoped {
                    state.frontier.set(dst as u32);
                }
            }
        }
        // Capture tail field values owned by THIS object (keyed by its own dense
        // index — the walk resolves to it, then the late window looks it up).
        for name in &state.tail_names {
            let Some((off, ty)) = state.resolver.field(class_id, name) else {
                continue;
            };
            if let Some(v) = crate::query::refwalk::decode_primitive_tail(off, ty, blob) {
                state
                    .tails
                    .insert(src_idx as u32, crate::query::refwalk::field_kind(name), v);
            }
        }
        // Capture THIS object's own address into the tail table, keyed by its own
        // dense index, when an `@objectAddress` RefPath tail is armed (e.g.
        // `e.getKey()`). The dense→address table is gone in the late window, so the
        // walked-to target's address is read back from here. Instances captured
        // here; arrays captured in `capture_refwalk_array_addr`.
        if state.needs_address_tail {
            if let Some(addr) = state.resolver.addr_of(src_idx) {
                state.tails.insert(
                    src_idx as u32,
                    crate::query::refwalk::TAIL_KIND_ADDRESS,
                    crate::query::model::QueryValue::Int(addr as i64),
                );
            }
        }
    }

    /// Record a visited array's own address into the tail table, keyed by its own
    /// dense index, when an `@objectAddress` RefPath tail is armed (e.g. a
    /// `getValue()` hop that lands on an array). Mirrors the instance capture in
    /// `capture_refwalk`. No-op when unarmed — keeping non-address runs
    /// byte/RSS-identical.
    fn capture_refwalk_array_addr(&mut self, src_idx: usize) {
        let Some(state) = self.refwalk.as_mut() else {
            return;
        };
        if !state.needs_address_tail {
            return;
        }
        if let Some(addr) = state.resolver.addr_of(src_idx) {
            state.tails.insert(
                src_idx as u32,
                crate::query::refwalk::TAIL_KIND_ADDRESS,
                crate::query::model::QueryValue::Int(addr as i64),
            );
        }
    }

    /// Record a visited array's element count into the tail table, keyed by the
    /// array's own dense index, when a query has an `@length` RefPath tail (e.g.
    /// `s.value.@length`). The late window resolves the hop to this array's dense
    /// index, then joins it here to project the length. No-op when unarmed or no
    /// Length tail is needed — keeping non-Length runs byte/RSS-identical.
    fn capture_refwalk_array_length(&mut self, src_idx: usize, length: u32) {
        let Some(state) = self.refwalk.as_mut() else {
            return;
        };
        if !state.needs_length_tail {
            return;
        }
        state.tails.insert(
            src_idx as u32,
            crate::query::refwalk::TAIL_KIND_LENGTH,
            crate::query::model::QueryValue::Int(length as i64),
        );
    }

    /// Capture a String instance's backing array address and coder byte for the
    /// post-scan toString decode pass. No-op when not armed or this class is not
    /// a java.lang.String class (memoized per class_id for zero amortised cost on
    /// non-String instances, which are the vast majority in any dump).
    fn capture_string_values(&mut self, src_idx: usize, class_id: u64, blob: &[u8]) {
        let Some(state) = self.string_capture.as_mut() else {
            return;
        };
        // Memoize the (value_off, coder_off) for this class_id. `None` means
        // "not a java.lang.String class" — we skip it cheaply on future visits.
        let offs = *state.off_cache.entry(class_id).or_insert_with(|| {
            if !state
                .resolver
                .class_name(class_id)
                .is_some_and(crate::query::stringvals::is_string_class_name)
            {
                return None;
            }
            let value_result = state.resolver.field(class_id, "value");
            let value_off = match value_result {
                Some((off, HprofType::Object)) => off as usize,
                _ => return None,
            };
            // `coder` is a byte field (HprofType::Byte). Present in JDK9+; absent
            // in JDK8 (char[] backing — treat as UTF-16, coder = 1).
            let coder_off = state
                .resolver
                .field(class_id, "coder")
                .filter(|&(_, ty)| ty == HprofType::Byte)
                .map(|(off, _)| off as usize);
            Some((value_off, coder_off))
        });
        let Some((value_off, coder_off)) = offs else {
            return;
        };
        let width = state.resolver.ref_width();
        if value_off + width > blob.len() {
            return;
        }
        // Read the backing array reference.
        let mut arr_addr: u64 = 0;
        for &b in &blob[value_off..value_off + width] {
            arr_addr = (arr_addr << 8) | b as u64;
        }
        if arr_addr == 0 {
            return;
        } // null backing array — skip
        // Read coder byte (0=LATIN1, 1=UTF16 little-endian). No coder field:
        // JDK8 `char[]` (UTF-16BE).
        let coder = match coder_off {
            Some(co) if co < blob.len() => blob[co],
            _ => crate::pass2::CODER_CHAR_ARRAY,
        };
        state.capture.insert(src_idx as u32, arr_addr, coder);
    }
}

impl<'q, R: ClassResolver> ObjectVisitor for ScanDriver<'q, R> {
    fn visit_instance(&mut self, src_idx: usize, class_id: u64, blob: &[u8]) {
        self.capture_refwalk(src_idx, class_id, blob);
        self.capture_string_values(src_idx, class_id, blob);
        for ex in &mut self.execs {
            if !ex.scan_satisfied() {
                ex.visit_instance(src_idx, class_id, blob);
            }
        }
    }
    fn visit_array(&mut self, src_idx: usize, class_name: &str, length: u32) {
        self.capture_refwalk_array_length(src_idx, length);
        self.capture_refwalk_array_addr(src_idx);
        for ex in &mut self.execs {
            if !ex.scan_satisfied() {
                ex.visit_array(src_idx, class_name, length);
            }
        }
    }
    fn visit_object_array_elements(&mut self, src_idx: usize, elements: &[u32]) {
        let Some(state) = self.refwalk.as_mut() else {
            return;
        };
        if !state.needs_array_elements {
            return;
        }
        // Field id 0 is the sentinel for array element slots. expand_list_array
        // iterates ALL outgoing edges of the array node without filtering by
        // field id, so any field id works here; 0 matches the test fixture.
        for &dst in elements {
            state.edges.push(src_idx as u32, 0, dst);
        }
    }
}

/// Resume a `QueryExecState` with a late context that provides the decoded
/// toString(s) string values AND (when built) the RefWalk CSR captured during
/// the query scan. Entries are routed by what late data they need:
///   * string-only (all ops `ResolveStringValues`) → resolved with the string ctx;
///   * refwalk (`plan.needs.ref_walk`, i.e. N-hop `x.field.tail`) → resolved with
///     the populated refwalk ctx via the same `run_entry_pub` path the full
///     report uses (RefWalkResolve → `refpath_rows`);
///   * everything else (retained sizes, dominators, edges) → still routed to
///     `resume_without_late_ctx` for the actionable "needs the full pipeline"
///     error, since the query-only path never builds those structures.
///
/// The refwalk ctx is gated on the CSR being present: when `refwalk_csr` is
/// `None` (no RefWalk query ran) the borrowed slices are empty and the shared
/// empty tail map is used, so non-RefWalk runs stay byte/RSS-identical.
///
/// `dfn` carries GC-reachability for `--reachable-only`: when `Some`, each
/// row-mode result is pruned to reachable rows using the EXACT per-row source
/// dense index captured during the scan (`state.row_src_by_slot`), BEFORE the
/// results leave this function and are UNION-collapsed. This is where each flat
/// result still maps 1:1 to a slot, so the source-index sidecar can be applied
/// without any UNION-collapse bookkeeping. `None` (the `--all` / default-off
/// path) prunes nothing and is byte-identical to before.
/// Flatten a pass1 IdMap into a dense `Vec<u64>` for carry-mode `@objectAddress` lookup.
/// Call this before moving `p1` into `Pass2::build` when any query uses `toString(s)`.
pub fn id_map_to_addrs(m: &IdMap) -> Vec<u64> {
    (0..m.len()).map(|i| m.addr_at(i)).collect()
}

pub fn resume_with_string_values(
    state: crate::query::execute::QueryExecState,
    flat: &[(Query, QueryPlan)],
    string_values: std::collections::HashMap<u32, String>,
    refwalk_csr: Option<crate::query::refwalk::RefWalkCsr>,
    dfn: Option<&[u32]>,
    addr_of: &[u64],
    shallow_opt: Option<&[u32]>,
    class_idx: &[u32],
    class_names: &[String],
) -> Vec<crate::query::model::QueryResult> {
    resume_scan_results(
        state,
        flat,
        string_values,
        refwalk_csr,
        dfn,
        addr_of,
        shallow_opt,
        class_idx,
        class_names,
        &[],
    )
}

/// [`resume_with_string_values`] plus per-object retained sizes from an earlier
/// full analysis of the same dump (`retained[dense]`; dense indices agree because
/// both come from pass 1 over the same source). With them, entries that need
/// `@retainedHeapSize` — alone or next to a reference path — are answered
/// instead of erroring. `&[]` = no retained sizes (the query-only path).
#[allow(clippy::too_many_arguments)]
pub fn resume_scan_results(
    mut state: crate::query::execute::QueryExecState,
    flat: &[(Query, QueryPlan)],
    string_values: std::collections::HashMap<u32, String>,
    refwalk_csr: Option<crate::query::refwalk::RefWalkCsr>,
    dfn: Option<&[u32]>,
    // Optional: supply the real address table (pre-built via id_map_to_addrs) and
    // shallow-size array so that @objectAddress and @usedHeapSize are projected
    // correctly for carry-mode (toString) entries. Pass empty slice/None when not needed.
    addr_of: &[u64],
    shallow_opt: Option<&[u32]>,
    // Optional: dense-object-index → class-histogram row, and class name strings.
    // Pass empty slices when not available. When populated, GROUP BY @displayName
    // and related class-name queries work in the query-only fast path.
    class_idx: &[u32],
    class_names: &[String],
    retained: &[u64],
) -> Vec<crate::query::model::QueryResult> {
    use crate::query::plan::StageOp;
    use crate::query::stage_runner::{self, EMPTY_REFWALK_TAILS, EMPTY_STRING_VALUES};
    let have_retained = !retained.is_empty();

    // Take the per-slot source-index sidecar out before the state is consumed by
    // `into_parts`. Empty (allocates nothing) unless reachability capture was
    // armed during the scan.
    let row_src_by_slot = state.take_row_src_by_slot();

    // Cross-phase (carry) pruning: a carry result's rows are projected from the
    // carried dense indices, so prune the SEEDS before the late stage runs. The
    // finished-row filter below cannot cover them: the late stage may drop
    // (deferred WHERE), reorder (ORDER BY) or cap (LIMIT) rows, which would break
    // any positional alignment. Row-expanding late ops are left untouched.
    if let Some(dfn) = dfn {
        state.prune_cross_phase_reachable(dfn);
    }

    let empty_id_map = stage_runner::IdMap::new(&[]);
    let real_id_map;
    let id_map: &stage_runner::IdMap<'_> = if addr_of.is_empty() {
        &empty_id_map
    } else {
        real_id_map = stage_runner::IdMap::new(addr_of);
        &real_id_map
    };
    let sv_ref: &std::collections::HashMap<u32, String> = if string_values.is_empty() {
        &EMPTY_STRING_VALUES
    } else {
        &string_values
    };
    // Build the refwalk ctx fields from the query-scan CSR, mirroring the full
    // report window (main.rs). Empty/None-CSR → empty slices → identical to before.
    let rw_off: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_off);
    let rw_tgt: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_tgt);
    let rw_field: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_field);
    let rw_names: &[String] = refwalk_csr.as_ref().map_or(&[], |c| &c.field_names);
    let rw_tails = refwalk_csr
        .as_ref()
        .map_or(&*EMPTY_REFWALK_TAILS, |c| &c.tails);
    let rw_trunc = refwalk_csr.as_ref().is_some_and(|c| c.truncated);
    let ctx = stage_runner::LateCtx {
        retained,
        idom: &[],
        dc_off: &[],
        dc_tgt: &[],
        shallow: shallow_opt.unwrap_or(&[]),
        id_map,
        fwd_off: rw_off,
        fwd_tgt: rw_tgt,
        fwd_field: rw_field,
        field_names: rw_names,
        refwalk_tails: rw_tails,
        refwalk_truncated: rw_trunc,
        in_off: &[],
        in_tgt: &[],
        retained_edges: None,
        string_values: sv_ref,
        string_values_truncated: false,
        // Query-only path never collects GC roots (`@GCRoots`/`@GCRootInfo`/
        // `@info` entries route to `resume_without_late_ctx` for an actionable
        // error); the empty map keeps this path byte-identical.
        gc_root_tags: &stage_runner::EMPTY_GC_ROOT_TAGS,
        class_idx,
        class_names,
        class_categories: &[],
        class_super_idx: &[],
        coll_sizes: &[],
        coll_descs: &[],
        dump_path: None,
        offsets: &[],
        id_size: 8,
    };

    // Split pending entries into four routes.
    // - toString-only: resolved with the string_values map above.
    // - refwalk: driven by the query AST via refpath_rows.
    // - array-index: resolved with the ctx above.
    // - GroupBy @displayName / instance_string: needs class_idx/class_names, handled via
    //   run_entry_pub when those arrays are populated (i.e. when the caller passes them).
    // Everything else goes through `resume_without_late_ctx` which produces actionable
    // errors — the query-only path never builds retained sizes, dominators, or edges.
    let (finished, pending) = state.into_parts();
    let mut slotted: Vec<(usize, crate::query::model::QueryResult)> = finished;
    let mut other_state = crate::query::execute::QueryExecState::new();
    // Track the slots pushed into other_state in insertion order so we can
    // re-associate them with the sorted output from resume_without_late_ctx.
    let mut other_slots: Vec<usize> = Vec::new();

    for entry in pending {
        let is_string_only = !entry.plan.late_ops.is_empty()
            && entry
                .plan
                .late_ops
                .iter()
                .all(|op| matches!(op, StageOp::ResolveStringValues));
        // A refwalk (N-hop reference-path) entry is driven entirely off the
        // query AST via `refpath_rows`; the populated refwalk ctx above is all it
        // needs. `run_entry_pub` dispatches its RefWalkResolve op to that path,
        // exactly as `stage_runner::resume` does in the full report. But route it
        // here ONLY when refwalk is the entry's SOLE late need: the query-only path
        // builds no retained/dominator/edge structures, so an entry that ALSO needs
        // those must fall to the error path — otherwise its retained/dominator/edge
        // columns would silently project Null instead of erroring actionably.
        let needs_only_refwalk =
            entry.plan.needs.ref_walk
                && (have_retained || !entry.plan.needs.retained)
                && !entry.plan.needs.dominator_children
                && !entry.plan.late_ops.iter().any(|op| {
                    matches!(op, StageOp::EdgeLookup { .. } | StageOp::BoundedPath { .. })
                });
        // An array-index/slice entry needs P2 resolution (returning Null for all
        // ArrayIndex/ArraySlice columns in this release). Route through run_entry_pub
        // when array_index is the entry's sole late need (no retained/dominator/edge).
        let needs_only_array_index =
            entry.plan.needs.array_index
                && !entry.plan.needs.ref_walk
                && !entry.plan.needs.retained
                && !entry.plan.needs.dominator_children
                && !entry.plan.late_ops.iter().any(|op| {
                    matches!(op, StageOp::EdgeLookup { .. } | StageOp::BoundedPath { .. })
                });
        let is_refwalk = needs_only_refwalk;
        let is_array_index = needs_only_array_index;
        // GROUP BY @displayName / @classOf / classof(x) queries: `finalize_at = P2`,
        // `late_ops` is empty (the plan comment says "No extra late op"),
        // `kind = GroupBy`, and `needs.instance_string` (displayName) or
        // `needs.runtime_type` (classof) is set. They call `join_retained_group_by`
        // via `run_entry_pub` → `join_retained` dispatch, which resolves class names
        // from `ctx.class_idx` / `ctx.class_names`. Route them here only when those
        // arrays are populated (caller passes them); otherwise fall through to the
        // error path.
        let is_group_by_instance_string =
            entry.plan.kind == crate::query::plan::StageKind::GroupBy
                && (entry.plan.needs.instance_string || entry.plan.needs.runtime_type)
                && !entry.plan.needs.retained
                && !entry.plan.needs.dominator_children
                && !entry.plan.needs.gc_roots
                && !entry.plan.late_ops.iter().any(|op| {
                    matches!(op, StageOp::EdgeLookup { .. } | StageOp::BoundedPath { .. })
                })
                && !class_idx.is_empty();
        // With retained sizes supplied, an entry whose only late need is
        // `@retainedHeapSize` is answered from them as well.
        let is_retained_only =
            have_retained
                && entry.plan.needs.retained
                && !entry.plan.needs.dominator_children
                && !entry.plan.needs.gc_roots
                && !entry.plan.late_ops.iter().any(|op| {
                    matches!(op, StageOp::EdgeLookup { .. } | StageOp::BoundedPath { .. })
                });
        if is_string_only
            || is_refwalk
            || is_array_index
            || is_group_by_instance_string
            || is_retained_only
        {
            let q = &flat[entry.slot].0;
            let r = stage_runner::run_entry_pub(&entry, q, &ctx);
            slotted.push((entry.slot, r));
        } else {
            other_slots.push(entry.slot);
            other_state.push_cross_phase_entry(entry);
        }
    }

    // Delegate non-toString pending entries to the error-producing path.
    // `resume_without_late_ctx` sorts its output by slot ascending, so sort
    // `other_slots` to match and zip the two parallel sequences.
    if other_state.has_pending() {
        other_slots.sort_unstable();
        let error_results = crate::query::stage_runner::resume_without_late_ctx(other_state);
        // error_results and other_slots are now both sorted by slot ascending.
        debug_assert_eq!(other_slots.len(), error_results.len());
        for (slot, r) in other_slots.into_iter().zip(error_results) {
            slotted.push((slot, r));
        }
    }

    slotted.sort_by_key(|(slot, _)| *slot);
    // Reachable-only prune (query-subcommand default): drop each row-mode
    // result's rows whose captured SOURCE dense index is not GC-reachable. Done
    // here, per-slot and 1:1 with the sidecar, BEFORE UNION-collapse — so no
    // collapse bookkeeping is needed and `@objectAddress` rows (whose projected
    // value is an address, not an index) prune correctly. A slot with no captured
    // src (aggregate/scalar/error/refwalk) keeps all its rows.
    //
    // For pure-aggregate slots (no GROUP BY, all SELECTs are aggregates), the
    // scan captured every visited object's dense index into `row_src` so we can
    // recompute the aggregate over only the reachable subset post-DFN. Aggregates
    // produce a single summary row (not one row per object), so `filter_result_by_src`
    // would incorrectly try to keep/drop that one row — we call
    // `recompute_agg_from_reachable` instead.
    if let Some(dfn) = dfn {
        for (slot, r) in slotted.iter_mut() {
            if let Some(src) = row_src_by_slot.get(slot) {
                let is_pure_agg = flat.get(*slot).is_some_and(|(q, _)| {
                    q.group_by.is_empty()
                        && !q.select.is_empty()
                        && q.select
                            .iter()
                            .all(|it| matches!(it, crate::query::ast::SelectItem::Aggregate { .. }))
                });
                if is_pure_agg {
                    if let Some(shallow) = shallow_opt {
                        if let Some((q, _)) = flat.get(*slot) {
                            let pruned: Vec<u32> = src
                                .iter()
                                .copied()
                                .filter(|&idx| {
                                    dfn.get(idx as usize).is_some_and(|&d| d != u32::MAX)
                                })
                                .collect();
                            if let Some(new_r) = crate::query::execute::recompute_agg_from_reachable(
                                r, q, &pruned, shallow,
                            ) {
                                *r = new_r;
                            }
                        }
                    }
                } else {
                    filter_result_by_src(r, src, dfn);
                    // The scan deferred this result's window functions (they must
                    // rank over the reachable rows only). Fill them in BEFORE the
                    // LIMIT below: a window ranks the whole result, not the first
                    // `limit` rows of it.
                    if let Some((q, _)) = flat.get(*slot) {
                        apply_deferred_windows(r, q);
                    }
                    // Re-apply LIMIT after DFN prune: the scan skipped the early-stop
                    // (because some of the N scanned rows might have been unreachable
                    // and pruned here), so the result may still exceed plan.limit.
                    // FROM-subquery queries defer their LIMIT to after the semi-join
                    // in run_single_dump (SW-6); skip re-capping them here so the
                    // semi-join sees the full reachable outer row set.
                    let is_subquery_outer = flat
                        .get(*slot)
                        .map(|(q, _)| q.from.as_subquery().is_some())
                        .unwrap_or(false);
                    if !is_subquery_outer {
                        if let Some(limit) = flat.get(*slot).and_then(|(_, p)| p.limit) {
                            let lim = limit as usize;
                            if r.rows.len() > lim {
                                r.rows.truncate(lim);
                                r.row_count = lim as u64;
                                // OQL-4: LIMIT 0 is an explicit "give me nothing"
                                // request, not a data cap — don't mark truncated.
                                if lim > 0 {
                                    r.truncated = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    slotted.into_iter().map(|(_, r)| r).collect()
}

/// Run the full pass1+pass2 pipeline against `path` for the given planned
/// queries and return their results. Used by the REPL (and available to any
/// one-shot caller). Does not build or render the full report.
///
/// Execution architecture (subqueries): the outer scan needs each
/// `IN (<subquery>)` membership set to be known DURING the scan (the predicate
/// is evaluated per object), so a single pass cannot serve it. When any query
/// uses a subquery we run a TWO-PASS scan over the same dump: an inner pass runs
/// every inner subquery as its own slot and materializes results; we then build
/// the IN-membership sets and FROM-subquery dense-index sets, inject the IN sets
/// into the outer executors, run the outer pass, and finally semi-join each
/// FROM-subquery's outer rows against its inner dense-index set. Queries without
/// subqueries take the ordinary single-pass path (no inner scan).
/// REPL-only: serve resident-only queries from a warm `ReplCache` WITHOUT a heap
/// re-scan. Builds a `LiveResolver` over the cached pass1 tables and drives each
/// query's `SingleScanExecutor` over dense indices `0..n` with an EMPTY blob
/// (safe: resident-only queries read only the resolver, never the blob).
/// Reachability pruning + UNION collapse mirror `run_single_dump` exactly.
///
/// v1 limitation: any query whose FROM targets an ARRAY class is NOT served here
/// (array class names are only recoverable per-array by address during a real
/// scan); the REPL router keeps those on the scan path. Only true instances
/// (`kind == 0`) are driven through `visit_instance` with an EMPTY blob, exactly
/// mirroring the scan path, which delivers ONLY INSTANCE_DUMP records to
/// `visit_instance` (CLASS_DUMP class objects and array records are NOT — see
/// pass2's 2a loop). Class objects (`kind == 3`), object arrays (`kind == 1`),
/// and primitive arrays (`kind == 2`) are therefore skipped, so the row set
/// matches the scan path bit-for-bit.
/// Drive the warm-cache executors over every cached object: instances via
/// `visit_instance` with an empty blob, arrays via `visit_array` with their
/// class name from the cache (so `INSTANCEOF java.lang.Object` and regex FROMs
/// see arrays as the scan does). The cache stores no array lengths, so `@length`
/// evaluates as 0 here; `cache_eligible` keeps `@length` queries on the scan
/// path. Class objects are skipped, as in the scan.
fn drive_resident<R: ClassResolver>(
    cache: &ReplCache,
    driver: &mut ScanDriver<'_, R>,
    dfn_for_scan: Option<&[u32]>,
) {
    let order = cache.file_order();
    for pos in 0..cache.n {
        let i = order.map_or(pos, |o| o[pos] as usize);
        let kind = cache.p1.kind[i];
        if kind == 3 {
            continue;
        }
        if dfn_for_scan.is_some_and(|d| d.get(i).copied().unwrap_or(u32::MAX) == u32::MAX) {
            continue; // unreachable — skip for all executors, including aggregates
        }
        if kind == 0 {
            let class_addr = cache.p1.class_addr_table[cache.class_ids[i] as usize];
            driver.visit_instance(i, class_addr, &[]);
        } else if let Some(name) = cache
            .class_idx
            .get(i)
            .and_then(|&c| cache.class_names.get(c as usize))
        {
            driver.visit_array(i, name, 0);
        }
        if driver.is_done() {
            break;
        }
    }
}

/// Histogram-only queries (`COUNT(*)` / `SUM(@usedHeapSize)` by class, no
/// WHERE) answered from the cache's class histogram, filtered to reachable
/// objects when `reachable_only` — the same answer the scan path gives.
fn resident_histograms(
    cache: &ReplCache,
    flat: &[(Query, QueryPlan)],
    reachable_only: bool,
) -> Vec<(usize, QueryResult)> {
    if !flat
        .iter()
        .any(|(_, p)| p.kind == crate::query::plan::StageKind::HistogramOnly)
    {
        return Vec::new();
    }
    let all_reachable;
    let dfn: &[u32] = match (reachable_only, cache.dfn.as_deref()) {
        (true, Some(d)) => d,
        _ => {
            all_reachable = vec![0u32; cache.n];
            &all_reachable
        }
    };
    let summaries = crate::query::histogram::build_reachable_summaries(
        &cache.class_idx,
        dfn,
        Some(&cache.shallow),
        &cache.class_names,
    );
    crate::query::histogram::run_histogram_batch(flat, &summaries)
}

fn is_histogram_only(plan: &QueryPlan) -> bool {
    plan.kind == crate::query::plan::StageKind::HistogramOnly
}

pub fn run_resident_only(
    cache: &ReplCache,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
) -> std::io::Result<Vec<QueryResult>> {
    Ok(run_resident_core(cache, queries, reachable_only, None)?
        .expect("the resident drive never declines"))
}

/// Largest share of all objects a [`targeted_candidates`] scan may read before
/// the sequential full scan is the cheaper plan.
const TARGETED_MAX_FRACTION: usize = 4;

/// Dense indices (in HPROF file order) of the only objects `queries` can match,
/// when they can be answered by seeking to those objects' records instead of
/// scanning the whole dump; `None` when the targeted path does not apply.
///
/// Applies to plain (uncompressed) dumps with `offsets.bin` loaded, where every
/// query is a single-scan/group-by over `FROM <concrete class>` (exact, glob,
/// regex or `INSTANCEOF`) that needs the instance's own fields at most -- no
/// retained sizes, reference walks, string values, subqueries or late stages --
/// and the matched classes cover at most 1/[`TARGETED_MAX_FRACTION`] of the
/// objects. Object order is preserved, so rows come out exactly as a scan
/// would emit them.
pub fn targeted_candidates(
    cache: &ReplCache,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    retained_available: bool,
) -> Option<Vec<u32>> {
    use crate::query::execute::{class_name_matches_spec, compile_from_regex};
    use crate::query::plan::{Phase, StageKind};
    if cache.offsets.len() != cache.n || cache.n == 0 || !cache.source.is_plain().ok()? {
        warm_trace(&format!(
            "offsets.bin has {} entries for {} objects",
            cache.offsets.len(),
            cache.n
        ));
        return None;
    }
    let (flat, _) = expand_union_queries(queries);
    if flat.is_empty() {
        return None;
    }
    let resolver = LiveResolver::new(
        &cache.p1.class_map,
        &cache.p1.strings,
        cache.id_size,
        &cache.p1.id_map,
        &cache.shallow,
    );
    let classes = &cache.p1.class_addr_table;
    let mut wanted = vec![false; classes.len()];
    for (q, plan) in &flat {
        let n = &plan.needs;
        let base_ok = matches!(plan.kind, StageKind::SingleScan | StageKind::GroupBy)
            && plan.from_subplan.is_none()
            && plan.in_subplans.is_empty()
            && plan.exists_subplans.is_empty()
            && plan.join_plans.is_empty()
            && !(n.dominator_children || n.gc_roots || n.array_index || n.fill_ratio);
        let plan_ok = base_ok
            && if plan.finalize_at == Phase::P1 {
                plan.late_ops.is_empty() && !(n.retained || n.ref_walk || n.string_values)
            } else {
                // Reference paths, `toString` and retained sizes: the late stage
                // runs over data read by seek (see `run_targeted_late`).
                late_targetable(plan) && (retained_available || !n.retained)
            };
        if !plan_ok || uses_length(q) {
            return None;
        }
        let spec = q.from.class_spec()?;
        if matches!(q.from, crate::query::ast::FromSource::Entries { .. }) {
            return None;
        }
        // Arrays are only reachable through array-typed or root-type targets.
        let cname = q.from.class_name();
        if cname.starts_with('[')
            || cname.ends_with("[]")
            || (spec.instanceof
                && matches!(
                    cname,
                    "java.lang.Object" | "java.lang.Cloneable" | "java.io.Serializable"
                ))
        {
            return None;
        }
        // The scan rejects a field the FROM class does not have with an error
        // result; let it produce that exact error.
        if crate::query::plan::validate_fields(q, &resolver).is_err() {
            return None;
        }
        let re = compile_from_regex(spec).ok()?;
        for (ci, &addr) in classes.iter().enumerate() {
            if wanted[ci] {
                continue;
            }
            wanted[ci] = if spec.instanceof {
                resolver.is_instance_of(addr, spec, re.as_ref())
            } else {
                resolver
                    .class_name(addr)
                    .is_some_and(|nm| class_name_matches_spec(nm, spec, re.as_ref()))
            };
        }
    }
    let dfn = if reachable_only {
        cache.dfn.as_deref()
    } else {
        None
    };
    let limit = cache.n / TARGETED_MAX_FRACTION;
    let mut out: Vec<u32> = Vec::new();
    for i in 0..cache.n {
        if cache.p1.kind[i] != 0
            || !wanted
                .get(cache.class_ids[i] as usize)
                .copied()
                .unwrap_or(false)
        {
            continue;
        }
        if dfn.is_some_and(|d| d.get(i).copied().unwrap_or(u32::MAX) == u32::MAX) {
            continue;
        }
        if out.len() >= limit {
            warm_trace("FROM classes cover more than a quarter of the objects");
            return None;
        }
        out.push(i as u32);
    }
    // HPROF record order = scan order; dense indices are address-sorted.
    out.sort_unstable_by_key(|&i| cache.offsets[i as usize]);
    Some(out)
}

/// Feeds the instance records of `candidates` (file order) to `driver` by
/// seeking to each one instead of scanning the dump.
fn drive_targeted<R: ClassResolver>(
    cache: &ReplCache,
    driver: &mut ScanDriver<'_, R>,
    candidates: &[u32],
) -> std::io::Result<()> {
    use std::io::{BufReader, Read};
    let id = cache.id_size;
    let mut file =
        BufReader::with_capacity(256 * 1024, std::fs::File::open(cache.source.file_path())?);
    let mut pos: u64 = 0;
    let mut head = vec![0u8; 1 + id + 4 + id + 4];
    let mut blob: Vec<u8> = Vec::new();
    for &i in candidates {
        let off = cache.offsets[i as usize];
        if off == 0 {
            continue; // class objects carry no record
        }
        if off != pos {
            file.seek_relative(off as i64 - pos as i64)?;
        }
        file.read_exact(&mut head)?;
        if head[0] != 0x21 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "expected INSTANCE_DUMP at offset {off}, found 0x{:02x}: the cache \
                     index is stale or the dump changed",
                    head[0]
                ),
            ));
        }
        let be = |b: &[u8]| b.iter().fold(0u64, |a, &x| (a << 8) | x as u64);
        let class_addr = be(&head[1 + id + 4..1 + id + 4 + id]);
        let len = be(&head[1 + id + 4 + id..]) as usize;
        if len > (1 << 30) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("implausible INSTANCE_DUMP length {len} at offset {off}"),
            ));
        }
        blob.resize(len, 0);
        file.read_exact(&mut blob)?;
        pos = off + head.len() as u64 + len as u64;
        driver.visit_instance(i as usize, class_addr, &blob);
        if driver.is_done() {
            break;
        }
    }
    Ok(())
}

/// [`run_resident_only`] for queries that read instance fields, served by
/// seeking to just the matching objects (see [`targeted_candidates`]). `None`
/// when an executor turns out to need arrays; the caller then falls back.
pub fn run_targeted(
    cache: &ReplCache,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    candidates: &[u32],
) -> std::io::Result<Option<Vec<QueryResult>>> {
    run_resident_core(cache, queries, reachable_only, Some(candidates))
}

/// `HPROF_WARM_TRACE=1`: say on stderr why the warm path declined.
pub fn warm_trace(msg: &str) {
    if std::env::var_os("HPROF_WARM_TRACE").is_some() {
        eprintln!("warm: {msg}");
    }
}

/// A plan whose late stage the warm targeted path can run: a single scan whose
/// only late work is reference-path walks, `toString` and retained-size joins.
pub fn late_targetable(plan: &QueryPlan) -> bool {
    use crate::query::plan::{Phase, StageKind, StageOp};
    plan.kind == StageKind::SingleScan
        && plan.finalize_at != Phase::P1
        && !plan.late_ops.is_empty()
        && plan.late_ops.iter().all(|op| {
            matches!(
                op,
                StageOp::JoinRetained
                    | StageOp::RefWalkResolve { .. }
                    | StageOp::ResolveStringValues
            )
        })
        && plan.from_subplan.is_none()
        && plan.in_subplans.is_empty()
        && plan.exists_subplans.is_empty()
        && plan.join_plans.is_empty()
}

/// True when any query of the batch (or UNION branch) reads `@retainedHeapSize`.
pub fn batch_needs_retained(queries: &[(Query, QueryPlan)]) -> bool {
    expand_union_queries(queries)
        .0
        .iter()
        .any(|(_, p)| p.needs.retained)
}

/// True when any query of the batch (or UNION branch) has a late stage.
pub fn batch_has_late_stage(queries: &[(Query, QueryPlan)]) -> bool {
    expand_union_queries(queries)
        .0
        .iter()
        .any(|(_, p)| p.finalize_at != crate::query::plan::Phase::P1)
}

/// [`run_targeted`] for queries with a late stage: reference paths (`a.b.c`),
/// `toString(...)` and `@retainedHeapSize`, next to plain field reads.
///
/// Only the FROM-class instances (`candidates`) are read by the scan. Each extra
/// hop then seeks to just the objects the previous hop reached (the edges come
/// from the field values already read; targets resolve through the cached
/// address index), the `value` arrays of the Strings `toString` reads are
/// fetched by seek, and `@retainedHeapSize` comes from `retained`. The late
/// stage itself is the one the scan feeds. `None` (caller scans) whenever
/// anything is not exactly reproducible from seeks: unscoped or array-reading
/// walks, a hop frontier beyond the seek budget, a `toString` landing on an array
/// no String owns, stale offsets.
pub fn run_targeted_late(
    cache: &ReplCache,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    candidates: &[u32],
    retained: Option<&[u64]>,
) -> std::io::Result<Option<Vec<QueryResult>>> {
    use crate::pass2::seekread::{SEEK_MAX_OBJECTS, SeekCtx};
    use crate::query::carry::Carry;
    let (mut flat, groups) = expand_union_queries(queries);
    refine_flat_with_field_types(&mut flat, &cache.p1.class_map, &cache.p1.strings);
    if flat.iter().any(|(_, p)| p.needs.retained) && retained.is_none() {
        warm_trace("late-decline #1");
        return Ok(None);
    }
    let resolver = LiveResolver::new(
        &cache.p1.class_map,
        &cache.p1.strings,
        cache.id_size,
        &cache.p1.id_map,
        &cache.shallow,
    );
    let mut entries: Vec<(usize, SingleScanExecutor<'_, LiveResolver<'_>>)> = Vec::new();
    for (slot, (q, plan)) in flat.iter().enumerate() {
        if is_histogram_only(plan) {
            warm_trace("late-decline #2");
            return Ok(None);
        }
        let ex = if plan.needs.string_values
            || plan.needs.retained
            || plan.finalize_at != crate::query::plan::Phase::P1
        {
            SingleScanExecutor::new_carry(
                q,
                plan,
                &resolver,
                Carry::index_only(crate::query::carry::DEFAULT_CARRY_CAP),
            )
        } else {
            SingleScanExecutor::new(q, plan, &resolver)
        };
        entries.push((slot, ex));
    }
    let mut driver = ScanDriver::new(entries);
    if reachable_only {
        driver = driver.with_src_capture(true);
    }
    if driver.wants_arrays() || driver.refwalk_scoped() == Some(false) {
        warm_trace("late-decline #3");
        return Ok(None);
    }
    driver.disable_inline_refwalk();
    drive_targeted(cache, &mut driver, candidates)?;

    let id_size = cache.id_size as u8;
    let n = cache.n;
    let needs_seek = driver.refwalk_scoped().is_some() || driver.string_capture_armed();
    let seek = SeekCtx::open(&cache.source, id_size);
    if needs_seek && seek.is_none() {
        warm_trace("late-decline #4");
        return Ok(None);
    }
    // Never fall back to a sequential scan from here: the caller's own scan
    // path is the cheaper plan when the seeks do not suffice.
    let no_scan = || -> std::io::Result<crate::reader::HprofReader> {
        Err(std::io::Error::other("warm seek budget exceeded"))
    };

    // Later hop levels, by seeks to the objects the previous level reached.
    if driver.refwalk_scoped().is_some()
        && driver
            .extend_scoped_refwalk(no_scan, id_size, seek.as_ref())
            .is_err()
    {
        warm_trace("late-decline #5");
        return Ok(None);
    }
    let walk_truncated = driver.refwalk_truncated();
    let mut csr = driver.take_refwalk_csr(n);
    let targets: Vec<u32> = match csr.as_ref() {
        Some((_, tgt, _)) => {
            let mut t = tgt.clone();
            t.sort_unstable();
            t.dedup();
            t
        }
        None => Vec::new(),
    };
    if targets.len() > SEEK_MAX_OBJECTS {
        warm_trace("late-decline #6");
        return Ok(None);
    }
    let consistent = |dense: u32, addr: u64| resolver.index_of_addr(addr) == Some(dense as usize);

    // Plain-field tails (`x.a.b.field`) live on the objects the walk lands on.
    if driver.has_refwalk_tails() && !targets.is_empty() {
        let sk = seek.as_ref().expect("checked above");
        let mut bits = Bitset::default();
        for &t in &targets {
            bits.set(t);
        }
        let Some(offs) = sk.offsets_of(&|i| bits.get(i)) else {
            warm_trace("late-decline #7");
            return Ok(None);
        };
        let mut ok = true;
        let r = sk.instances(&offs, |dense, addr, class_id, blob| {
            if consistent(dense, addr) {
                driver.capture_refwalk_tails_only(dense as usize, class_id, blob);
            } else {
                ok = false;
            }
        });
        if r.is_err() || !ok {
            warm_trace("late-decline #8");
            return Ok(None);
        }
    }

    // `toString(...)`: the Strings the late stage reads, decoded from seeks.
    let mut string_values: std::collections::HashMap<u32, String> =
        std::collections::HashMap::new();
    let seeds = driver.string_seed_indices();
    let string_capture = driver.take_string_capture();
    if let Some(mut capture) = string_capture {
        let sk = seek.as_ref().expect("checked above");
        // A toString query that is not carry-mode has no known seed set.
        let Some(seeds) = seeds else {
            warm_trace("late-decline #9");
            return Ok(None);
        };
        if capture.truncated {
            warm_trace("late-decline #10");
            return Ok(None);
        }
        let mut have: std::collections::HashSet<u32> = capture.entries().map(|(d, _)| d).collect();
        // Strings the walks land on were not visited: read their `value`/`coder`.
        let str_row = cache
            .class_names
            .iter()
            .position(|c| c == "java.lang.String")
            .map(|i| i as u32);
        let mut str_targets = Bitset::default();
        let mut any = false;
        for &t in &targets {
            let ti = t as usize;
            if ti < n
                && cache.p1.kind[ti] == 0
                && Some(cache.class_idx[ti]) == str_row
                && have.insert(t)
            {
                str_targets.set(t);
                any = true;
            }
        }
        if any {
            let Some(offs) = sk.offsets_of(&|i| str_targets.get(i)) else {
                warm_trace("late-decline #11");
                return Ok(None);
            };
            let width = cache.id_size;
            let mut memo: std::collections::HashMap<u64, Option<(usize, Option<usize>)>> =
                std::collections::HashMap::new();
            let mut ok = true;
            let r = sk.instances(&offs, |dense, addr, class_id, blob| {
                if !consistent(dense, addr) {
                    ok = false;
                    return;
                }
                let o = *memo.entry(class_id).or_insert_with(|| {
                    let value_off = match resolver.field(class_id, "value") {
                        Some((off, HprofType::Object)) => off as usize,
                        _ => return None,
                    };
                    let coder_off = resolver
                        .field(class_id, "coder")
                        .filter(|&(_, ty)| ty == HprofType::Byte)
                        .map(|(off, _)| off as usize);
                    Some((value_off, coder_off))
                });
                let Some((value_off, coder_off)) = o else {
                    return;
                };
                if value_off + width > blob.len() {
                    return;
                }
                let arr_addr = blob[value_off..value_off + width]
                    .iter()
                    .fold(0u64, |a, &b| (a << 8) | b as u64);
                if arr_addr == 0 {
                    return; // null backing array: skipped, as the scan capture does
                }
                let coder = match coder_off {
                    Some(co) if co < blob.len() => blob[co],
                    _ => crate::pass2::CODER_CHAR_ARRAY,
                };
                capture.insert(dense, arr_addr, coder);
            });
            if r.is_err() || !ok || capture.truncated {
                warm_trace("late-decline #12");
                return Ok(None);
            }
        }
        let mut want = Bitset::default();
        for &i in &seeds {
            want.set(i);
        }
        let mut want_arr: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for &t in &targets {
            want.set(t);
            let ti = t as usize;
            if ti < n && cache.p1.kind[ti] == 2 {
                want_arr.insert(cache.p1.id_map.addr_at(ti));
            }
        }
        let decoded = capture.decode_filtered(
            no_scan,
            id_size,
            |d, a| want.get(d) || (!want_arr.is_empty() && want_arr.contains(&a)),
            |a| resolver.index_of_addr(a).map(|i| i as u32),
            Some(sk),
        );
        let Ok(decoded) = decoded else {
            warm_trace("late-decline #13");
            return Ok(None);
        };
        string_values = decoded;
        // A `toString` landing on a char[]/byte[] that no walked String owns is
        // decoded from the array alone (UTF-8 for `byte[]`, big-endian UTF-16 for
        // `char[]`), as the scan does. That is only identical when no String
        // elsewhere shares the array (a String would decode it with its coder):
        // true of every JDK 9+ dump, whose Strings never share their `byte[]`;
        // JDK 8 `char[]` Strings can, so those stay on the scan.
        let mut loose: Vec<(u32, u8)> = Vec::new();
        for &t in &targets {
            let ti = t as usize;
            if ti >= n || cache.p1.kind[ti] != 2 || string_values.contains_key(&t) {
                continue;
            }
            match cache
                .class_names
                .get(cache.class_idx[ti] as usize)
                .map(String::as_str)
            {
                Some("byte[]") => loose.push((t, 8)),
                Some("char[]") => loose.push((t, 5)),
                _ => {}
            }
        }
        if !loose.is_empty() {
            let compact_strings = cache.p1.class_addr_table.iter().any(|&a| {
                resolver.class_name(a) == Some("java.lang.String")
                    && resolver.field(a, "coder").is_some()
            });
            if !compact_strings {
                warm_trace("late-decline: loose arrays on a pre-JDK 9 dump");
                return Ok(None);
            }
            const MAX_ARRAY_TEXT: usize = 8192;
            let mut kind_of: std::collections::HashMap<u64, (u32, u8)> =
                std::collections::HashMap::new();
            let mut bits = Bitset::default();
            for &(t, tc) in &loose {
                kind_of.insert(cache.p1.id_map.addr_at(t as usize), (t, tc));
                bits.set(t);
            }
            let Some(offs) = sk.offsets_of(&|i| bits.get(i)) else {
                warm_trace("late-decline: array offsets");
                return Ok(None);
            };
            let mut decoded_arrays: Vec<(u32, String)> = Vec::new();
            let r = sk.prim_arrays(&offs, |_, addr, bytes| {
                let Some(&(dense, tc)) = kind_of.get(&addr) else {
                    return;
                };
                let mut text = if tc == 8 {
                    String::from_utf8_lossy(bytes).into_owned()
                } else {
                    crate::pass2::decode_java_string(bytes, crate::pass2::CODER_CHAR_ARRAY)
                };
                if text.len() > MAX_ARRAY_TEXT {
                    let mut cut = MAX_ARRAY_TEXT;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                    text.push('\u{2026}');
                }
                decoded_arrays.push((dense, text));
            });
            if r.is_err() {
                warm_trace("late-decline: array read");
                return Ok(None);
            }
            for (dense, text) in decoded_arrays {
                string_values.entry(dense).or_insert(text);
            }
        }
    }

    let tails = driver.take_refwalk_tails();
    let field_names = driver.take_refwalk_field_names().unwrap_or_default();
    let csr = csr
        .take()
        .map(|(off, tgt, fid)| crate::query::refwalk::RefWalkCsr {
            fwd_off: off,
            fwd_tgt: tgt,
            fwd_field: fid,
            field_names,
            tails: tails.unwrap_or_default(),
            truncated: walk_truncated,
        });

    let state = driver.finish_state();
    let dfn: Option<&[u32]> = if reachable_only {
        cache.dfn.as_deref()
    } else {
        None
    };
    let addr_vec = id_map_to_addrs(&cache.p1.id_map);
    let mut flat_results = resume_scan_results(
        state,
        &flat,
        string_values,
        csr,
        dfn,
        &addr_vec,
        Some(&cache.shallow),
        &cache.class_idx,
        &cache.class_names,
        retained.unwrap_or(&[]),
    );
    resolve_unknown_classes(&mut flat_results, &cache.class_idx, &cache.class_names);
    crate::query::jsonify::expand_results(
        &mut flat_results,
        &flat,
        Some(cache as &dyn crate::query::jsonify::JsonifySession),
    );
    let flat_results: Vec<_> = flat_results
        .into_iter()
        .enumerate()
        .map(|(slot, result)| {
            if let Some((q, plan)) = flat.get(slot) {
                if !plan.join_plans.is_empty() {
                    return apply_joins_and_project(result, q, &plan.join_plans, None);
                }
            }
            result
        })
        .collect();
    Ok(Some(collapse_union_results(flat_results, &groups)))
}

fn run_resident_core(
    cache: &ReplCache,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    targeted: Option<&[u32]>,
) -> std::io::Result<Option<Vec<QueryResult>>> {
    let (mut flat, groups) = expand_union_queries(queries);
    refine_flat_with_field_types(&mut flat, &cache.p1.class_map, &cache.p1.strings);
    let resolver = LiveResolver::new(
        &cache.p1.class_map,
        &cache.p1.strings,
        cache.id_size,
        &cache.p1.id_map,
        &cache.shallow,
    );
    // Build executors: row-mode for most queries, carry-mode for toString(s)
    // queries. The toString path expects indices in `pending` (cross-phase) so
    // `resume_with_string_values` can look up each dense index in the string_values
    // map; row-mode would emit all-Null rows at scan time since blobs are empty.
    let mut entries: Vec<(usize, SingleScanExecutor<'_, LiveResolver<'_>>)> = Vec::new();
    for (slot, (q, plan)) in flat.iter().enumerate() {
        if is_histogram_only(plan) {
            continue; // answered from the class histogram below
        }
        let ex = if plan.needs.string_values || plan.finalize_at != crate::query::plan::Phase::P1 {
            use crate::query::carry::Carry;
            SingleScanExecutor::new_carry(
                q,
                plan,
                &resolver,
                Carry::index_only(crate::query::carry::DEFAULT_CARRY_CAP),
            )
        } else {
            SingleScanExecutor::new(q, plan, &resolver)
        };
        entries.push((slot, ex));
    }
    let mut driver = ScanDriver::new(entries);
    // run_resident_only filters unreachable objects PRE-SCAN via dfn_for_scan
    // (below), so row_src capture is unnecessary: all collected rows are already
    // reachable, and the post-scan DFN prune in resume_with_string_values is a
    // no-op. Skip with_src_capture to preserve the early-stop optimization.
    //
    // The targeted (field-reading) path instead arms it under reachable-only, as
    // the scanning pipeline does: the executors then defer ORDER BY ... LIMIT to
    // the post-scan prune, which is what sets `truncated` when rows were cut.
    // Without it `truncated` stays false for `ORDER BY .. LIMIT n` (as under
    // `--all`), and the cached answer would differ from the scanned one.
    if targeted.is_some() && reachable_only {
        driver = driver.with_src_capture(true);
    }

    // Drive over cached dense indices with an EMPTY blob. ONLY true instances
    // (kind 0) go through visit_instance — this mirrors the scan path exactly,
    // which sends only INSTANCE_DUMP records to visit_instance. Class objects
    // (kind 3) and arrays (kind 1/2) are skipped: array-FROM queries are routed
    // to the scan path by the caller, and the scan never delivers class objects
    // to visit_instance either.
    // When reachable_only is set, the pre-computed DFN is available here. Skip
    // unreachable objects at scan time so aggregate executors (which never
    // capture per-row source indices) also respect reachability — the post-scan
    // filter only works for row-mode queries.
    let dfn_for_scan: Option<&[u32]> = if reachable_only {
        cache.dfn.as_deref()
    } else {
        None
    };
    match targeted {
        None => drive_resident(cache, &mut driver, dfn_for_scan),
        Some(cands) => {
            if driver.wants_arrays() {
                return Ok(None);
            }
            drive_targeted(cache, &mut driver, cands)?;
        }
    }

    let mut state = driver.finish_state();
    for (slot, r) in resident_histograms(cache, &flat, reachable_only) {
        state.push_finished(slot, r);
    }
    let dfn: Option<&[u32]> = if reachable_only {
        cache.dfn.as_deref()
    } else {
        None
    };
    // If any query uses toString(s) the resident path needs real String values —
    // blobs are empty here so we re-scan the source once on demand.
    let needs_sv = flat.iter().any(|(_, p)| p.needs.string_values);
    let sv = if needs_sv {
        cache.string_values_cached()
    } else {
        std::collections::HashMap::new()
    };
    let addr_vec = if needs_sv
        || flat
            .iter()
            .any(|(_, p)| p.finalize_at != crate::query::plan::Phase::P1)
    {
        id_map_to_addrs(&cache.p1.id_map)
    } else {
        Vec::new()
    };
    let flat_results = resume_with_string_values(
        state,
        &flat,
        sv,
        None,
        dfn,
        &addr_vec,
        Some(&cache.shallow),
        &cache.class_idx,
        &cache.class_names,
    );
    let mut flat_results = flat_results;
    resolve_unknown_classes(&mut flat_results, &cache.class_idx, &cache.class_names);
    // jsonify(...) columns carry an ObjRef placeholder out of the scan; expand
    // them here, while the ReplCache (dump path + offsets.bin + pass-1 tables)
    // is still in hand and BEFORE UNION-collapse so each column can be matched
    // to its SelectItem by position rather than by its rendered name.
    crate::query::jsonify::expand_results(
        &mut flat_results,
        &flat,
        Some(cache as &dyn crate::query::jsonify::JsonifySession),
    );
    // Apply JOIN clauses and re-project to the query's SELECT list.
    // Virtual-table sources need a Graph (not available in the resident-only path);
    // VALUES-source JOINs work with graph=None.
    let flat_results: Vec<_> = flat_results
        .into_iter()
        .enumerate()
        .map(|(slot, result)| {
            if let Some((q, plan)) = flat.get(slot) {
                if !plan.join_plans.is_empty() {
                    return apply_joins_and_project(result, q, &plan.join_plans, None);
                }
            }
            result
        })
        .collect();
    Ok(Some(collapse_union_results(flat_results, &groups)))
}

/// Like `run_resident_only` but with retained-size data available from a
/// previously-run full analysis pipeline. Queries using `@retainedHeapSize`
/// (plan.needs.retained) are served from `retained` instead of re-running
/// the full dominator+retained pipeline from disk.
pub fn run_resident_with_retained(
    cache: &ReplCache,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    retained: &[u64],
) -> std::io::Result<Vec<QueryResult>> {
    let (mut flat, groups) = expand_union_queries(queries);
    refine_flat_with_field_types(&mut flat, &cache.p1.class_map, &cache.p1.strings);
    let resolver = LiveResolver::new(
        &cache.p1.class_map,
        &cache.p1.strings,
        cache.id_size,
        &cache.p1.id_map,
        &cache.shallow,
    );
    let mut entries: Vec<(usize, SingleScanExecutor<'_, LiveResolver<'_>>)> = Vec::new();
    for (slot, (q, plan)) in flat.iter().enumerate() {
        if is_histogram_only(plan) {
            continue; // answered from the class histogram below
        }
        let ex = if plan.needs.string_values
            || plan.needs.retained
            || plan.finalize_at != crate::query::plan::Phase::P1
        {
            use crate::query::carry::Carry;
            SingleScanExecutor::new_carry(
                q,
                plan,
                &resolver,
                Carry::index_only(crate::query::carry::DEFAULT_CARRY_CAP),
            )
        } else {
            SingleScanExecutor::new(q, plan, &resolver)
        };
        entries.push((slot, ex));
    }
    let mut driver = ScanDriver::new(entries);
    // Same pre-scan DFN filter as run_resident_only: skip unreachable objects
    // before they reach the executor, so early-stop and LIMIT are correct.
    let dfn_for_scan: Option<&[u32]> = if reachable_only {
        cache.dfn.as_deref()
    } else {
        None
    };
    drive_resident(cache, &mut driver, dfn_for_scan);
    let mut state = driver.finish_state();
    for (slot, r) in resident_histograms(cache, &flat, reachable_only) {
        state.push_finished(slot, r);
    }
    let dfn: Option<&[u32]> = if reachable_only {
        cache.dfn.as_deref()
    } else {
        None
    };
    // toString(s) needs real String values — blobs are empty in resident path.
    let needs_sv = flat.iter().any(|(_, p)| p.needs.string_values);
    let sv = if needs_sv {
        cache.string_values_cached()
    } else {
        std::collections::HashMap::new()
    };
    let addr_vec = if needs_sv
        || flat
            .iter()
            .any(|(_, p)| p.finalize_at != crate::query::plan::Phase::P1)
    {
        id_map_to_addrs(&cache.p1.id_map)
    } else {
        Vec::new()
    };
    let flat_results = resume_with_retained(
        state,
        &flat,
        retained,
        &cache.shallow,
        dfn,
        sv,
        &addr_vec,
        &cache.class_idx,
        &cache.class_names,
        Some(std::path::PathBuf::from(cache.source.file_path())),
        &cache.offsets,
        cache.id_size,
    );
    let mut flat_results = flat_results;
    resolve_unknown_classes(&mut flat_results, &cache.class_idx, &cache.class_names);
    // Same jsonify post-pass as `run_resident_only` — see the note there.
    crate::query::jsonify::expand_results(
        &mut flat_results,
        &flat,
        Some(cache as &dyn crate::query::jsonify::JsonifySession),
    );
    // Apply JOIN clauses and re-project to the query's SELECT list.
    // (Virtual-table sources need a Graph; not available here.)
    let flat_results: Vec<_> = flat_results
        .into_iter()
        .enumerate()
        .map(|(slot, result)| {
            if let Some((q, plan)) = flat.get(slot) {
                if !plan.join_plans.is_empty() {
                    return apply_joins_and_project(result, q, &plan.join_plans, None);
                }
            }
            result
        })
        .collect();
    Ok(collapse_union_results(flat_results, &groups))
}

/// Like `resume_with_string_values` but with per-object retained sizes available.
/// Routes entries that ONLY need retained sizes (no dominators, edges) through a
/// `LateCtx` that has the retained array populated. All other pending entries
/// (needing dominators/edges) fall to `resume_without_late_ctx` for actionable
/// error messages.
fn resume_with_retained(
    mut state: crate::query::execute::QueryExecState,
    flat: &[(Query, QueryPlan)],
    retained: &[u64],
    shallow: &[u32],
    dfn: Option<&[u32]>,
    string_values: std::collections::HashMap<u32, String>,
    addr_of: &[u64],
    class_idx: &[u32],
    class_names: &[String],
    dump_path: Option<std::path::PathBuf>,
    offsets: &[u64],
    id_size: usize,
) -> Vec<crate::query::model::QueryResult> {
    use crate::query::plan::StageOp;
    use crate::query::stage_runner::{
        self, EMPTY_GC_ROOT_TAGS, EMPTY_REFWALK_TAILS, IdMap, LateCtx,
    };

    let row_src_by_slot = state.take_row_src_by_slot();

    // Cross-phase (carry) pruning — see `resume_with_string_values` for why the
    // seed set, not the finished rows, is what gets filtered.
    if let Some(dfn) = dfn {
        state.prune_cross_phase_reachable(dfn);
    }

    let (finished, pending) = state.into_parts();
    let empty_id_map = IdMap::new(&[]);
    let real_id_map;
    let id_map: &IdMap<'_> = if addr_of.is_empty() {
        &empty_id_map
    } else {
        real_id_map = IdMap::new(addr_of);
        &real_id_map
    };
    let ctx = LateCtx {
        retained,
        idom: &[],
        dc_off: &[],
        dc_tgt: &[],
        shallow,
        id_map,
        fwd_off: &[],
        fwd_tgt: &[],
        fwd_field: &[],
        field_names: &[],
        refwalk_tails: &EMPTY_REFWALK_TAILS,
        refwalk_truncated: false,
        in_off: &[],
        in_tgt: &[],
        retained_edges: None,
        string_values: &string_values,
        string_values_truncated: false,
        gc_root_tags: &EMPTY_GC_ROOT_TAGS,
        class_idx,
        class_names,
        class_categories: &[],
        class_super_idx: &[],
        coll_sizes: &[],
        coll_descs: &[],
        dump_path,
        offsets,
        id_size,
    };

    let mut slotted: Vec<(usize, QueryResult)> = finished;
    let mut other_state = crate::query::execute::QueryExecState::new();
    let mut other_slots: Vec<usize> = Vec::new();

    for entry in pending {
        let is_retained_only =
            entry.plan.needs.retained
                && !entry.plan.needs.dominator_children
                && !entry.plan.needs.ref_walk
                && !entry.plan.late_ops.iter().any(|op| {
                    matches!(op, StageOp::EdgeLookup { .. } | StageOp::BoundedPath { .. })
                });
        let is_string_only = !entry.plan.late_ops.is_empty()
            && entry
                .plan
                .late_ops
                .iter()
                .all(|op| matches!(op, StageOp::ResolveStringValues));
        if is_retained_only || is_string_only {
            let q = &flat[entry.slot].0;
            let r = stage_runner::run_entry_pub(&entry, q, &ctx);
            slotted.push((entry.slot, r));
        } else {
            other_slots.push(entry.slot);
            other_state.push_cross_phase_entry(entry);
        }
    }

    if other_state.has_pending() {
        other_slots.sort_unstable();
        let error_results = crate::query::stage_runner::resume_without_late_ctx(other_state);
        debug_assert_eq!(other_slots.len(), error_results.len());
        for (slot, r) in other_slots.into_iter().zip(error_results) {
            slotted.push((slot, r));
        }
    }

    slotted.sort_by_key(|(slot, _)| *slot);

    if let Some(dfn) = dfn {
        for (slot, r) in slotted.iter_mut() {
            if let Some(src) = row_src_by_slot.get(slot) {
                filter_result_by_src(r, src, dfn);
            }
        }
    }
    slotted.into_iter().map(|(_, r)| r).collect()
}

/// Execute a `FROM (VALUES (...), ...) AS alias(col1, col2, ...)` query entirely
/// in-memory, without touching the HPROF file. Applies ORDER BY and LIMIT
/// directly to the materialized rows.
/// ORDER BY and window functions over VALUES/CTE rows when a key is not an
/// output column: every key is materialized per row (copied from the output
/// column that holds it, else evaluated on the source row) as a hidden column,
/// the window pass runs on the widened rows, then the rows are sorted.
fn values_windows_and_sort(
    q: &Query,
    joined: &mut QueryResult,
    raw_cols: &[String],
    raw_rows: &[Vec<QueryValue>],
) {
    use crate::query::ast::{Attr, Expr, SelectItem as SI, SortDir};
    let out_cols = joined.columns.clone();
    let width = out_cols.len();
    let mut cols = out_cols.clone();
    let mut hidden: Vec<Vec<QueryValue>> = Vec::new();
    let rows_snapshot = joined.rows.clone();
    let mut materialize = |e: &Expr| -> Expr {
        let vals: Vec<QueryValue> =
            match crate::query::execute::order_by_column_index(q, &out_cols, e) {
                Some(ci) => rows_snapshot
                    .iter()
                    .map(|r| r.get(ci).cloned().unwrap_or(QueryValue::Null))
                    .collect(),
                None => raw_rows
                    .iter()
                    .map(|r| eval_expr_on_row(e, raw_cols, r))
                    .collect(),
            };
        let name = format!("__wk{}", hidden.len());
        hidden.push(vals);
        cols.push(crate::query::model::QueryColumn { name: name.clone() });
        Expr::Attr(Attr::Field(name))
    };
    let mut wq = q.clone();
    for it in wq.select.iter_mut() {
        if let SI::Window { arg, over, .. } = it {
            if let Some(a) = arg {
                **a = materialize(a);
            }
            for e in over.partition_by.iter_mut() {
                *e = materialize(e);
            }
            for (e, _) in over.order_by.iter_mut() {
                *e = materialize(e);
            }
        }
    }
    // Sort keys as absolute positions in the wide row. A key naming an output
    // column (a window alias like `ORDER BY rn`) sorts on that column AFTER the
    // windows are filled; the hidden snapshot taken before them held Null for it.
    let order_keys: Vec<(usize, SortDir)> = match &q.order_by {
        Some(ob) => ob
            .keys
            .iter()
            .map(|(e, d)| {
                if let Some(ci) = crate::query::execute::order_by_column_index(q, &out_cols, e) {
                    return (ci, *d);
                }
                let idx = match materialize(e) {
                    Expr::Attr(Attr::Field(n)) => n[4..].parse::<usize>().unwrap_or(0),
                    _ => 0,
                };
                (width + idx, *d)
            })
            .collect(),
        None => Vec::new(),
    };
    let mut wide: Vec<Vec<QueryValue>> = joined
        .rows
        .iter()
        .enumerate()
        .map(|(ri, r)| {
            let mut w = r.clone();
            w.truncate(width);
            for h in &hidden {
                w.push(h[ri].clone());
            }
            w
        })
        .collect();
    crate::query::execute::apply_window_functions(&mut wide, &cols, &wq, 0, &[]);
    // The window columns are now filled; sort on the key columns.
    if !order_keys.is_empty() {
        crate::query::execute::sort_rows_by_columns(&mut wide, &order_keys);
    }
    for r in wide.iter_mut() {
        r.truncate(width);
    }
    joined.rows = wide;
}

pub fn execute_values_query(q: &Query, plan: &QueryPlan) -> QueryResult {
    let mut out = execute_values_query_inner(q, plan);
    restore_object_refs(&mut out);
    out
}

fn execute_values_query_inner(q: &Query, plan: &QueryPlan) -> QueryResult {
    use crate::query::ast::{AggFunc, FromSource, SelectItem, Value};
    use crate::query::execute::{
        canonical_distinct_key_pub as canonical_key, resolve_order_by_keys, sort_rows_by_columns,
    };
    use crate::query::model::QueryColumn;
    use std::collections::HashSet;

    let (col_names, value_rows) = match &q.from {
        FromSource::Values { columns, rows, .. } => (columns, rows),
        _ => {
            return QueryResult {
                name: String::new(),
                oql: String::new(),
                columns: Vec::new(),
                rows: Vec::new(),
                row_count: 0,
                truncated: false,
                error: Some("execute_values_query called on non-VALUES query".into()),
                note: None,
                viz: None,
                elapsed_ms: None,
            };
        }
    };

    // Map Value → QueryValue.
    let value_to_qv = |v: &Value| -> QueryValue {
        match v {
            Value::Int(n) => QueryValue::Int(*n),
            Value::Float(f) => QueryValue::Float(*f),
            Value::Str(s) => QueryValue::Str(s.clone()),
            Value::Bool(b) => QueryValue::Bool(*b),
            Value::Null => QueryValue::Null,
        }
    };

    // Convert VALUES rows to QueryValue rows.
    let qv_rows: Vec<Vec<QueryValue>> = value_rows
        .iter()
        .map(|r| r.iter().map(&value_to_qv).collect())
        .collect();

    // JOINs run first: WHERE / GROUP BY / aggregates / windows / ORDER BY all see
    // the joined row (`WHERE v.tag IS NULL`, `GROUP BY v.tag`). The joined rows
    // become a plain VALUES source for the rest of the query.
    if !plan.join_plans.is_empty() {
        let intermediate = QueryResult {
            name: String::new(),
            oql: String::new(),
            columns: col_names
                .iter()
                .map(|c| crate::query::model::QueryColumn { name: c.clone() })
                .collect(),
            rows: qv_rows.clone(),
            row_count: qv_rows.len() as u64,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let joined = apply_joins_to_result(
            intermediate,
            &plan.join_plans,
            None,
            &std::collections::HashMap::new(),
        );
        let mut q2 = q.clone();
        q2.joins.clear();
        let alias = match &q.from {
            FromSource::Values { alias, .. } => alias.clone(),
            _ => String::new(),
        };
        q2.from = FromSource::Values {
            rows: joined
                .rows
                .iter()
                .map(|r| r.iter().map(query_value_to_value).collect())
                .collect(),
            alias,
            columns: joined.columns.iter().map(|c| c.name.clone()).collect(),
        };
        let mut p2 = plan.clone();
        p2.join_plans.clear();
        return execute_values_query_inner(&q2, &p2);
    }

    // Apply WHERE filtering.
    // Pre-materialize IN subquery sets so each row filter doesn't re-execute them.
    let filtered: Vec<&Vec<QueryValue>> = if let Some(pred) = &q.where_ {
        let mut in_sets: Vec<std::collections::HashSet<String>> = Vec::new();
        materialize_in_subquery_sets(pred, &mut in_sets);
        if in_sets.is_empty() {
            qv_rows
                .iter()
                .filter(|row| eval_pred_on_row(pred, col_names, row) == Some(true))
                .collect()
        } else {
            qv_rows
                .iter()
                .filter(|row| {
                    let mut cursor = 0usize;
                    eval_pred_on_row_with_sets(pred, col_names, row, &in_sets, &mut cursor)
                        == Some(true)
                })
                .collect()
        }
    } else {
        qv_rows.iter().collect()
    };

    // Determine if this is an aggregate query.
    let is_aggregate = q
        .select
        .iter()
        .any(|s| matches!(s, SelectItem::Aggregate { .. }))
        // `SELECT k FROM t GROUP BY k` (no aggregate) still collapses the groups.
        || !q.group_by.is_empty();

    let is_star = q.select.len() == 1 && matches!(q.select[0], crate::query::ast::SelectItem::Star);

    // Determine output columns.  For SELECT *, expand to all source columns; for
    // an explicit SELECT list use query_columns() so naming is consistent with all
    // other code paths (in particular: single-hop table-qualified refs like `v.label`
    // strip the table prefix and become just `label`).
    let out_cols: Vec<QueryColumn> = if is_star {
        col_names
            .iter()
            .map(|c| QueryColumn { name: c.clone() })
            .collect()
    } else {
        use crate::query::execute::query_columns;
        query_columns(q)
    };

    // Project a single row according to the SELECT list (non-aggregate path).
    // `available_cols` is the slice of column names available in `row` at projection time.
    let project_row_with = |row: &[QueryValue], available_cols: &[String]| -> Vec<QueryValue> {
        if is_star {
            row.to_vec()
        } else {
            q.select
                .iter()
                .map(|item| match item {
                    SelectItem::Attr(crate::query::ast::Attr::Field(f)) => {
                        // OQL-61: qualified refs like `t.x` may not match when the
                        // join has flattened columns to bare names. Strip the table
                        // alias prefix and retry (mirrors eval_expr_on_row logic).
                        let bare = f.rsplit_once('.').map(|(_, col)| col).unwrap_or(f.as_str());
                        let pos = available_cols.iter().position(|c| c == f).or_else(|| {
                            if bare != f {
                                available_cols.iter().position(|c| c == bare)
                            } else {
                                None
                            }
                        });
                        pos.and_then(|p| row.get(p))
                            .cloned()
                            .unwrap_or(QueryValue::Null)
                    }
                    // OQL-61: `t.x` normalizes to RefPath{hops:["t"], tail:Field("x")} when
                    // the FROM alias is not stripped (VALUES queries have q.alias=None).
                    // A single-hop RefPath in a VALUES context is just a table-qualified
                    // column ref; look up the tail field name in the available columns.
                    SelectItem::Attr(crate::query::ast::Attr::RefPath { hops, tail, .. })
                        if hops.len() == 1 =>
                    {
                        if let crate::query::ast::Attr::Field(col) = tail.as_ref() {
                            let qualified = format!("{}.{}", hops[0], col);
                            available_cols
                                .iter()
                                .position(|c| *c == qualified)
                                .or_else(|| available_cols.iter().position(|c| c == col))
                                .and_then(|p| row.get(p))
                                .cloned()
                                .unwrap_or(QueryValue::Null)
                        } else {
                            QueryValue::Null
                        }
                    }
                    SelectItem::Expr(expr) => eval_expr_on_row(expr, available_cols, row),
                    SelectItem::Star => row.first().cloned().unwrap_or(QueryValue::Null),
                    _ => QueryValue::Null,
                })
                .collect()
        }
    };

    // Extract the aggregate argument value from a row.
    let agg_arg_value = |arg: &SelectItem, row: &Vec<QueryValue>| -> QueryValue {
        match arg {
            SelectItem::Star => QueryValue::Int(1),
            SelectItem::Attr(crate::query::ast::Attr::Field(f)) => {
                let pos = col_names.iter().position(|c| c == f).or_else(|| {
                    f.rsplit_once('.')
                        .and_then(|(_, bare)| col_names.iter().position(|c| c == bare))
                });
                match pos {
                    Some(pos) => row.get(pos).cloned().unwrap_or(QueryValue::Null),
                    None => QueryValue::Null,
                }
            }
            // `COUNT(v.tag)` / `SUM(v.k)` over a joined VALUES column: `v.tag` is a
            // one-hop path whose head is the VALUES alias.
            SelectItem::Attr(crate::query::ast::Attr::RefPath { hops, tail, .. })
                if hops.len() == 1 =>
            {
                match tail.as_ref() {
                    crate::query::ast::Attr::Field(col) => {
                        let qualified = format!("{}.{}", hops[0], col);
                        col_names
                            .iter()
                            .position(|c| *c == qualified)
                            .or_else(|| col_names.iter().position(|c| c == col))
                            .and_then(|p| row.get(p))
                            .cloned()
                            .unwrap_or(QueryValue::Null)
                    }
                    _ => QueryValue::Null,
                }
            }
            SelectItem::Expr(expr) => eval_expr_on_row(expr, col_names, row),
            _ => QueryValue::Null,
        }
    };

    let rows: Vec<Vec<QueryValue>> = if is_aggregate {
        // Compute aggregate row for a specific group of rows.
        // `group_key` is the pre-evaluated GROUP BY key for this group (parallel to q.group_by).
        let compute_agg_for_group = |group_rows: &[&Vec<QueryValue>],
                                     group_key: &[QueryValue]|
         -> Vec<QueryValue> {
            q.select
                .iter()
                .map(|item| match item {
                    SelectItem::Aggregate { func, arg, filter } => {
                        // Apply per-aggregate FILTER if present.
                        let vals: Vec<QueryValue> = group_rows
                            .iter()
                            .filter(|row| {
                                filter
                                    .as_ref()
                                    .map(|p| eval_pred_on_row(p, col_names, row) == Some(true))
                                    .unwrap_or(true)
                            })
                            .map(|row| agg_arg_value(arg, row))
                            .filter(|v| !matches!(v, QueryValue::Null))
                            .collect();
                        match func {
                            AggFunc::Count => QueryValue::Int(vals.len() as i64),
                            AggFunc::CountDistinct => {
                                let mut seen: HashSet<String> = HashSet::new();
                                let n = vals
                                    .iter()
                                    .filter(|v| seen.insert(canonical_key(v)))
                                    .count();
                                QueryValue::Int(n as i64)
                            }
                            AggFunc::Sum => {
                                // SUM over no numeric values is NULL (SQL semantics), not 0.
                                let vals: Vec<&QueryValue> = vals
                                    .iter()
                                    .filter(|v| {
                                        matches!(v, QueryValue::Int(_) | QueryValue::Float(_))
                                    })
                                    .collect();
                                if vals.is_empty() {
                                    QueryValue::Null
                                } else {
                                    // E-04: preserve Int type when all operands are Int.
                                    let all_int =
                                        vals.iter().all(|v| matches!(v, QueryValue::Int(_)));
                                    if all_int {
                                        let sum: i64 = vals
                                            .iter()
                                            .filter_map(|v| {
                                                if let QueryValue::Int(n) = v {
                                                    Some(*n)
                                                } else {
                                                    None
                                                }
                                            })
                                            .fold(0i64, i64::wrapping_add);
                                        QueryValue::Int(sum)
                                    } else {
                                        let sum = vals.iter().fold(0.0f64, |acc, v| match v {
                                            QueryValue::Int(n) => acc + *n as f64,
                                            QueryValue::Float(f) => acc + f,
                                            _ => acc,
                                        });
                                        QueryValue::Float(sum)
                                    }
                                }
                            }
                            AggFunc::Min => vals
                                .iter()
                                .min_by(|a, b| crate::query::execute::total_cmp_query_value(a, b))
                                .cloned()
                                .unwrap_or(QueryValue::Null),
                            AggFunc::Max => vals
                                .iter()
                                .max_by(|a, b| crate::query::execute::total_cmp_query_value(a, b))
                                .cloned()
                                .unwrap_or(QueryValue::Null),
                            AggFunc::Avg => {
                                let vals: Vec<&QueryValue> = vals
                                    .iter()
                                    .filter(|v| {
                                        matches!(v, QueryValue::Int(_) | QueryValue::Float(_))
                                    })
                                    .collect();
                                if vals.is_empty() {
                                    QueryValue::Null
                                } else {
                                    let sum = vals.iter().fold(0.0f64, |acc, v| match v {
                                        QueryValue::Int(n) => acc + *n as f64,
                                        QueryValue::Float(f) => acc + *f,
                                        _ => acc,
                                    });
                                    QueryValue::Float(sum / vals.len() as f64)
                                }
                            }
                            AggFunc::Stddev => {
                                let fvals: Vec<f64> = vals
                                    .iter()
                                    .filter_map(|v| match v {
                                        QueryValue::Int(n) => Some(*n as f64),
                                        QueryValue::Float(f) => Some(*f),
                                        _ => None,
                                    })
                                    .collect();
                                if fvals.is_empty() {
                                    QueryValue::Null
                                } else {
                                    let n = fvals.len() as f64;
                                    let mean = fvals.iter().sum::<f64>() / n;
                                    let variance = fvals
                                        .iter()
                                        .map(|v| {
                                            let d = *v - mean;
                                            d * d
                                        })
                                        .sum::<f64>()
                                        / n;
                                    QueryValue::Float(variance.sqrt())
                                }
                            }
                            AggFunc::Percentile(_) | AggFunc::Median => {
                                let p_val: u8 = match func {
                                    AggFunc::Percentile(p) => *p,
                                    _ => 50,
                                };
                                let mut fvals: Vec<f64> = vals
                                    .iter()
                                    .filter_map(|v| match v {
                                        QueryValue::Int(n) => Some(*n as f64),
                                        QueryValue::Float(f) => Some(*f),
                                        _ => None,
                                    })
                                    .collect();
                                if fvals.is_empty() {
                                    QueryValue::Null
                                } else {
                                    fvals.sort_by(|a, b| a.total_cmp(b));
                                    let n = fvals.len();
                                    if p_val == 50 && n % 2 == 0 {
                                        let mid = n / 2;
                                        QueryValue::Float((fvals[mid - 1] + fvals[mid]) / 2.0)
                                    } else {
                                        let rank =
                                            ((p_val as f64 / 100.0) * n as f64).ceil() as usize;
                                        let idx = rank.saturating_sub(1).min(n - 1);
                                        QueryValue::Float(fvals[idx])
                                    }
                                }
                            }
                        }
                    }
                    // Non-aggregate item in aggregate query: resolve from group key or row.
                    // Check if this select position aligns with a GROUP BY key.
                    SelectItem::Attr(crate::query::ast::Attr::Field(f)) => {
                        // First try GROUP BY key alignment by matching the field name.
                        let key_val =
                            q.group_by
                                .iter()
                                .zip(group_key.iter())
                                .find_map(|(gexpr, kv)| {
                                    if let crate::query::ast::Expr::Attr(
                                        crate::query::ast::Attr::Field(gf),
                                    ) = gexpr
                                    {
                                        if gf == f {
                                            return Some(kv.clone());
                                        }
                                    }
                                    None
                                });
                        if let Some(v) = key_val {
                            v
                        } else {
                            group_rows
                                .first()
                                .and_then(|row| {
                                    col_names
                                        .iter()
                                        .position(|c| c == f)
                                        .and_then(|pos| row.get(pos))
                                        .cloned()
                                })
                                .unwrap_or(QueryValue::Null)
                        }
                    }
                    // A path / other attribute (`v.tag`) in an aggregate query: the
                    // group key it equals, else its value on the group's first row.
                    SelectItem::Attr(a) => {
                        let expr = crate::query::ast::Expr::Attr(a.clone());
                        q.group_by
                            .iter()
                            .zip(group_key.iter())
                            .find_map(|(gexpr, kv)| (*gexpr == expr).then(|| kv.clone()))
                            .unwrap_or_else(|| {
                                group_rows
                                    .first()
                                    .map(|row| eval_expr_on_row(&expr, col_names, row))
                                    .unwrap_or(QueryValue::Null)
                            })
                    }
                    SelectItem::Expr(expr) => {
                        // Check if this expression matches any GROUP BY key exactly.
                        let key_val =
                            q.group_by
                                .iter()
                                .zip(group_key.iter())
                                .find_map(|(gexpr, kv)| {
                                    if gexpr == expr.as_ref() {
                                        Some(kv.clone())
                                    } else {
                                        None
                                    }
                                });
                        if let Some(v) = key_val {
                            v
                        } else {
                            group_rows
                                .first()
                                .map(|row| eval_expr_on_row(expr, col_names, row))
                                .unwrap_or(QueryValue::Null)
                        }
                    }
                    _ => QueryValue::Null,
                })
                .collect()
        };

        if q.group_by.is_empty() {
            // No GROUP BY: aggregate all filtered rows into a single output row.
            let agg_row = compute_agg_for_group(&filtered, &[]);
            if plan.limit == Some(0) {
                vec![]
            } else {
                vec![agg_row]
            }
        } else {
            // GROUP BY: partition filtered rows by key, then aggregate each group.
            // Use Vec<(String, ...)> to preserve insertion order.
            type GroupEntry<'a> = (String, Vec<QueryValue>, Vec<&'a Vec<QueryValue>>);
            let mut groups: Vec<GroupEntry> = Vec::new();
            let mut key_index: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for row in &filtered {
                let row: &Vec<QueryValue> = row;
                let key_vals: Vec<QueryValue> = q
                    .group_by
                    .iter()
                    .map(|e| eval_expr_on_row(e, col_names, row))
                    .collect();
                let key_str: String = key_vals
                    .iter()
                    .map(canonical_key)
                    .collect::<Vec<_>>()
                    .join("\x00");
                if let Some(&idx) = key_index.get(&key_str) {
                    groups[idx].2.push(row);
                } else {
                    let idx = groups.len();
                    key_index.insert(key_str, idx);
                    groups.push((String::new(), key_vals, vec![row]));
                }
            }
            let mut result_rows: Vec<Vec<QueryValue>> = Vec::new();
            for (_, key_vals, group_rows) in &groups {
                let agg_row = compute_agg_for_group(group_rows, key_vals);
                // Apply HAVING filter if present.
                if let Some(having) = &q.having {
                    use crate::query::execute::eval_having_term;
                    let like_regexes = std::collections::HashMap::new();
                    if !eval_having_term(having, &agg_row, key_vals, q, &out_cols, &like_regexes) {
                        continue;
                    }
                }
                result_rows.push(agg_row);
            }
            result_rows
        }
    } else {
        // Non-aggregate: project each filtered row.
        // OQL-68: when JOINs are present, defer projection to after the join so that
        // RHS columns are available for SELECT items; pre-project only when no joins.
        if plan.join_plans.is_empty() {
            filtered
                .iter()
                .map(|row| project_row_with(row, col_names))
                .collect()
        } else {
            // Pass through full VALUES rows; projection happens post-join below.
            filtered.iter().map(|row| (*row).clone()).collect()
        }
    };

    // Build an intermediate result (before JOINs, ORDER BY, and LIMIT).
    // When JOINs are present the intermediate uses the raw VALUES columns; projection
    // is applied after the join so that SELECT can reference RHS columns (OQL-68).
    let pre_join_cols: Vec<QueryColumn> = if plan.join_plans.is_empty() {
        out_cols.clone()
    } else {
        col_names
            .iter()
            .map(|c| QueryColumn { name: c.clone() })
            .collect()
    };
    let intermediate = QueryResult {
        name: String::new(),
        oql: String::new(),
        columns: pre_join_cols,
        rows,
        row_count: 0, // placeholder; will be recomputed after JOINs
        truncated: false,
        error: None,
        note: None,
        viz: None,
        elapsed_ms: None,
    };

    // Apply JOIN clauses (expands columns by appending RHS columns). VALUES-only
    // queries have no heap attributes, so the LHS attribute-alias map is empty.
    let mut joined = apply_joins_to_result(
        intermediate,
        &plan.join_plans,
        None,
        &std::collections::HashMap::new(),
    );

    // Source rows/columns kept for ORDER BY / window keys that are not output
    // columns (`ORDER BY d.v` where `v` is not selected, `OVER (ORDER BY LENGTH(t.k))`).
    let mut raw_cols: Vec<String> = joined.columns.iter().map(|c| c.name.clone()).collect();
    let mut raw_rows: Vec<Vec<QueryValue>> = Vec::new();
    if plan.join_plans.is_empty() && !is_aggregate {
        raw_cols = col_names.to_vec();
        raw_rows = filtered.iter().map(|r| (*r).clone()).collect();
    }
    // OQL-68: now that all columns from both sides are in `joined`, apply the SELECT
    // projection so that only the requested columns appear in the output.
    if !plan.join_plans.is_empty() {
        let all_col_names: Vec<String> = joined.columns.iter().map(|c| c.name.clone()).collect();
        raw_rows = joined.rows.clone();
        joined.rows = joined
            .rows
            .iter()
            .map(|row| project_row_with(row, &all_col_names))
            .collect();
        joined.columns = out_cols.clone();
    }

    // Apply ORDER BY / window functions. Keys that are not output columns are
    // evaluated against the source rows.
    let keys_resolved = q
        .order_by
        .as_ref()
        .is_none_or(|ob| resolve_order_by_keys(q, &joined.columns, ob).len() == ob.keys.len());
    let has_window = q
        .select
        .iter()
        .any(|it| matches!(it, SelectItem::Window { .. }));
    if raw_rows.len() == joined.rows.len() && (!keys_resolved || has_window) && !raw_rows.is_empty()
    {
        values_windows_and_sort(q, &mut joined, &raw_cols, &raw_rows);
    } else {
        if let Some(order_by) = &q.order_by {
            let keys = resolve_order_by_keys(q, &joined.columns, order_by);
            sort_rows_by_columns(&mut joined.rows, &keys);
        }
        // Window functions (ROW_NUMBER, RANK, etc.) need the sorted result.
        crate::query::execute::apply_window_functions(&mut joined.rows, &joined.columns, q, 0, &[]);
    }

    // E-05: SELECT DISTINCT on VALUES — deduplicate before OFFSET/LIMIT so that
    // the caller gets unique rows even on a VALUES-only short-circuit path.
    if q.distinct {
        let mut seen: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(joined.rows.len());
        joined.rows.retain(|row| {
            let key: String = row
                .iter()
                .map(canonical_key)
                .collect::<Vec<_>>()
                .join("\x00");
            seen.insert(key)
        });
    }

    // Apply OFFSET first, then LIMIT (OQL-55: pre-OFFSET rows were returned).
    if let Some(off) = q.offset {
        let n = off as usize;
        if n > 0 {
            let drop = n.min(joined.rows.len());
            joined.rows.drain(..drop);
        }
    }
    let truncated = if let Some(lim) = q.limit {
        if joined.rows.len() > lim as usize {
            joined.rows.truncate(lim as usize);
            true
        } else {
            false
        }
    } else {
        false
    };

    let row_count = joined.rows.len() as u64;
    QueryResult {
        name: String::new(),
        oql: String::new(),
        columns: joined.columns,
        rows: joined.rows,
        row_count,
        truncated,
        error: None,
        note: None,
        viz: None,
        elapsed_ms: None,
    }
}

/// True when a FROM-subquery outer query can be evaluated directly against the
/// inner result rows (projected columns only), without a heap rescan.
pub(crate) fn can_run_from_subquery_projected_rows(q: &Query) -> bool {
    use crate::query::ast::{Attr, Expr, Predicate, SelectItem};

    fn attr_is_row_attr(a: &Attr) -> bool {
        match a {
            Attr::Field(_) => true,
            // `t.col` (one hop) and the zero-hop form a plain field is lowered to
            // next to a path in the same predicate are both just columns of the row.
            Attr::RefPath { hops, tail, .. } => {
                hops.len() <= 1 && matches!(tail.as_ref(), Attr::Field(_))
            }
            Attr::ToHex(inner) => expr_is_row_expr(inner),
            Attr::ArrayIndex { .. } | Attr::ArraySlice { .. } => false,
            _ => false,
        }
    }

    fn expr_is_row_expr(e: &Expr) -> bool {
        match e {
            Expr::Attr(a) => attr_is_row_attr(a),
            Expr::Lit(_) => true,
            Expr::Binary { lhs, rhs, .. } => expr_is_row_expr(lhs) && expr_is_row_expr(rhs),
            Expr::Unary { arg, .. } => expr_is_row_expr(arg),
            Expr::Method { receiver, args, .. } => {
                expr_is_row_expr(receiver) && args.iter().all(expr_is_row_expr)
            }
            Expr::Aggregate { arg, .. } => select_item_is_row_item(arg),
            Expr::Case { branches, else_ } => {
                branches
                    .iter()
                    .all(|(p, t)| pred_is_row_pred(p) && expr_is_row_expr(t))
                    && else_.as_ref().is_none_or(|e| expr_is_row_expr(e))
            }
            Expr::Coalesce(args) => args.iter().all(expr_is_row_expr),
            Expr::NullIf { lhs, rhs } => expr_is_row_expr(lhs) && expr_is_row_expr(rhs),
            Expr::Cast { expr, .. } => expr_is_row_expr(expr),
        }
    }

    fn pred_is_row_pred(p: &Predicate) -> bool {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                pred_is_row_pred(a) && pred_is_row_pred(b)
            }
            Predicate::Not(a) => pred_is_row_pred(a),
            Predicate::Compare { lhs, rhs, .. } => expr_is_row_expr(lhs) && expr_is_row_expr(rhs),
            Predicate::Bool(_) => true,
            // Subqueries/instanceof are heap-context semantics.
            Predicate::InSubquery { .. } | Predicate::Exists { .. } | Predicate::InstanceOf(_) => {
                false
            }
        }
    }

    fn select_item_is_row_item(it: &SelectItem) -> bool {
        match it {
            SelectItem::Star => true,
            SelectItem::Attr(a) => attr_is_row_attr(a),
            SelectItem::Expr(e) => expr_is_row_expr(e),
            SelectItem::Aggregate { arg, filter, .. } => {
                select_item_is_row_item(arg) && filter.as_ref().is_none_or(pred_is_row_pred)
            }
            SelectItem::Window { arg, over, .. } => {
                arg.as_ref().is_none_or(|e| expr_is_row_expr(e))
                    && over.partition_by.iter().all(expr_is_row_expr)
                    && over.order_by.iter().all(|(e, _)| expr_is_row_expr(e))
            }
            SelectItem::Path { .. } | SelectItem::ToString(_) | SelectItem::Jsonify { .. } => false,
        }
    }

    q.select.iter().all(select_item_is_row_item)
        && q.where_.as_ref().is_none_or(pred_is_row_pred)
        && q.group_by.iter().all(expr_is_row_expr)
        && q.having.as_ref().is_none_or(pred_is_row_pred)
        && q.order_by
            .as_ref()
            .is_none_or(|ob| ob.keys.iter().all(|(e, _)| expr_is_row_expr(e)))
}

fn query_value_to_value(v: &QueryValue) -> crate::query::ast::Value {
    match v {
        QueryValue::Int(n) => crate::query::ast::Value::Int(*n),
        QueryValue::Float(f) => crate::query::ast::Value::Float(*f),
        QueryValue::Str(s) => crate::query::ast::Value::Str(s.clone()),
        QueryValue::Bool(b) => crate::query::ast::Value::Bool(*b),
        QueryValue::Null => crate::query::ast::Value::Null,
        // Preserve object identity as a self-contained token in row-context execution.
        QueryValue::ObjRef { index, class, addr } => {
            crate::query::ast::Value::Str(ref_token(*index, class, *addr))
        }
    }
}

/// Run `q`'s select list / WHERE / GROUP BY / HAVING / ORDER BY over the rows of `source` (the
/// expanded `FROM ENTRIES` rows), keeping the source's note and truncation flag.
pub(crate) fn run_rows_query(q: &Query, plan: &QueryPlan, source: &QueryResult) -> QueryResult {
    let mut out = run_from_subquery_projected_rows(q, plan, source);
    out.name = source.name.clone();
    out.truncated |= source.truncated;
    if out.note.is_none() {
        out.note = source.note.clone();
    }
    out
}

fn run_from_subquery_projected_rows(
    outer_q: &Query,
    outer_plan: &QueryPlan,
    inner_result: &QueryResult,
) -> QueryResult {
    use crate::query::ast::FromSource;

    if let Some(err) = &inner_result.error {
        return QueryResult {
            name: outer_q.from.class_name().to_string(),
            oql: String::new(),
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            truncated: false,
            error: Some(format!("inner subquery failed: {err}")),
            note: None,
            viz: None,
            elapsed_ms: None,
        };
    }

    let columns: Vec<String> = inner_result
        .columns
        .iter()
        .map(|c| c.name.clone())
        .collect();
    // Object references travel through the row engine as identity tokens (strings that
    // compare, group and sort by object and are ignored by SUM/AVG); `execute_values_query`
    // turns them back into `Class@addr` in its output.
    let value_rows: Vec<Vec<crate::query::ast::Value>> = inner_result
        .rows
        .iter()
        .map(|r| r.iter().map(query_value_to_value).collect())
        .collect();

    let mut qv = outer_q.clone();
    let alias = qv
        .alias
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "subq".to_string());
    qv.from = FromSource::Values {
        rows: value_rows,
        alias,
        columns,
    };
    qv.alias = None;
    // OFFSET is dropped (and the LIMIT re-applied) by `collapse_union_results`;
    // applying it here as well skipped the rows twice. Over-collect like the
    // late stages do: LIMIT becomes limit + offset, OFFSET is cleared.
    if let Some(off) = qv.offset.take() {
        qv.limit = qv.limit.map(|l| l.saturating_add(off));
    }
    let mut plan = outer_plan.clone();
    if let Some(off) = outer_q.offset {
        plan.limit = plan.limit.map(|l| l.saturating_add(off));
    }

    execute_values_query(&qv, &plan)
}

/// Prefix of the string token that stands for an object reference inside the row engine.
const REF_TOKEN: &str = "\u{1}ref:";

/// `\u{1}ref:<index, 20 digits>|<addr hex or ->|<class>`: self-contained, and ordered by index.
fn ref_token(index: u64, class: &str, addr: Option<u64>) -> String {
    let a = addr.map(|a| format!("{a:x}")).unwrap_or_else(|| "-".into());
    format!("{REF_TOKEN}{index:020}|{a}|{class}")
}

fn parse_ref_token(s: &str) -> Option<QueryValue> {
    let rest = s.strip_prefix(REF_TOKEN)?;
    let (idx, rest) = rest.split_once('|')?;
    let (addr, class) = rest.split_once('|')?;
    Some(QueryValue::ObjRef {
        index: idx.parse().ok()?,
        class: class.to_string(),
        addr: if addr == "-" {
            None
        } else {
            u64::from_str_radix(addr, 16).ok()
        },
    })
}

/// Turn the identity tokens of [`REF_TOKEN`] in `out` back into object references.
fn restore_object_refs(out: &mut QueryResult) {
    if out.error.is_some() {
        return;
    }
    for row in out.rows.iter_mut() {
        for cell in row.iter_mut() {
            if let QueryValue::Str(s) = cell {
                if let Some(v) = parse_ref_token(s) {
                    *cell = v;
                }
            }
        }
    }
}

/// Evaluate an `Expr` against a VALUES row. Handles literals, field refs,
/// unary ops, binary arith, comparisons, and string methods. Returns `Null`
/// for unsupported expression types (e.g. heap attrs, subqueries).
/// True if `expr` references a column qualified by `alias` (e.g. `v.id` when
/// `alias == "v"`). Used to detect a JOIN `ON` written with the JOIN-side on the
/// LEFT (`ON v.id = 1`) so the sides can be swapped to the conventional
/// `<from-side> = <join-side>` orientation.
pub(crate) fn expr_references_alias(expr: &crate::query::ast::Expr, alias: &str) -> bool {
    use crate::query::ast::{Attr, Expr};
    match expr {
        Expr::Attr(Attr::Field(f)) => {
            f == alias
                || f.strip_prefix(alias)
                    .is_some_and(|rest| rest.starts_with('.'))
        }
        Expr::Attr(Attr::RefPath { hops, .. }) => hops.first().is_some_and(|h| h == alias),
        Expr::Unary { arg, .. } => expr_references_alias(arg, alias),
        Expr::Binary { lhs, rhs, .. } => {
            expr_references_alias(lhs, alias) || expr_references_alias(rhs, alias)
        }
        Expr::Method { receiver, args, .. } => {
            expr_references_alias(receiver, alias)
                || args.iter().any(|a| expr_references_alias(a, alias))
        }
        Expr::Coalesce(args) => args.iter().any(|a| expr_references_alias(a, alias)),
        Expr::NullIf { lhs, rhs } => {
            expr_references_alias(lhs, alias) || expr_references_alias(rhs, alias)
        }
        Expr::Cast { expr, .. } => expr_references_alias(expr, alias),
        Expr::Case { branches, else_ } => {
            branches
                .iter()
                .any(|(_, t)| expr_references_alias(t, alias))
                || else_
                    .as_ref()
                    .is_some_and(|e| expr_references_alias(e, alias))
        }
        _ => false,
    }
}

/// Resolve the LEFT side of a JOIN `ON` condition against a LHS row. A bare
/// heap attribute (`@objectId`, `@usedHeapSize`, …) referenced in `ON` does not
/// have a matching projected column name when the SELECT list aliases it (e.g.
/// `SELECT s.@objectId AS id … ON s.@objectId = v.id`), so it is resolved here
/// via the alias map built from the SELECT list before falling back to the
/// generic name lookup. Everything else delegates to [`eval_expr_on_row`].
/// The FROM-side expression of each JOIN's `ON` (after the same side swap
/// `apply_joins_to_result` performs).
pub(crate) fn join_lhs_exprs(
    joins: &[crate::query::plan::JoinPlan],
) -> Vec<&crate::query::ast::Expr> {
    joins
        .iter()
        .map(|j| {
            if expr_references_alias(&j.on.lhs, j.source.alias()) {
                &j.on.rhs
            } else {
                &j.on.lhs
            }
        })
        .collect()
}

/// Name of the hidden result column that carries a JOIN key the SELECT list
/// does not project (late-phase queries append it so the join can match).
pub(crate) fn join_key_column(e: &crate::query::ast::Expr) -> String {
    format!("__join:{}", crate::query::execute::expr_name(e))
}

fn resolve_join_lhs(
    expr: &crate::query::ast::Expr,
    col_names: &[String],
    row: &[crate::query::model::QueryValue],
    attr_map: &std::collections::HashMap<String, usize>,
) -> crate::query::model::QueryValue {
    let hidden = join_key_column(expr);
    if let Some(p) = col_names.iter().position(|c| *c == hidden) {
        if let Some(v) = row.get(p) {
            return v.clone();
        }
    }
    if let crate::query::ast::Expr::Attr(attr) = expr {
        if !matches!(attr, crate::query::ast::Attr::Field(_)) {
            let name = crate::query::execute::attr_name(attr);
            if let Some(&pos) = attr_map.get(&name) {
                if let Some(v) = row.get(pos) {
                    return v.clone();
                }
            }
        }
    }
    // A plain field key (`ON i.qty = v.k`) whose column was projected under an
    // alias (`SELECT i.qty AS q`) has no column named like the field: resolve
    // it through the SELECT-list map instead of reading Null (which dropped
    // every row of an INNER JOIN).
    if let crate::query::ast::Expr::Attr(crate::query::ast::Attr::Field(f)) = expr {
        let bare = f.rsplit_once('.').map(|(_, col)| col).unwrap_or(f.as_str());
        let present = col_names.iter().any(|c| c == f || c == bare);
        if !present {
            if let Some(&pos) = attr_map.get(f).or_else(|| attr_map.get(bare)) {
                if let Some(v) = row.get(pos) {
                    return v.clone();
                }
            }
        }
    }
    eval_expr_on_row(expr, col_names, row)
}

pub(crate) fn eval_expr_on_row(
    expr: &crate::query::ast::Expr,
    col_names: &[String],
    row: &[crate::query::model::QueryValue],
) -> crate::query::model::QueryValue {
    use crate::query::ast::{Attr, Expr, Value};
    use crate::query::execute::{arith, unary};
    use crate::query::model::QueryValue;
    match expr {
        Expr::Lit(v) => match v {
            Value::Int(n) => QueryValue::Int(*n),
            Value::Float(f) => QueryValue::Float(*f),
            Value::Str(s) => QueryValue::Str(s.clone()),
            Value::Bool(b) => QueryValue::Bool(*b),
            Value::Null => QueryValue::Null,
        },
        Expr::Attr(Attr::Field(f)) => {
            // OQL-61: qualified column refs like `t.x` store the full dotted name;
            // strip the table alias prefix so they resolve against the projected column.
            let bare = f.rsplit_once('.').map(|(_, col)| col).unwrap_or(f.as_str());
            let lookup = if let Some(pos) = col_names.iter().position(|c| c == f) {
                Some(pos)
            } else if bare != f {
                col_names.iter().position(|c| c == bare)
            } else {
                None
            };
            lookup
                .and_then(|pos| row.get(pos))
                .cloned()
                .unwrap_or(QueryValue::Null)
        }
        // A plain field lowered to a zero-hop path (mixed with a path in one
        // expression): it is just a column of the row.
        Expr::Attr(Attr::RefPath { hops, tail, .. }) if hops.is_empty() => {
            if let Attr::Field(f) = tail.as_ref() {
                col_names
                    .iter()
                    .position(|c| c == f)
                    .and_then(|pos| row.get(pos))
                    .cloned()
                    .unwrap_or(QueryValue::Null)
            } else {
                QueryValue::Null
            }
        }
        // `col = "text"` / `col LIKE "text"` is promoted at parse time to the
        // decoded-String path `RefPath{hops:[col], tail: ToString}` (a heap
        // String field). In a projected-row context (virtual table, VALUES,
        // JOIN rows) the column already holds the text: read it.
        Expr::Attr(Attr::RefPath { hops, tail, .. })
            if hops.len() == 1 && matches!(tail.as_ref(), Attr::ToString(_)) =>
        {
            eval_expr_on_row(&Expr::Attr(Attr::Field(hops[0].clone())), col_names, row)
        }
        Expr::Attr(Attr::RefPath { hops, tail, .. }) if hops.len() == 1 => {
            // OQL-61: in a projected-row context (VALUES / JOIN / virtual-table
            // rows) a SINGLE-hop `t.col` RefPath is table qualification, not a
            // heap walk: resolve the tail field against the projected columns.
            // Previously this fell to `_ => Null`, silently dropping rows whose
            // WHERE used an alias-qualified virtual-table column.
            if let Attr::Field(f) = tail.as_ref() {
                let bare = f.rsplit_once('.').map(|(_, col)| col).unwrap_or(f.as_str());
                // `v.tag`: a JOIN column that collides with an output column is
                // stored qualified (`v.tag`); prefer it over the bare name.
                let qualified = format!("{}.{}", hops[0], f);
                let lookup = if let Some(pos) = col_names.iter().position(|c| *c == qualified) {
                    Some(pos)
                } else if let Some(pos) = col_names.iter().position(|c| c == f) {
                    Some(pos)
                } else if bare != f {
                    col_names.iter().position(|c| c == bare)
                } else {
                    None
                };
                lookup
                    .and_then(|pos| row.get(pos))
                    .cloned()
                    .unwrap_or(QueryValue::Null)
            } else {
                QueryValue::Null
            }
        }
        Expr::Unary { op, arg } => {
            let v = eval_expr_on_row(arg, col_names, row);
            unary(*op, &v)
        }
        Expr::Binary { op, lhs, rhs } => {
            let lv = eval_expr_on_row(lhs, col_names, row);
            let rv = eval_expr_on_row(rhs, col_names, row);
            arith(&lv, *op, &rv)
        }
        Expr::Method {
            receiver,
            name,
            args,
        } => {
            let recv_val = eval_expr_on_row(receiver, col_names, row);
            eval_method_on_qv(&recv_val, name, args, col_names, row)
        }
        // OQL-66: COALESCE in JOIN ON must evaluate properly.
        Expr::Coalesce(args) => {
            for arg in args {
                let v = eval_expr_on_row(arg, col_names, row);
                if !matches!(v, QueryValue::Null) {
                    return v;
                }
            }
            QueryValue::Null
        }
        Expr::NullIf { lhs, rhs } => {
            let lv = eval_expr_on_row(lhs, col_names, row);
            let rv = eval_expr_on_row(rhs, col_names, row);
            if crate::query::execute::qv_value_eq_pub(&lv, &rv) {
                QueryValue::Null
            } else {
                lv
            }
        }
        Expr::Cast { expr, target } => {
            let v = eval_expr_on_row(expr, col_names, row);
            crate::query::execute::cast_query_value(v, *target)
        }
        Expr::Case { branches, else_ } => {
            for (pred, then_expr) in branches {
                if eval_pred_on_row(pred, col_names, row) == Some(true) {
                    return eval_expr_on_row(then_expr, col_names, row);
                }
            }
            else_
                .as_ref()
                .map(|e| eval_expr_on_row(e, col_names, row))
                .unwrap_or(QueryValue::Null)
        }
        // Unsupported (heap attrs, subqueries, etc.) → Null.
        _ => QueryValue::Null,
    }
}

/// Dispatch a method call on a `QueryValue` for use in VALUES query evaluation.
fn eval_method_on_qv(
    recv: &crate::query::model::QueryValue,
    name: &str,
    args: &[crate::query::ast::Expr],
    col_names: &[String],
    row: &[crate::query::model::QueryValue],
) -> crate::query::model::QueryValue {
    use crate::query::model::QueryValue;
    let name = name.to_ascii_lowercase();
    // `concat` stringifies a non-string receiver (Int/Float/Bool), matching the
    // heap-scan executor. SQL CONCAT skips NULL args.
    if name == "concat" {
        let mut result = match recv {
            QueryValue::Str(s) => s.clone(),
            QueryValue::Int(i) => i.to_string(),
            QueryValue::Float(f) => f.to_string(),
            QueryValue::Bool(b) => b.to_string(),
            QueryValue::Null => String::new(),
            _ => return QueryValue::Null,
        };
        for arg_expr in args {
            match eval_expr_on_row(arg_expr, col_names, row) {
                QueryValue::Str(s) => result.push_str(&s),
                QueryValue::Int(n) => result.push_str(&n.to_string()),
                QueryValue::Float(f) => result.push_str(&f.to_string()),
                QueryValue::Bool(b) => result.push_str(&b.to_string()),
                QueryValue::Null => {}
                _ => {}
            }
        }
        return QueryValue::Str(result);
    }
    match recv {
        QueryValue::Str(s) => match name.as_str() {
            "lower" => QueryValue::Str(s.to_lowercase()),
            "upper" => QueryValue::Str(s.to_uppercase()),
            "trim" => QueryValue::Str(s.trim().to_string()),
            "ltrim" => QueryValue::Str(s.trim_start().to_string()),
            "rtrim" => QueryValue::Str(s.trim_end().to_string()),
            "length" | "strlen" => QueryValue::Int(s.chars().count() as i64),
            "contains" if args.len() == 1 => {
                let arg = eval_expr_on_row(&args[0], col_names, row);
                match arg {
                    QueryValue::Str(pat) => QueryValue::Bool(s.contains(pat.as_str())),
                    _ => QueryValue::Null,
                }
            }
            "startswith" if args.len() == 1 => {
                let arg = eval_expr_on_row(&args[0], col_names, row);
                match arg {
                    QueryValue::Str(pat) => QueryValue::Bool(s.starts_with(pat.as_str())),
                    _ => QueryValue::Null,
                }
            }
            "endswith" if args.len() == 1 => {
                let arg = eval_expr_on_row(&args[0], col_names, row);
                match arg {
                    QueryValue::Str(pat) => QueryValue::Bool(s.ends_with(pat.as_str())),
                    _ => QueryValue::Null,
                }
            }
            "substr" | "substring" => {
                // SQL SUBSTR is 1-based; match the heap-scan executor's semantics.
                let start_val = args.first().map(|a| eval_expr_on_row(a, col_names, row));
                let len_val = args.get(1).map(|a| eval_expr_on_row(a, col_names, row));
                let start_char = match start_val {
                    Some(QueryValue::Int(n)) => (n.max(1) - 1) as usize,
                    _ => return QueryValue::Null,
                };
                if matches!(&len_val, Some(QueryValue::Int(n)) if *n < 0) {
                    return QueryValue::Null; // negative length: NULL on every path
                }
                let chars: Vec<char> = s.chars().collect();
                if start_char >= chars.len() {
                    return QueryValue::Str(String::new());
                }
                let result = match len_val {
                    Some(QueryValue::Int(n)) if n >= 0 => {
                        let end = (start_char + n as usize).min(chars.len());
                        chars[start_char..end].iter().collect()
                    }
                    None => chars[start_char..].iter().collect(),
                    _ => return QueryValue::Null,
                };
                QueryValue::Str(result)
            }
            "replace" if args.len() == 2 => {
                let pat = eval_expr_on_row(&args[0], col_names, row);
                let rep = eval_expr_on_row(&args[1], col_names, row);
                match (pat, rep) {
                    (QueryValue::Str(p), QueryValue::Str(r)) => {
                        QueryValue::Str(s.replace(p.as_str(), r.as_str()))
                    }
                    _ => QueryValue::Null,
                }
            }
            _ => QueryValue::Null,
        },
        _ => QueryValue::Null,
    }
}

/// Walk a predicate tree in DFS order and materialize each `InSubquery` inner
/// by planning and executing the inner query inline. Returns one `HashSet<String>`
/// per `InSubquery` node (in DFS encounter order), keyed by the first column's
/// canonical string representation. Used by `execute_values_query` so that
/// `WHERE id IN (SELECT ...)` filters correctly even on a pure VALUES source.
fn materialize_in_subquery_sets(
    pred: &crate::query::ast::Predicate,
    out: &mut Vec<std::collections::HashSet<String>>,
) {
    use crate::query::ast::Predicate;
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            materialize_in_subquery_sets(a, out);
            materialize_in_subquery_sets(b, out);
        }
        Predicate::Not(inner) => materialize_in_subquery_sets(inner, out),
        Predicate::InSubquery { inner, .. } => {
            // Plan and execute the inner query as a VALUES or heap query.
            let inner_result = match crate::query::plan::plan_query(inner, 1) {
                Ok(inner_plan) => {
                    if matches!(inner.from, crate::query::ast::FromSource::Values { .. }) {
                        execute_values_query(inner, &inner_plan)
                    } else {
                        // Inner is a heap query — can't execute without a dump path;
                        // return an empty set (no rows will match). The caller already
                        // falls through to the heap-scan path for heap IN subqueries.
                        crate::query::model::QueryResult {
                            name: String::new(),
                            oql: String::new(),
                            columns: Vec::new(),
                            rows: Vec::new(),
                            row_count: 0,
                            truncated: false,
                            error: None,
                            note: None,
                            viz: None,
                            elapsed_ms: None,
                        }
                    }
                }
                Err(_) => crate::query::model::QueryResult {
                    name: String::new(),
                    oql: String::new(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    row_count: 0,
                    truncated: false,
                    error: None,
                    note: None,
                    viz: None,
                    elapsed_ms: None,
                },
            };
            let set: std::collections::HashSet<String> = inner_result
                .rows
                .iter()
                .filter_map(|row| row.first())
                .map(crate::query::execute::canonical_distinct_key_pub)
                .collect();
            out.push(set);
        }
        _ => {}
    }
}

/// Evaluate a predicate against a VALUES row using precomputed IN-subquery sets.
/// `in_sets` is a slice of sets (one per `InSubquery` node, DFS order).
/// `in_cursor` is a mutable index into `in_sets`.
fn eval_pred_on_row_with_sets(
    pred: &crate::query::ast::Predicate,
    col_names: &[String],
    row: &[crate::query::model::QueryValue],
    in_sets: &[std::collections::HashSet<String>],
    in_cursor: &mut usize,
) -> Option<bool> {
    use crate::query::ast::{Attr, Predicate};
    use crate::query::execute::{canonical_distinct_key_pub as canonical_key, compare_values_3vl};
    match pred {
        Predicate::And(a, b) => {
            match eval_pred_on_row_with_sets(a, col_names, row, in_sets, in_cursor) {
                Some(false) => Some(false),
                Some(true) => eval_pred_on_row_with_sets(b, col_names, row, in_sets, in_cursor),
                None => match eval_pred_on_row_with_sets(b, col_names, row, in_sets, in_cursor) {
                    Some(false) => Some(false),
                    _ => None,
                },
            }
        }
        Predicate::Or(a, b) => {
            match eval_pred_on_row_with_sets(a, col_names, row, in_sets, in_cursor) {
                Some(true) => Some(true),
                Some(false) => eval_pred_on_row_with_sets(b, col_names, row, in_sets, in_cursor),
                None => match eval_pred_on_row_with_sets(b, col_names, row, in_sets, in_cursor) {
                    Some(true) => Some(true),
                    _ => None,
                },
            }
        }
        Predicate::Not(inner) => {
            eval_pred_on_row_with_sets(inner, col_names, row, in_sets, in_cursor).map(|v| !v)
        }
        Predicate::Compare { lhs, op, rhs } => {
            let lv = eval_expr_on_row(lhs, col_names, row);
            let rv = eval_expr_on_row(rhs, col_names, row);
            compare_values_3vl(&lv, *op, &rv, None)
        }
        Predicate::InSubquery { lhs, .. } => {
            let idx = *in_cursor;
            *in_cursor += 1;
            let set = in_sets.get(idx)?;
            // Resolve the LHS column value.
            let lhs_val = match lhs {
                Attr::Field(f) => {
                    let bare = f.rsplit_once('.').map(|(_, c)| c).unwrap_or(f.as_str());
                    col_names
                        .iter()
                        .position(|c| c == bare)
                        .and_then(|i| row.get(i))
                        .cloned()
                        .unwrap_or(crate::query::model::QueryValue::Null)
                }
                _ => crate::query::model::QueryValue::Null,
            };
            Some(set.contains(&canonical_key(&lhs_val)))
        }
        Predicate::Bool(b) => Some(*b),
        // Unsupported in VALUES row-mode (e.g. INSTANCEOF/EXISTS) is UNKNOWN,
        // so WHERE correctly excludes the row instead of silently including it.
        _ => None,
    }
}

/// Evaluate a predicate against a VALUES row using three-valued logic:
/// `Some(true)`/`Some(false)` are definite; `None` is UNKNOWN (a NULL comparison).
/// The WHERE filter treats UNKNOWN as "not matching", so `NULL != 1` and
/// `NOT (NULL = 2)` correctly exclude the NULL row.
pub(crate) fn eval_pred_on_row(
    pred: &crate::query::ast::Predicate,
    col_names: &[String],
    row: &[crate::query::model::QueryValue],
) -> Option<bool> {
    use crate::query::ast::Predicate;
    use crate::query::execute::compare_values_3vl;
    match pred {
        Predicate::And(a, b) => match eval_pred_on_row(a, col_names, row) {
            Some(false) => Some(false),
            Some(true) => eval_pred_on_row(b, col_names, row),
            None => match eval_pred_on_row(b, col_names, row) {
                Some(false) => Some(false),
                _ => None,
            },
        },
        Predicate::Or(a, b) => match eval_pred_on_row(a, col_names, row) {
            Some(true) => Some(true),
            Some(false) => eval_pred_on_row(b, col_names, row),
            None => match eval_pred_on_row(b, col_names, row) {
                Some(true) => Some(true),
                _ => None,
            },
        },
        Predicate::Not(inner) => eval_pred_on_row(inner, col_names, row).map(|v| !v),
        Predicate::Compare { lhs, op, rhs } => {
            let lv = eval_expr_on_row(lhs, col_names, row);
            let rv = eval_expr_on_row(rhs, col_names, row);
            compare_values_3vl(&lv, *op, &rv, None)
        }
        Predicate::Bool(b) => Some(*b),
        // Unsupported in VALUES row-mode (e.g. INSTANCEOF/IN-subquery/EXISTS)
        // is UNKNOWN, so WHERE correctly excludes those rows.
        _ => None,
    }
}

/// Materialise a JOIN RHS source into `(column_names, rows)`.
fn materialise_join_source(
    source: &crate::query::ast::JoinSource,
    graph: Option<&crate::pass2::Graph>,
) -> (Vec<String>, Vec<Vec<crate::query::model::QueryValue>>) {
    use crate::query::ast::{JoinSource, Value};
    use crate::query::model::QueryValue;
    let value_to_qv = |v: &Value| -> QueryValue {
        match v {
            Value::Int(n) => QueryValue::Int(*n),
            Value::Float(f) => QueryValue::Float(*f),
            Value::Str(s) => QueryValue::Str(s.clone()),
            Value::Bool(b) => QueryValue::Bool(*b),
            Value::Null => QueryValue::Null,
        }
    };
    match source {
        JoinSource::Values { rows, columns, .. } => {
            let mat_rows: Vec<Vec<QueryValue>> = rows
                .iter()
                .map(|row| row.iter().map(&value_to_qv).collect())
                .collect();
            (columns.clone(), mat_rows)
        }
        JoinSource::VirtualTable { name, .. } => {
            let Some(g) = graph else {
                return (Vec::new(), Vec::new());
            };
            // Raw (slash-separated) names from a scan graph must be shown in the
            // dotted display form `classof(x)` uses, or `JOIN __classes__ ON
            // classof(x) = c.class_name` matches nothing (idempotent on the
            // already-pretty names of the escalated pipeline).
            let pretty_names: Vec<String> = g
                .class_names
                .iter()
                .map(|n| crate::report::pretty_class_name(n))
                .collect();
            let data = crate::query::vtable::VTableData {
                n: g.n,
                class_names: &pretty_names,
                class_idx: &g.class_idx,
                shallow: &g.shallow,
                retained: &g.retained,
                gc_root_indices: &g.gc_root_indices,
                gc_root_types: &g.gc_root_types,
                thread_stacks: &g.thread_stacks,
                thread_props: &g.thread_props,
            };
            crate::query::vtable::materialise(name, &data).unwrap_or((Vec::new(), Vec::new()))
        }
        // Subquery JOINs not yet supported; return empty (no crash).
        JoinSource::Subquery { .. } => (Vec::new(), Vec::new()),
    }
}

/// Apply JOIN clauses to a materialized LHS result, returning the new (expanded)
/// result. Each JOIN appends columns from the RHS to each LHS row.
///
/// For INNER JOIN: rows with no RHS match are dropped.
/// For LEFT JOIN: rows with no RHS match get Null for all RHS columns.
pub fn apply_joins_to_result(
    mut result: crate::query::model::QueryResult,
    joins: &[crate::query::plan::JoinPlan],
    graph: Option<&crate::pass2::Graph>,
    lhs_attr_map: &std::collections::HashMap<String, usize>,
) -> crate::query::model::QueryResult {
    use crate::query::model::{QueryColumn, QueryValue};
    if joins.is_empty() {
        return result;
    }
    for join_plan in joins {
        let (rhs_cols, rhs_rows) = materialise_join_source(&join_plan.source, graph);
        if rhs_cols.is_empty() {
            // Unsupported source type or empty — for INNER JOIN filter everything out,
            // for LEFT JOIN keep LHS unchanged (append all Nulls).
            match join_plan.kind {
                crate::query::ast::JoinKind::Inner => {
                    result.rows.clear();
                    result.row_count = 0;
                }
                crate::query::ast::JoinKind::Left => {
                    // No columns to append — leave rows unchanged.
                }
            }
            continue;
        }

        // Get current LHS column names (for ON evaluation).
        let lhs_col_names: Vec<String> = result.columns.iter().map(|c| c.name.clone()).collect();

        // A JOIN `ON` is conventionally written `<from-side> = <join-side>`. If the
        // user wrote it reversed (`ON v.id = 1` — the JOIN alias on the LEFT), swap
        // the two sides so the LHS expression still evaluates against the FROM-side
        // row and the RHS against the JOIN-side row.
        let join_alias = join_plan.source.alias().to_string();
        let (on_lhs, on_rhs) = if expr_references_alias(&join_plan.on.lhs, &join_alias) {
            (&join_plan.on.rhs, &join_plan.on.lhs)
        } else {
            (&join_plan.on.lhs, &join_plan.on.rhs)
        };

        // Build hash map: rhs_key_string → Vec<rhs_row>
        // We use a string representation of the key value (instead of QueryValue directly)
        // since f64 doesn't implement Hash.
        let rhs_col_names = rhs_cols.clone();
        let qv_to_key = |qv: &crate::query::model::QueryValue| -> Option<String> {
            // OQL-61+OQL-62: NULL keys must not match in joins (SQL semantics).
            // OQL-62: use the canonical distinct key so equal Int/Float values join.
            if matches!(qv, crate::query::model::QueryValue::Null) {
                None
            } else {
                Some(crate::query::execute::canonical_distinct_key_pub(qv))
            }
        };
        let mut rhs_map: std::collections::HashMap<
            String,
            Vec<Vec<crate::query::model::QueryValue>>,
        > = std::collections::HashMap::new();
        for rhs_row in &rhs_rows {
            // NULL keys are excluded: they cannot match under SQL join semantics.
            if let Some(key) = qv_to_key(&eval_expr_on_row(on_rhs, &rhs_col_names, rhs_row)) {
                rhs_map.entry(key).or_default().push(rhs_row.clone());
            }
        }

        // Expand output columns.
        let null_rhs_row: Vec<QueryValue> = rhs_cols.iter().map(|_| QueryValue::Null).collect();
        let mut new_cols: Vec<QueryColumn> = result.columns.clone();
        for c in &rhs_cols {
            // A JOIN column named like an existing output column (`AS tag` next
            // to `v(.., tag)`) is stored qualified so `v.tag` still resolves.
            let name = if result.columns.iter().any(|lc| lc.name == *c) {
                format!("{join_alias}.{c}")
            } else {
                c.clone()
            };
            new_cols.push(QueryColumn { name });
        }

        // Join each LHS row.
        let mut new_rows: Vec<Vec<QueryValue>> = Vec::new();
        for lhs_row in &result.rows {
            let lhs_key = qv_to_key(&resolve_join_lhs(
                on_lhs,
                &lhs_col_names,
                lhs_row,
                lhs_attr_map,
            ));
            // NULL key on LHS never matches (SQL NULL semantics).
            if let Some(lhs_key) = lhs_key {
                if let Some(matching_rhs_rows) = rhs_map.get(&lhs_key) {
                    for rhs_row in matching_rhs_rows {
                        let mut combined = lhs_row.clone();
                        combined.extend_from_slice(rhs_row);
                        new_rows.push(combined);
                    }
                } else {
                    match join_plan.kind {
                        crate::query::ast::JoinKind::Inner => {
                            // No match: drop this LHS row.
                        }
                        crate::query::ast::JoinKind::Left => {
                            // No match: emit LHS + Nulls.
                            let mut combined = lhs_row.clone();
                            combined.extend_from_slice(&null_rhs_row);
                            new_rows.push(combined);
                        }
                    }
                }
            } else {
                // NULL LHS key: for LEFT JOIN emit LHS + Nulls; for INNER JOIN drop.
                if join_plan.kind == crate::query::ast::JoinKind::Left {
                    let mut combined = lhs_row.clone();
                    combined.extend_from_slice(&null_rhs_row);
                    new_rows.push(combined);
                }
            }
        }

        let row_count = new_rows.len() as u64;
        result.columns = new_cols;
        result.rows = new_rows;
        result.row_count = row_count;
    }
    result
}

fn strip_hidden_join_keys(r: &mut crate::query::model::QueryResult) {
    let keep: Vec<bool> = r
        .columns
        .iter()
        .map(|c| !c.name.starts_with("__join:"))
        .collect();
    if keep.iter().all(|k| *k) {
        return;
    }
    let mut it = keep.iter();
    r.columns.retain(|_| *it.next().unwrap());
    for row in r.rows.iter_mut() {
        let mut it = keep.iter();
        row.retain(|_| *it.next().unwrap_or(&true));
    }
}

/// Apply JOINs and then re-project to the query's SELECT column list.
///
/// Heap-scan queries project their LHS columns at scan time but leave the RHS
/// columns appended after JOIN; calling this mirrors the post-JOIN projection
/// step that `execute_values_query` applies.
pub fn apply_joins_and_project(
    result: crate::query::model::QueryResult,
    q: &Query,
    joins: &[crate::query::plan::JoinPlan],
    graph: Option<&crate::pass2::Graph>,
) -> crate::query::model::QueryResult {
    use crate::query::execute::query_columns;
    use crate::query::model::{QueryColumn, QueryValue};

    // Map each LHS select item's raw attribute name AND its AS alias to the
    // projected column index. Used by `resolve_join_lhs` so a JOIN `ON` that
    // references a heap attribute (e.g. `s.@objectId`) resolves even when the
    // SELECT list aliases it (`@objectId AS id`).
    let mut lhs_attr_map: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (i, item) in q.select.iter().enumerate() {
        if let crate::query::ast::SelectItem::Attr(a) = item {
            lhs_attr_map.insert(crate::query::execute::attr_name(a), i);
        }
        if let Some(alias) = q.select_aliases.get(i).and_then(|a| a.as_deref()) {
            lhs_attr_map.insert(alias.to_string(), i);
        }
    }

    // A SELECT item that names a JOIN column (`v.kind`) was projected as a Null
    // placeholder under that qualified name; hide it so lookups of `v.kind`
    // reach the real JOIN column instead.
    let mut result = result;
    for j in joins {
        let prefix = format!("{}.", j.source.alias());
        for c in result.columns.iter_mut() {
            if c.name.starts_with(&prefix) {
                c.name = format!("__placeholder:{}", c.name);
            }
        }
    }
    let mut joined = apply_joins_to_result(result, joins, graph, &lhs_attr_map);
    if joins.is_empty() {
        return joined;
    }

    let is_star = q.select.len() == 1 && matches!(q.select[0], crate::query::ast::SelectItem::Star);
    if is_star {
        strip_hidden_join_keys(&mut joined);
        return joined;
    }

    // Collect all JOIN RHS aliases so we can strip them from column names.
    // e.g. `v.label` → `label` when `v` is a join alias.
    let join_aliases: Vec<&str> = joins.iter().map(|jp| jp.source.alias()).collect();

    let strip_join_alias = |name: String| -> String {
        for alias in &join_aliases {
            let prefix = format!("{alias}.");
            if let Some(stripped) = name.strip_prefix(prefix.as_str()) {
                return stripped.to_string();
            }
        }
        name
    };

    let out_cols: Vec<QueryColumn> = query_columns(q)
        .into_iter()
        .map(|mut c| {
            c.name = strip_join_alias(c.name);
            c
        })
        .collect();
    let all_col_names: Vec<String> = joined.columns.iter().map(|c| c.name.clone()).collect();

    // Output column names for each select item (aliases applied, join alias
    // stripped). Used by the general fallback below so attributes like
    // `@objectId AS idx` or `classof(s) AS c` — which the scan already
    // projected under this name — resolve by name instead of dropping to NULL.
    let out_names: Vec<String> = out_cols.iter().map(|c| c.name.clone()).collect();

    let project_row = |row: &[QueryValue]| -> Vec<QueryValue> {
        q.select
            .iter()
            .enumerate()
            .map(|(i, item)| match item {
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::Field(f)) => {
                    let bare = f.rsplit_once('.').map(|(_, col)| col).unwrap_or(f.as_str());
                    // An aliased column (`n.count AS c`) was projected under its alias.
                    let aliased = q
                        .select_aliases
                        .get(i)
                        .and_then(|a| a.as_deref())
                        .and_then(|a| all_col_names.iter().position(|c| c == a));
                    let pos = all_col_names
                        .iter()
                        .position(|c| c == f)
                        .or_else(|| {
                            if bare != f {
                                all_col_names.iter().position(|c| c == bare)
                            } else {
                                None
                            }
                        })
                        .or(aliased);
                    pos.and_then(|p| row.get(p))
                        .cloned()
                        .unwrap_or(QueryValue::Null)
                }
                crate::query::ast::SelectItem::Attr(crate::query::ast::Attr::RefPath {
                    hops,
                    tail,
                    role,
                }) if hops.len() == 1
                    && (matches!(role, crate::query::ast::RefRole::ProjectionOnly)
                        || join_aliases.iter().any(|a| *a == hops[0])) =>
                {
                    if let crate::query::ast::Attr::Field(col) = tail.as_ref() {
                        let qualified = format!("{}.{}", hops[0], col);
                        all_col_names
                            .iter()
                            .position(|c| *c == qualified)
                            .or_else(|| all_col_names.iter().position(|c| c == col))
                            .and_then(|p| row.get(p))
                            .cloned()
                            .unwrap_or(QueryValue::Null)
                    } else {
                        // `toString(x.f)` etc.: already projected by the scan
                        // under its output name.
                        let name = out_names.get(i).map(String::as_str).unwrap_or("");
                        all_col_names
                            .iter()
                            .position(|c| c == name)
                            .and_then(|p| row.get(p))
                            .cloned()
                            .unwrap_or(QueryValue::Null)
                    }
                }
                crate::query::ast::SelectItem::Expr(expr) => {
                    // The expression names source columns (`i.qty`); the LHS was
                    // projected under its output alias (`q`), so expose both.
                    let mut names = all_col_names.clone();
                    let mut vals = row.to_vec();
                    for (name, &ci) in &lhs_attr_map {
                        if !names.contains(name) {
                            if let Some(v) = row.get(ci) {
                                names.push(name.clone());
                                vals.push(v.clone());
                            }
                        }
                    }
                    eval_expr_on_row(expr, &names, &vals)
                }
                // General case: @objectId/@usedHeapSize/classof()/toString()/
                // aggregates/window columns/etc. were already projected by the
                // scan under their output name; look that name up in the joined
                // columns rather than dropping them to NULL.
                _ => {
                    let name = out_names.get(i).map(String::as_str).unwrap_or("");
                    all_col_names
                        .iter()
                        .position(|c| c == name)
                        .and_then(|p| row.get(p))
                        .cloned()
                        .unwrap_or(QueryValue::Null)
                }
            })
            .collect()
    };

    joined.rows = joined.rows.iter().map(|row| project_row(row)).collect();
    joined.columns = out_cols;
    joined
}

/// If every query (and all its set-operation branches) reads only from a
/// `VALUES` inline table — no heap FROM source — execute them without a heap
/// scan and return the results. Returns `None` when a heap scan is required.
/// Mirrors the short-circuit `run_single_dump` used to rely on; extracted so the
/// escalated `run_oql_query` path (CLI `heap query` / MCP `query`) applies the
/// same logic instead of scanning the whole heap and returning garbage rows.
pub(crate) fn run_values_only_shortcircuit(
    queries: &[(Query, QueryPlan)],
) -> Option<Vec<QueryResult>> {
    fn is_all_values(q: &Query) -> bool {
        matches!(q.from, crate::query::ast::FromSource::Values { .. })
            && q.union_branches.iter().all(is_all_values)
            && q.intersect_branches.iter().all(is_all_values)
            && q.except_branches.iter().all(is_all_values)
    }
    if !queries.iter().all(|(q, _)| is_all_values(q)) {
        return None;
    }
    let has_set_ops = queries.iter().any(|(q, _)| {
        !q.union_branches.is_empty()
            || !q.intersect_branches.is_empty()
            || !q.except_branches.is_empty()
    });
    if !has_set_ops {
        // Simple case: no UNION/INTERSECT/EXCEPT branches.
        // Execute each query directly so execute_values_query handles LIMIT/OFFSET.
        let results = queries
            .iter()
            .map(|(q, plan)| execute_values_query(q, plan))
            .collect();
        return Some(results);
    }
    // Has set-operation branches: expand/collapse is needed so all branches run.
    // Strip LIMIT/OFFSET from head-query flat slots so collapse_union_results is
    // the single applier (it reads them from the UnionGroup).
    let (flat, groups) = expand_union_queries(queries);
    let flat_results: Vec<QueryResult> = flat
        .iter()
        .enumerate()
        .map(|(i, (q, plan))| {
            // Only clear LIMIT/OFFSET on the head slot of each group (index == group.head).
            // Branch slots never carry them, but clear defensively.
            let is_group_head = groups.iter().any(|g| g.head == i);
            if is_group_head {
                let mut q_no_limit = q.clone();
                q_no_limit.limit = None;
                q_no_limit.offset = None;
                execute_values_query(&q_no_limit, plan)
            } else {
                execute_values_query(q, plan)
            }
        })
        .collect();
    Some(collapse_union_results(flat_results, &groups))
}

pub fn run_single_dump(
    path: &str,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
) -> std::io::Result<Vec<QueryResult>> {
    run_single_source(
        &crate::source::HprofSource::from(path),
        queries,
        reachable_only,
    )
}

/// A query is served from the warm ReplCache iff it is resident-only, has no
/// subqueries, and its FROM (and every UNION branch's FROM) is a non-array class.
/// Array-class FROM is excluded: `run_resident_only` can't reconstruct per-array
/// class names without a real scan (v1 limitation), so those stay on the scan path.
pub fn cache_eligible(q: &crate::query::ast::Query, plan: &crate::query::plan::QueryPlan) -> bool {
    cache_eligible_with(q, plan, false)
}

/// True when `q` reads no instance fields (no field or reference-path
/// attribute anywhere), so a plan flagged `instance_string` only because of
/// `@displayName` (the class name, known without the object's bytes) can be
/// answered without them. Checked on the serialized AST, conservatively.
fn reads_no_fields(q: &Query) -> bool {
    serde_json::to_string(q).is_ok_and(|j| !j.contains("\"Field\"") && !j.contains("\"RefPath\""))
}

/// A plan the warm session answers from class metadata alone: resident-only,
/// or flagged `instance_string` only for `@displayName` (see [`reads_no_fields`]).
fn metadata_only(q: &Query, plan: &QueryPlan) -> bool {
    let n = &plan.needs;
    plan.is_resident_only()
        || (n.instance_string
            && !n.instance_scalar
            && !(n.retained
                || n.dominator_children
                || n.ref_walk
                || n.string_values
                || n.gc_roots
                || n.array_index
                || n.fill_ratio)
            && reads_no_fields(q))
}

/// A metadata-only plan that additionally reads `@retainedHeapSize` and nothing
/// else late: its only late stage is the retained-size join, so cached retained
/// sizes (see [`run_resident_with_retained`]) answer it with no dominator build.
pub fn retained_resident(q: &Query, plan: &QueryPlan) -> bool {
    let mut sans_retained = plan.clone();
    sans_retained.needs.retained = false;
    plan.needs.retained
        && metadata_only(q, &sans_retained)
        && !plan.late_ops.is_empty()
        && plan
            .late_ops
            .iter()
            .all(|op| matches!(op, crate::query::plan::StageOp::JoinRetained))
}

/// [`cache_eligible`], optionally also accepting what a warm session answers
/// from the cache but the REPL's resident path does not: `@displayName`-only
/// plans and [`retained_resident`] plans (`warm`).
pub fn cache_eligible_with(
    q: &crate::query::ast::Query,
    plan: &crate::query::plan::QueryPlan,
    warm: bool,
) -> bool {
    // A plan with a late stage (`@superclass` / `@category` / `@collectionSize`
    // class metadata, `path(a, b)`, `@inbounds` in WHERE, ...) needs data the
    // resident walk does not have: it would answer NULL or fail with a bogus
    // "requires the full analysis pipeline" error. Only the retained-size join
    // is served here (`retained_resident`); everything else takes the scan.
    // A `JOIN __classes__ / __gc_roots__ / __threads__` is materialized from the
    // scan's graph, which the resident walk does not have (the join would drop
    // every row): it takes the scan.
    let resident = |p: &QueryPlan, pq: &Query| {
        !p.join_plans
            .iter()
            .any(|j| matches!(j.source, crate::query::ast::JoinSource::VirtualTable { .. }))
            && ((p.late_ops.is_empty() && (p.is_resident_only() || (warm && metadata_only(pq, p))))
                || (warm && retained_resident(pq, p)))
    };
    fn is_array_name(n: &str) -> bool {
        n.starts_with('[') || n.ends_with("[]")
    }
    fn from_ok(q: &crate::query::ast::Query) -> bool {
        // Must be a concrete class FROM (not a subquery, not FROM OBJECTS) and
        // not an array class.
        match q.from.class_spec() {
            Some(_) => !is_array_name(q.from.class_name()),
            None => false,
        }
    }
    // Head + all union branches must be resident-only, subquery-free, class-FROM.
    let head_ok = resident(plan, q)
        && plan.from_subplan.is_none()
        && plan.in_subplans.is_empty()
        && plan.exists_subplans.is_empty()
        && !plan.has_join_subquery()
        && from_ok(q);
    // `optimize` preserves `plan.union_branches` positionally against
    // `q.union_branches`, so pair them 1:1. If the counts disagree (defensive),
    // fail closed and route to the scan path.
    let branches_ok = plan.union_branches.len() == q.union_branches.len()
        && plan
            .union_branches
            .iter()
            .zip(q.union_branches.iter())
            .all(|(bp, bq)| {
                resident(bp, bq)
                    && bp.from_subplan.is_none()
                    && bp.in_subplans.is_empty()
                    && bp.exists_subplans.is_empty()
                    && !bp.has_join_subquery()
                    && from_ok(bq)
            });
    // The cache has no array lengths (`drive_resident` passes 0), so any
    // `@length` use goes to the scan. Checked on the serialized AST: conservative
    // (a field literally named `Length` also takes the scan, which is correct).
    // INTERSECT / EXCEPT branches are evaluated by the same resident walk, which cannot read
    // fields: a branch the walk cannot answer makes the whole query go to the scan.
    let set_branches_ok = plan.intersect_branch_plans.len() == q.intersect_branches.len()
        && plan.except_branch_plans.len() == q.except_branches.len()
        && plan
            .intersect_branch_plans
            .iter()
            .zip(q.intersect_branches.iter())
            .chain(
                plan.except_branch_plans
                    .iter()
                    .zip(q.except_branches.iter()),
            )
            .all(|(bp, bq)| {
                resident(bp, bq)
                    && bp.from_subplan.is_none()
                    && bp.in_subplans.is_empty()
                    && bp.exists_subplans.is_empty()
                    && !bp.has_join_subquery()
                    && from_ok(bq)
            });
    head_ok && branches_ok && set_branches_ok && !uses_length(q)
}

/// Whether `q` uses `@length` anywhere. Checked on the serialized AST:
/// conservative (a field literally named `Length` also counts, which only
/// costs a scan).
fn uses_length(q: &Query) -> bool {
    serde_json::to_string(q).is_ok_and(|j| j.contains("\"Length\""))
}

/// Run planned queries for a session that holds a warm [`ReplCache`] and the
/// dump itself (the WASM shell): the cache when it can answer every query
/// ([`cache_eligible`], or `@retainedHeapSize` when `retained` holds the sizes
/// from a full analysis), otherwise a scan of `source`. The cache visits
/// objects without their field data, so e.g. reference paths (`@name`,
/// `x.field.tail`) and array FROMs need the scan. Same routing as the native
/// REPL and server.
pub fn run_session_query(
    cache: &ReplCache,
    source: &crate::source::HprofSource,
    queries: &[(Query, QueryPlan)],
    retained: Option<&[u64]>,
) -> std::io::Result<Vec<QueryResult>> {
    let mut out = Vec::with_capacity(queries.len());
    for pair in queries {
        let (q, plan) = pair;
        let one = std::slice::from_ref(pair);
        // The cache visits objects without field data: reference paths and
        // `@length` need the scan, which takes the retained sizes along.
        let needs_scan = plan.needs.ref_walk || uses_length(q);
        let mut r = match retained {
            Some(ret) if plan.needs.retained && needs_scan => {
                run_single_source_with_retained(source, one, true, ret)?
            }
            Some(ret) if plan.needs.retained => run_resident_with_retained(cache, one, true, ret)?,
            _ if cache_eligible(q, plan) => run_resident_only(cache, one, true)?,
            _ => run_single_source(source, one, true)?,
        };
        if let Some(first) = r.first_mut() {
            annotate_interface_instanceof(cache, q, first);
        }
        out.append(&mut r);
    }
    Ok(out)
}

/// `INSTANCEOF <interface>` matches nothing: HPROF records each class's
/// superclass but not the interfaces it implements (an interface's own
/// "superclass" is java.lang.Object). Rather than a silent "(no rows)", say so
/// when the class exists but has no subclass in the dump (which every interface
/// satisfies) and the result is empty.
fn annotate_interface_instanceof(cache: &ReplCache, q: &Query, r: &mut QueryResult) {
    if !result_is_effectively_empty(r) || r.error.is_some() || r.note.is_some() {
        return;
    }
    r.note = interface_instanceof_note(&cache.p1, q);
}

/// Names a query applies `INSTANCEOF` to: `FROM INSTANCEOF C` and
/// `WHERE x INSTANCEOF C` (through AND/OR/NOT).
fn instanceof_targets(q: &Query) -> Vec<String> {
    fn walk(p: &Predicate, out: &mut Vec<String>) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                walk(a, out);
                walk(b, out);
            }
            Predicate::Not(a) => walk(a, out),
            Predicate::InstanceOf(c) => out.push(c.clone()),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(spec) = q.from.class_spec() {
        if spec.instanceof && !spec.is_regex {
            out.push(spec.class_name.clone());
        }
    }
    if let Some(w) = &q.where_ {
        walk(w, &mut out);
    }
    out.retain(|c| c != "java.lang.Object");
    out.sort();
    out.dedup();
    out
}

/// True when a result has no rows, or is the single all-zero/NULL row an
/// aggregate (`SELECT COUNT(*) ...`) produces over nothing: the shapes in which
/// "nothing matched" deserves a diagnosis (missing class, interface INSTANCEOF).
pub fn result_is_effectively_empty(r: &QueryResult) -> bool {
    r.rows.is_empty()
        || (r.rows.len() == 1
            && r.rows[0]
                .iter()
                .all(|v| matches!(v, QueryValue::Int(0) | QueryValue::Null)))
}

/// [`result_is_effectively_empty`] for a serialized `{rows: [...]}` result.
pub fn json_result_is_effectively_empty(v: &serde_json::Value) -> bool {
    match v.get("rows").and_then(|r| r.as_array()) {
        None => false,
        Some(rows) => {
            rows.is_empty()
                || (rows.len() == 1
                    && rows[0].as_array().is_some_and(|cells| {
                        cells.iter().all(|c| c.is_null() || c.as_i64() == Some(0))
                    }))
        }
    }
}

/// Hint for `SELECT s.value FROM java.lang.String s`: a String's `value` field
/// is a reference to its backing `byte[]`/`char[]` (shown as an object
/// reference), not text.
pub const STRING_VALUE_HINT: &str = "`value` of a java.lang.String is a reference to its backing \
     byte[]/char[], not the text; use toString(s) to read the String";

/// [`STRING_VALUE_HINT`] when `q` projects the `value` field of a String FROM
/// source.
pub fn string_value_hint(q: &Query) -> Option<&'static str> {
    let spec = q.from.class_spec()?;
    if spec.is_regex || spec.class_name != "java.lang.String" {
        return None;
    }
    let select = serde_json::to_string(&q.select).ok()?;
    let alias = q.alias.as_deref().unwrap_or("");
    let plain = select.contains("\"Field\":\"value\"");
    let dotted = !alias.is_empty() && select.contains(&format!("\"Field\":\"{alias}.value\""));
    (plain || dotted).then_some(STRING_VALUE_HINT)
}

/// Append `extra` to an optional result note (`; `-separated).
pub fn append_note(note: &mut Option<String>, extra: &str) {
    *note = Some(match note.take() {
        Some(n) if n.contains(extra) => n,
        Some(n) => format!("{n}; {extra}"),
        None => extra.to_string(),
    });
}

/// Whether `q` applies `INSTANCEOF` to a (non-Object) class.
pub fn has_instanceof_target(q: &Query) -> bool {
    !instanceof_targets(q).is_empty()
}

/// The warning for an empty result whose `INSTANCEOF` target is, by every
/// observable sign, an interface: the class is in the dump but nothing extends
/// it. `None` when no target looks like an interface.
pub fn interface_instanceof_note(p1: &crate::pass1::Pass1, q: &Query) -> Option<String> {
    for target in instanceof_targets(q) {
        let named = |ci: &crate::pass1::ClassInfo| {
            p1.strings
                .get(&ci.name_id)
                .is_some_and(|n| crate::report::pretty_class_name(n) == target)
        };
        let Some((&addr, _)) = p1.class_map.iter().find(|(_, ci)| named(ci)) else {
            continue;
        };
        if p1.class_map.values().any(|ci| ci.super_id == addr) {
            continue; // has subclasses: a real (abstract) class with no live instances
        }
        return Some(format!(
            "{target} has no subclasses in this dump, so INSTANCEOF {target} matched nothing. \
             If it is an interface: HPROF dumps record only superclasses, not implemented \
             interfaces, so INSTANCEOF matches classes and their subclasses only \
             (java.lang.CharSequence, java.io.Serializable, java.util.Map, ... never match). \
             Use a class, e.g. INSTANCEOF java.util.AbstractMap, FROM <ConcreteClass>, or a \
             name regex such as FROM \"java\\.util\\..*Map\""
        ));
    }
    None
}

/// [`run_single_dump`] over any [`HprofSource`], including an in-memory dump
/// (the WASM session, which has no file path). Scans the dump, so it answers
/// queries the warm `ReplCache` cannot, such as reference paths (`@name`,
/// `x.field.tail`).
pub fn run_single_source(
    source: &crate::source::HprofSource,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
) -> std::io::Result<Vec<QueryResult>> {
    run_single_source_with_retained(source, queries, reachable_only, &[])
}

/// [`run_single_source`] with retained sizes from an earlier full analysis of
/// the same dump (see [`resume_scan_results`]); `&[]` for none.
pub fn run_single_source_with_retained(
    source: &crate::source::HprofSource,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    retained: &[u64],
) -> std::io::Result<Vec<QueryResult>> {
    if let Some(results) = run_values_only_shortcircuit(queries) {
        return Ok(results);
    }
    // Value `IN (SELECT ...)` (text / number on the left): run the inner first and
    // splice its values into the outer predicate, then continue as usual.
    let (resolved, inner_truncated) =
        resolve_value_in_subqueries(source, queries, reachable_only, retained)?;
    let queries: &[(Query, QueryPlan)] = &resolved;
    let mut results = run_single_source_resolved(source, queries, reachable_only, retained)?;
    for (r, t) in results.iter_mut().zip(inner_truncated) {
        if t {
            r.truncated = true;
        }
    }
    Ok(results)
}

/// Most distinct inner values spliced into an outer `IN` predicate. The values
/// become a balanced OR tree evaluated per row, so this bounds both stack depth
/// and per-row cost; beyond it, use an identity `IN` (`@objectId`) or a join.
const VALUE_IN_MAX_VALUES: usize = 5_000;

/// Resolve the non-correlated subqueries the scan machinery cannot (or must not)
/// evaluate itself into literals, then re-plan:
///
/// * a value `IN (<subquery>)` (text / number / path on the left) in WHERE or
///   HAVING becomes a literal list (`x = v1 OR x = v2 ..`);
/// * every `IN` / `EXISTS` in HAVING (the group filter has no scan-time sets);
/// * an `EXISTS` whose inner query itself contains a subquery or a CTE (the
///   scan machinery nests one level only) becomes `TRUE` / `FALSE`;
/// * a `JOIN (SELECT ..) AS t` becomes a VALUES join over the inner's rows.
///
/// Each inner query runs through the normal pipeline (so decoded text, paths,
/// aggregates, CTEs and reachability all apply). A NULL inner value is KEPT as a
/// `x = NULL` term, so `x NOT IN (.., NULL)` is never TRUE (SQL three-valued
/// logic, like the literal list). Returns the rewritten queries plus, per query,
/// whether an inner result was truncated (the set was incomplete, so is the
/// outer result).
#[allow(clippy::type_complexity)]
fn resolve_value_in_subqueries(
    source: &crate::source::HprofSource,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    retained: &[u64],
) -> std::io::Result<(Vec<(Query, QueryPlan)>, Vec<bool>)> {
    use crate::query::ast::{CompareOp, Expr, JoinSource, Value};
    /// A subquery in `q` itself (FROM / WHERE / HAVING).
    fn query_has_subquery(q: &Query) -> bool {
        q.from.as_subquery().is_some()
            || q.where_
                .as_ref()
                .is_some_and(|w| pred_has_subquery(w, true))
            || q.having
                .as_ref()
                .is_some_and(|h| pred_has_subquery(h, true))
    }
    /// `any_kind`: any IN / EXISTS counts (HAVING); otherwise only the kinds the
    /// scan machinery cannot take (value IN, EXISTS over a nested subquery).
    fn pred_has_subquery(p: &Predicate, any_kind: bool) -> bool {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                pred_has_subquery(a, any_kind) || pred_has_subquery(b, any_kind)
            }
            Predicate::Not(a) => pred_has_subquery(a, any_kind),
            Predicate::InSubquery { lhs, .. } => any_kind || crate::query::plan::is_value_in(lhs),
            Predicate::Exists { inner, .. } => any_kind || query_has_subquery(inner),
            _ => false,
        }
    }
    fn balanced_or(mut terms: Vec<Predicate>) -> Predicate {
        match terms.len() {
            0 => Predicate::Bool(false),
            1 => terms.remove(0),
            n => {
                let right = terms.split_off(n / 2);
                Predicate::Or(Box::new(balanced_or(terms)), Box::new(balanced_or(right)))
            }
        }
    }
    struct Ctx<'a> {
        source: &'a crate::source::HprofSource,
        reachable_only: bool,
        retained: &'a [u64],
        truncated: bool,
        /// A `JOIN (SELECT ..)` was turned into a VALUES join (needs a re-lift).
        joined: bool,
    }
    /// Plan and run one inner query through the full pipeline.
    fn run_inner(inner: &Query, cx: &mut Ctx) -> std::io::Result<QueryResult> {
        let bad = |m: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, m);
        let plan = crate::query::plan::plan_query(inner, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .map_err(|e| bad(format!("inner subquery failed: {}", e.0)))?;
        let plan = crate::query::optimize::optimize(
            plan,
            inner,
            &crate::query::optimize::SchemaStats::default(),
        );
        let pair = [(inner.clone(), plan)];
        let r = run_single_source_with_retained(cx.source, &pair, cx.reachable_only, cx.retained)?
            .into_iter()
            .next()
            .ok_or_else(|| bad("inner subquery returned no result".into()))?;
        if let Some(e) = r.error {
            return Err(bad(format!("inner subquery failed: {e}")));
        }
        cx.truncated |= r.truncated;
        Ok(r)
    }
    /// `lhs [NOT] IN (<inner>)` as literal terms. `having`: the group filter
    /// evaluates two-valued, so the NULL rules of NOT IN are spelled out.
    fn resolve_in(
        lhs: &crate::query::ast::Attr,
        inner: &Query,
        negated: bool,
        having: bool,
        cx: &mut Ctx,
    ) -> std::io::Result<Predicate> {
        let mut r = run_inner(inner, cx)?;
        // `i.name IN (SELECT j.name ...)` over String references: equal text in two
        // String objects must match (like `i.name = "x"` does), so both sides are
        // compared as text. The inner is re-run reading the Strings' text.
        let mut lhs_text: Option<crate::query::ast::Attr> = None;
        {
            let first_refs = r
                .rows
                .iter()
                .filter_map(|row| row.first())
                .filter(|v| !matches!(v, QueryValue::Null));
            let mut any = false;
            let mut all_strings = true;
            for v in first_refs {
                any = true;
                match v {
                    QueryValue::ObjRef { class, .. }
                        if class == "java.lang.String" || class == "?" => {}
                    _ => all_strings = false,
                }
            }
            if any && all_strings {
                let as_text = |a: &crate::query::ast::Attr| -> Option<crate::query::ast::Attr> {
                    use crate::query::ast::{Attr, RefRole};
                    match a {
                        Attr::Field(n) => Some(Attr::RefPath {
                            hops: vec![n.clone()],
                            tail: Box::new(Attr::ToString(n.clone())),
                            role: RefRole::ProjectionOnly,
                        }),
                        Attr::RefPath { hops, tail, .. } => match tail.as_ref() {
                            Attr::Field(t) => {
                                let mut h = hops.clone();
                                h.push(t.clone());
                                Some(Attr::RefPath {
                                    hops: h,
                                    tail: Box::new(Attr::ToString(t.clone())),
                                    role: RefRole::ProjectionOnly,
                                })
                            }
                            _ => None,
                        },
                        _ => None,
                    }
                };
                let lhs_already_text = matches!(
                    lhs,
                    crate::query::ast::Attr::RefPath { tail, .. }
                        if matches!(tail.as_ref(), crate::query::ast::Attr::ToString(_))
                );
                let lt_opt = if lhs_already_text {
                    Some(lhs.clone())
                } else {
                    as_text(lhs)
                };
                if let (Some(crate::query::ast::SelectItem::Attr(ia)), Some(lt)) =
                    (inner.select.first(), lt_opt)
                {
                    if let Some(ia2) = as_text(ia) {
                        let mut inner2 = inner.clone();
                        inner2.select[0] = crate::query::ast::SelectItem::Attr(ia2);
                        r = run_inner(&inner2, cx)?;
                        lhs_text = Some(lt);
                    }
                }
            }
        }
        let lhs = lhs_text.as_ref().unwrap_or(lhs);
        let mut seen = std::collections::HashSet::new();
        let mut terms = Vec::new();
        let mut had_null = false;
        for row in &r.rows {
            let lit = match row.first() {
                Some(QueryValue::Str(s)) => Value::Str(s.clone()),
                Some(QueryValue::Int(i)) => Value::Int(*i),
                Some(QueryValue::Float(f)) => Value::Float(*f),
                Some(QueryValue::Bool(b)) => Value::Bool(*b),
                Some(QueryValue::Null) | None => {
                    had_null = true;
                    continue;
                }
                _ => continue, // object refs never match by value
            };
            if !seen.insert(canonical_distinct_key_pub(&row[0])) {
                continue;
            }
            if terms.len() >= VALUE_IN_MAX_VALUES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "IN (<subquery>) returned more than {VALUE_IN_MAX_VALUES} distinct values; \
                         narrow the inner query, or compare object identity \
                         (`@objectId IN (SELECT @objectId ...)`)"
                    ),
                ));
            }
            // A text value against a plain field: the field is a String reference, compare text.
            let term_lhs = match (&lit, lhs) {
                (Value::Str(_), crate::query::ast::Attr::Field(n)) => {
                    crate::query::ast::Attr::RefPath {
                        hops: vec![n.clone()],
                        tail: Box::new(crate::query::ast::Attr::ToString(n.clone())),
                        role: crate::query::ast::RefRole::ProjectionOnly,
                    }
                }
                (Value::Str(_), crate::query::ast::Attr::RefPath { hops, tail, role })
                    if matches!(tail.as_ref(), crate::query::ast::Attr::Field(_))
                        && *role != crate::query::ast::RefRole::ForeignHead =>
                {
                    let crate::query::ast::Attr::Field(t) = tail.as_ref() else {
                        unreachable!()
                    };
                    let mut h = hops.clone();
                    h.push(t.clone());
                    crate::query::ast::Attr::RefPath {
                        hops: h,
                        tail: Box::new(crate::query::ast::Attr::ToString(t.clone())),
                        role: *role,
                    }
                }
                _ => lhs.clone(),
            };
            terms.push(Predicate::Compare {
                lhs: Expr::Attr(term_lhs),
                op: CompareOp::Eq,
                rhs: Expr::Lit(lit),
            });
        }
        let lhs_expr = || Expr::Attr(lhs.clone());
        Ok(match (negated, having) {
            // `x IN (.., NULL)`: the NULL term is UNKNOWN, i.e. never matches.
            (false, _) => balanced_or(terms),
            (true, false) => {
                // Three-valued WHERE: a NULL member makes `NOT IN` UNKNOWN.
                if had_null {
                    terms.push(Predicate::Compare {
                        lhs: lhs_expr(),
                        op: CompareOp::Eq,
                        rhs: Expr::Lit(Value::Null),
                    });
                }
                Predicate::Not(Box::new(balanced_or(terms)))
            }
            (true, true) => {
                // Two-valued HAVING: NOT IN is never TRUE when the set holds a
                // NULL or the left side is NULL, and TRUE for an empty set.
                if had_null {
                    Predicate::Bool(false)
                } else if terms.is_empty() {
                    Predicate::Bool(true)
                } else {
                    Predicate::And(
                        Box::new(Predicate::Compare {
                            lhs: lhs_expr(),
                            op: CompareOp::IsNotNull,
                            rhs: Expr::Lit(Value::Null),
                        }),
                        Box::new(Predicate::Not(Box::new(balanced_or(terms)))),
                    )
                }
            }
        })
    }
    fn rewrite(p: &Predicate, cx: &mut Ctx, having: bool) -> std::io::Result<Predicate> {
        Ok(match p {
            Predicate::And(a, b) => Predicate::And(
                Box::new(rewrite(a, cx, having)?),
                Box::new(rewrite(b, cx, having)?),
            ),
            Predicate::Or(a, b) => Predicate::Or(
                Box::new(rewrite(a, cx, having)?),
                Box::new(rewrite(b, cx, having)?),
            ),
            Predicate::Not(a) => match &**a {
                Predicate::InSubquery { lhs, inner }
                    if having || crate::query::plan::is_value_in(lhs) =>
                {
                    resolve_in(lhs, inner, true, having, cx)?
                }
                _ => Predicate::Not(Box::new(rewrite(a, cx, having)?)),
            },
            Predicate::InSubquery { lhs, inner }
                if having || crate::query::plan::is_value_in(lhs) =>
            {
                resolve_in(lhs, inner, false, having, cx)?
            }
            Predicate::Exists { inner, negated } if having || query_has_subquery(inner) => {
                let r = run_inner(inner, cx)?;
                Predicate::Bool((r.row_count > 0) != *negated)
            }
            other => other.clone(),
        })
    }
    /// `FROM (SELECT * FROM C c [WHERE w] ..) t`: the inner rows are whole objects,
    /// with no named columns for `t.qty` to read. The outer is the same objects, so
    /// it scans `C` itself: the inner WHERE is merged into the outer WHERE when the
    /// inner has nothing else, otherwise the outer keeps only the objects the inner
    /// selects (`@objectId IN (SELECT @objectId ...)`).
    fn star_subquery(q: &Query) -> Option<&Query> {
        let inner = q.from.as_subquery()?;
        (inner.select.len() == 1
            && matches!(inner.select[0], crate::query::ast::SelectItem::Star)
            && inner.joins.is_empty()
            && inner.group_by.is_empty()
            && inner.having.is_none()
            && inner.union_branches.is_empty()
            && inner.intersect_branches.is_empty()
            && inner.except_branches.is_empty()
            && !inner.retained_set
            && matches!(inner.from, crate::query::ast::FromSource::Class(_)))
        .then_some(inner)
    }
    /// `w.qty` written against a CTE name parses as a one-hop path (the alias was
    /// only bound to the CTE name after the grammar normalized the query). Once the
    /// CTE is replaced by the class it selects from, `w` IS the object: drop the
    /// leading hop so the path reads the object's own fields.
    fn strip_alias_hop(q: &mut Query, alias: &str) {
        use crate::query::ast::{Attr, Expr, SelectItem};
        fn attr(a: &mut Attr, alias: &str) {
            if let Attr::RefPath { hops, tail, .. } = a {
                if hops.first().is_some_and(|h| h == alias) {
                    hops.remove(0);
                    if hops.is_empty() && matches!(**tail, Attr::Field(_)) {
                        let t = (**tail).clone();
                        *a = t;
                    }
                }
            }
        }
        fn expr(e: &mut Expr, alias: &str) {
            match e {
                Expr::Attr(a) => attr(a, alias),
                Expr::Lit(_) => {}
                Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
                    expr(lhs, alias);
                    expr(rhs, alias);
                }
                Expr::Unary { arg, .. } => expr(arg, alias),
                Expr::Method { receiver, args, .. } => {
                    expr(receiver, alias);
                    args.iter_mut().for_each(|a| expr(a, alias));
                }
                Expr::Aggregate { arg, .. } => item(arg, alias),
                Expr::Case { branches, else_ } => {
                    for (p, t) in branches.iter_mut() {
                        pred(p, alias);
                        expr(t, alias);
                    }
                    if let Some(e) = else_ {
                        expr(e, alias);
                    }
                }
                Expr::Coalesce(args) => args.iter_mut().for_each(|a| expr(a, alias)),
                Expr::Cast { expr: inner, .. } => expr(inner, alias),
            }
        }
        fn pred(p: &mut Predicate, alias: &str) {
            match p {
                Predicate::And(a, b) | Predicate::Or(a, b) => {
                    pred(a, alias);
                    pred(b, alias);
                }
                Predicate::Not(a) => pred(a, alias),
                Predicate::Compare { lhs, rhs, .. } => {
                    expr(lhs, alias);
                    expr(rhs, alias);
                }
                _ => {}
            }
        }
        fn item(it: &mut SelectItem, alias: &str) {
            match it {
                SelectItem::Attr(a) => attr(a, alias),
                SelectItem::Expr(e) => expr(e, alias),
                SelectItem::Aggregate { arg, filter, .. } => {
                    item(arg, alias);
                    if let Some(p) = filter {
                        pred(p, alias);
                    }
                }
                SelectItem::Window { arg, over, .. } => {
                    if let Some(a) = arg {
                        expr(a, alias);
                    }
                    over.partition_by.iter_mut().for_each(|e| expr(e, alias));
                    over.order_by.iter_mut().for_each(|(e, _)| expr(e, alias));
                }
                _ => {}
            }
        }
        q.select.iter_mut().for_each(|it| item(it, alias));
        if let Some(w) = q.where_.as_mut() {
            pred(w, alias);
        }
        if let Some(h) = q.having.as_mut() {
            pred(h, alias);
        }
        q.group_by.iter_mut().for_each(|e| expr(e, alias));
        if let Some(ob) = q.order_by.as_mut() {
            ob.keys.iter_mut().for_each(|(e, _)| expr(e, alias));
        }
    }
    fn and_opt(a: Option<Predicate>, b: Option<Predicate>) -> Option<Predicate> {
        match (a, b) {
            (Some(a), Some(b)) => Some(Predicate::And(Box::new(a), Box::new(b))),
            (a, None) => a,
            (None, b) => b,
        }
    }
    fn rewrite_query(q: &Query, cx: &mut Ctx) -> std::io::Result<Query> {
        let mut q = q.clone();
        if let Some(inner) = star_subquery(&q).cloned() {
            q.from = inner.from.clone();
            if let Some(alias) = q.alias.clone() {
                strip_alias_hop(&mut q, &alias);
            }
            if !inner.distinct
                && inner.order_by.is_none()
                && inner.limit.is_none()
                && inner.offset.is_none()
            {
                q.where_ = and_opt(inner.where_.clone(), q.where_.take());
            } else {
                let mut ids = inner.clone();
                ids.select = vec![crate::query::ast::SelectItem::Attr(
                    crate::query::ast::Attr::ObjectId,
                )];
                ids.select_aliases = vec![None];
                ids.distinct = false;
                let pred = Predicate::InSubquery {
                    lhs: crate::query::ast::Attr::ObjectId,
                    inner: Box::new(ids),
                };
                q.where_ = and_opt(Some(pred), q.where_.take());
            }
        }
        if let Some(w) = &q.where_ {
            if pred_has_subquery(w, false) {
                q.where_ = Some(rewrite(w, cx, false)?);
            }
        }
        if let Some(h) = &q.having {
            if pred_has_subquery(h, true) {
                q.having = Some(rewrite(h, cx, true)?);
            }
        }
        // `JOIN (SELECT ..) AS t`: run the inner and join its rows as a VALUES
        // table, which the join machinery (and its aggregate / GROUP BY lift)
        // already handles.
        for j in q.joins.iter_mut() {
            if let JoinSource::Subquery { query, alias } = &j.source {
                let r = run_inner(query, cx)?;
                j.source = JoinSource::Values {
                    rows: r
                        .rows
                        .iter()
                        .map(|row| row.iter().map(query_value_to_value).collect())
                        .collect(),
                    alias: alias.clone(),
                    columns: r.columns.iter().map(|c| c.name.clone()).collect(),
                };
                cx.joined = true;
            }
        }
        // `JOIN __classes__ / __gc_roots__ / __threads__`: materialise the virtual table
        // (it is an ordinary query over the heap) and join its rows as a VALUES table, so
        // WHERE / GROUP BY / aggregates on the joined columns see the joined row.
        for j in q.joins.iter_mut() {
            if let JoinSource::VirtualTable { name, alias } = &j.source {
                let vt = crate::query::parse::parse(&format!("SELECT * FROM __{name}__"))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.0))?;
                let r = run_inner(&vt, cx)?;
                j.source = JoinSource::Values {
                    rows: r
                        .rows
                        .iter()
                        .map(|row| row.iter().map(query_value_to_value).collect())
                        .collect(),
                    alias: alias.clone(),
                    columns: r.columns.iter().map(|c| c.name.clone()).collect(),
                };
                cx.joined = true;
                // The parser projected a non-field join key as a hidden select item for the
                // post-scan join; the lifted query reads the key itself, so undo that.
                for side in 0..2 {
                    let key = {
                        let e = if side == 0 { &j.on.lhs } else { &j.on.rhs };
                        match e {
                            Expr::Attr(crate::query::ast::Attr::Field(n))
                                if n.starts_with(crate::query::parse::HIDDEN_KEY_PREFIX) =>
                            {
                                Some(n.clone())
                            }
                            _ => None,
                        }
                    };
                    let Some(key) = key else { continue };
                    let Some(i) = q
                        .select_aliases
                        .iter()
                        .position(|a| a.as_deref() == Some(key.as_str()))
                    else {
                        continue;
                    };
                    if let crate::query::ast::SelectItem::Attr(a) = &q.select[i] {
                        let e = Expr::Attr(a.clone());
                        if side == 0 {
                            j.on.lhs = e;
                        } else {
                            j.on.rhs = e;
                        }
                        q.select.remove(i);
                        q.select_aliases.remove(i);
                    }
                }
            }
        }
        for branches in [
            &mut q.union_branches,
            &mut q.intersect_branches,
            &mut q.except_branches,
        ] {
            *branches = branches
                .iter()
                .map(|b| rewrite_query(b, cx))
                .collect::<std::io::Result<_>>()?;
        }
        Ok(q)
    }
    fn query_needs_resolve(q: &Query) -> bool {
        star_subquery(q).is_some()
            || q.where_
                .as_ref()
                .is_some_and(|w| pred_has_subquery(w, false))
            || q.having
                .as_ref()
                .is_some_and(|h| pred_has_subquery(h, true))
            || q.joins.iter().any(|j| {
                matches!(
                    j.source,
                    JoinSource::Subquery { .. } | JoinSource::VirtualTable { .. }
                )
            })
            || q.union_branches.iter().any(query_needs_resolve)
            || q.intersect_branches.iter().any(query_needs_resolve)
            || q.except_branches.iter().any(query_needs_resolve)
    }
    let mut out = Vec::with_capacity(queries.len());
    let mut truncated = Vec::with_capacity(queries.len());
    for (q, plan) in queries {
        if !query_needs_resolve(q) {
            out.push((q.clone(), plan.clone()));
            truncated.push(false);
            continue;
        }
        let mut cx = Ctx {
            source,
            reachable_only,
            retained,
            truncated: false,
            joined: false,
        };
        let mut nq = rewrite_query(q, &mut cx)?;
        if cx.joined {
            // Joins over a heap class see WHERE / GROUP BY / aggregates after the
            // join: the rewrite the parser applies to VALUES joins.
            crate::query::join_lift::lift(&mut nq);
        }
        let np = crate::query::plan::plan_query(&nq, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("OQL plan error: {}", e.0),
                )
            })?;
        let np = crate::query::optimize::optimize(
            np,
            &nq,
            &crate::query::optimize::SchemaStats::default(),
        );
        out.push((nq, np));
        truncated.push(cx.truncated);
    }
    Ok((out, truncated))
}

/// A `FROM (VALUES ..)` slot of a flattened set operation (a UNION / INTERSECT /
/// EXCEPT head or branch next to heap queries) has no heap rows: the scan only
/// produced a placeholder for it. Run it as rows; the group head leaves LIMIT /
/// OFFSET to the collapse. `None` for every other slot.
pub fn values_slot_result(
    q: &Query,
    plan: &QueryPlan,
    slot: usize,
    groups: &[UnionGroup],
) -> Option<QueryResult> {
    if !matches!(q.from, crate::query::ast::FromSource::Values { .. }) {
        return None;
    }
    let mut vq = q.clone();
    if groups.iter().any(|g| g.head == slot) {
        vq.limit = None;
        vq.offset = None;
    }
    Some(execute_values_query(&vq, plan))
}

/// A reference cell produced while scanning carries class `?` (the scan has no class table);
/// name it from the per-object class index once the scan is done.
pub fn resolve_unknown_classes(
    results: &mut [QueryResult],
    class_idx: &[u32],
    class_names: &[String],
) {
    if class_idx.is_empty() {
        return;
    }
    for r in results.iter_mut() {
        for row in r.rows.iter_mut() {
            for cell in row.iter_mut() {
                if let QueryValue::ObjRef { index, class, .. } = cell {
                    if class == "?" {
                        if let Some(n) = class_idx
                            .get(*index as usize)
                            .and_then(|&ci| class_names.get(ci as usize))
                        {
                            *class = n.clone();
                        }
                    }
                }
            }
        }
    }
}

/// Read the dump's class definitions and let each class-FROM query treat its reference-typed
/// fields as text where a sort key, grouping key or MIN / MAX argument needs it (see
/// `parse::refine_with_ref_fields`); changed queries are planned again.
pub fn refine_flat_with_field_types(
    flat: &mut [(Query, QueryPlan)],
    class_map: &std::collections::HashMap<u64, crate::pass1::ClassInfo>,
    strings: &std::collections::HashMap<u64, String>,
) {
    use crate::query::ast::{AggFunc, FromSource, SelectItem};
    for (q, plan) in flat.iter_mut() {
        let FromSource::Class(spec) = &q.from else {
            continue;
        };
        if spec.instanceof || spec.is_regex || spec.class_name.contains('*') {
            continue;
        }
        if q.order_by.is_none()
            && q.group_by.is_empty()
            && !q.select.iter().any(|s| {
                matches!(
                    s,
                    SelectItem::Aggregate {
                        func: AggFunc::Min | AggFunc::Max,
                        ..
                    }
                )
            })
        {
            continue;
        }
        let want = spec.class_name.replace('/', ".");
        let Some((&id, _)) = class_map.iter().find(|(_, ci)| {
            strings
                .get(&ci.name_id)
                .is_some_and(|n| n.replace('/', ".") == want)
        }) else {
            continue;
        };
        let mut refs: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cur = id;
        while let Some(ci) = class_map.get(&cur) {
            for &(fname_id, t) in &ci.fields {
                if matches!(t, crate::types::HprofType::Object) {
                    if let Some(n) = strings.get(&fname_id) {
                        refs.insert(n.clone());
                    }
                }
            }
            if ci.super_id == 0 {
                break;
            }
            cur = ci.super_id;
        }
        if refs.is_empty() {
            continue;
        }
        let mut nq = q.clone();
        if !crate::query::parse::refine_with_ref_fields(&mut nq, &|f| refs.contains(f)) {
            continue;
        }
        if let Ok(np) = crate::query::plan::plan_query(&nq, crate::query::DEFAULT_PATH_DEPTH_CAP) {
            let np = crate::query::optimize::optimize(
                np,
                &nq,
                &crate::query::optimize::SchemaStats::default(),
            );
            *q = nq;
            *plan = np;
        }
    }
}

fn run_single_source_resolved(
    source: &crate::source::HprofSource,
    queries: &[(Query, QueryPlan)],
    reachable_only: bool,
    retained: &[u64],
) -> std::io::Result<Vec<QueryResult>> {
    let (mut flat, groups) = expand_union_queries(queries);
    // Propagate reachable-only into the scan so pass2 arms the per-row
    // source-index capture (only when on; otherwise nothing is allocated).
    // HistogramOnly queries are intentionally NOT demoted to SingleScan here;
    // they are skipped by Pass2 under reachable_only and re-run post-DFN with a
    // reachable-only class histogram (OQL-1 fix).
    let opts = crate::AnalyzeOptions {
        reachable_only,
        ..crate::AnalyzeOptions::default()
    };

    // Collect the inner subqueries needing an earlier pass, tagged with their
    // outer flat-slot and role (FROM identity vs IN membership on some LHS).
    let inners = collect_subquery_inners(&flat);

    if inners.is_empty() {
        // Fast path: no subqueries — one scan, no injection.
        let p1 = crate::pass1::Pass1::run(source, false)?;
        refine_flat_with_field_types(&mut flat, &p1.class_map, &p1.strings);
        let needs_sv = flat.iter().any(|(_, p)| p.needs.string_values);
        let needs_addr = needs_sv
            || flat
                .iter()
                .any(|(_, p)| p.finalize_at != crate::query::plan::Phase::P1);
        let addr_vec = if needs_addr {
            id_map_to_addrs(&p1.id_map)
        } else {
            Vec::new()
        };
        let mut empty = std::collections::HashMap::new();
        let mut empty_exists = std::collections::HashMap::new();
        let (g, _, shallow_c, class_idx_c, _, state, refwalk_csr, string_values, _sv_trunc) =
            crate::pass2::Pass2::build(
                source,
                p1,
                crate::cvec::Codec::Deflate9,
                &opts,
                &flat,
                &mut empty,
                &mut empty_exists,
            )?;
        // Extract class name mapping needed for GROUP BY @displayName / @classOf.
        let class_idx: Vec<u32> = class_idx_c.restore().unwrap_or_default();
        let shallow: Vec<u32> = shallow_c.restore().unwrap_or_default();
        let class_names: Vec<String> = g
            .class_names
            .iter()
            .map(|n| crate::report::format::pretty_class_name(n))
            .collect();
        // Compute GC-reachability up front (only when reachable-only) and prune
        // each flat result by its captured source index inside the resume layer,
        // BEFORE UNION-collapse — so `@objectAddress` rows prune correctly.
        let rpo = reachable_only.then(|| {
            crate::rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets)
        });
        // OQL-1: HistogramOnly queries were deferred by Pass2 under reachable_only.
        // Run them now with a reachable-only class histogram so COUNT(*)
        // and SUM(@usedHeapSize) reflect the same population as other queries.
        let mut state = state;
        if reachable_only {
            if let Some(dfn) = rpo.as_ref().map(|r| r.dfn.as_slice()) {
                // Shallow sizes too, or SUM/AVG(@usedHeapSize) come out 0.
                let reachable_summaries = crate::query::histogram::build_reachable_summaries(
                    &class_idx,
                    dfn,
                    Some(&shallow),
                    &class_names,
                );
                for (slot, r) in
                    crate::query::histogram::run_histogram_batch(&flat, &reachable_summaries)
                {
                    state.push_finished(slot, r);
                }
            }
        }
        let flat_results = resume_scan_results(
            state,
            &flat,
            string_values,
            refwalk_csr,
            rpo.as_ref().map(|r| r.dfn.as_slice()),
            &addr_vec,
            Some(&shallow),
            &class_idx,
            &class_names,
            retained,
        );
        let mut flat_results = flat_results;
        resolve_unknown_classes(&mut flat_results, &class_idx, &class_names);
        // The scan path consumed its `Pass1` into `Pass2::build`, so it has no
        // class tables (or offsets.bin) left to decode objects with. `None` here
        // makes every jsonify cell say exactly that instead of coming back as a
        // bare ObjRef — see `jsonify::NO_SESSION_NOTE`.
        crate::query::jsonify::expand_results(&mut flat_results, &flat, None);
        // Apply JOIN clauses to each flat result using the Graph from this scan,
        // then re-project to the query's SELECT list (RHS columns are appended
        // by apply_joins_to_result; projection restores the expected output shape).
        let flat_results: Vec<_> = flat_results
            .into_iter()
            .enumerate()
            .map(|(slot, result)| {
                if let Some((q, plan)) = flat.get(slot) {
                    if let Some(r) = values_slot_result(q, plan, slot, &groups) {
                        return r;
                    }
                    if !plan.join_plans.is_empty() {
                        return apply_joins_and_project(result, q, &plan.join_plans, Some(&g));
                    }
                }
                result
            })
            .collect();
        let collapsed = collapse_union_results(flat_results, &groups);
        return Ok(collapsed);
    }

    // ── Inner pass: scan the dump once for all inner subqueries ──────────────
    fn plan_needs_full_pipeline(plan: &QueryPlan) -> bool {
        !plan.late_ops.is_empty()
            || plan.needs.retained
            || plan.needs.dominator_children
            || plan.needs.ref_walk
            || plan.needs.gc_roots
    }

    let mut inner_results_by_index: Vec<Option<QueryResult>> = vec![None; inners.len()];
    let mut simple_inner_spans: Vec<(usize, usize, UnionGroup)> = Vec::new();
    let mut simple_inner_queries: Vec<(Query, QueryPlan)> = Vec::new();

    for (inner_idx, meta) in inners.iter().enumerate() {
        if plan_needs_full_pipeline(&meta.plan) {
            #[cfg(feature = "native")]
            {
                let one = vec![(meta.inner.clone(), meta.plan.clone())];
                let (inner_flat, inner_groups) = expand_union_queries(&one);
                let crate::source::HprofSource::Path(path, _) = source else {
                    return Err(std::io::Error::other(
                        "an inner subquery here needs the full analysis pipeline, \
                         which reads the dump from a file; it cannot run on an \
                         in-memory dump",
                    ));
                };
                let mut out = crate::run_oql::run_oql_escalated(
                    path,
                    &inner_flat,
                    &inner_groups,
                    reachable_only,
                    &opts,
                )?;
                let r = out.pop().unwrap_or_else(|| QueryResult {
                    name: "q1".into(),
                    oql: "".into(),
                    columns: vec![],
                    rows: vec![],
                    row_count: 0,
                    truncated: false,
                    error: Some("inner subquery produced no result".into()),
                    note: None,
                    viz: None,
                    elapsed_ms: None,
                });
                inner_results_by_index[inner_idx] = Some(r);
            }
            #[cfg(not(feature = "native"))]
            {
                return Err(std::io::Error::other(
                    "inner subquery requires full analysis pipeline; native feature is required",
                ));
            }
        } else {
            // A UNION/INTERSECT/EXCEPT body (a CTE written as `(A) UNION ALL (B)`)
            // runs as one slot per branch and is collapsed back below.
            let (fl, mut gr) = expand_union_queries(&[(meta.inner.clone(), meta.plan.clone())]);
            let start = simple_inner_queries.len();
            simple_inner_queries.extend(fl);
            if let Some(g) = gr.pop() {
                simple_inner_spans.push((inner_idx, start, g));
            }
        }
    }

    if !simple_inner_queries.is_empty() {
        let source_inner = source;
        let p1_inner = crate::pass1::Pass1::run(source_inner, false)?;
        let mut empty = std::collections::HashMap::new();
        let mut empty_exists_inner = std::collections::HashMap::new();
        // Inner subqueries feed only membership/identity sets via
        // `resume_without_late_ctx`; a RefPath *inside* an inner subquery producing
        // membership is an edge case not yet wired, so the inner CSR stays discarded.
        // We DO bind the inner graph `inner_g` (for the reachability walk) because
        // reachable-only must prune the inner membership/identity sets too: an
        // unreachable object in a `... IN (SELECT ... FROM C)` set would let outer
        // rows match against a MAT-invisible object, breaking parity.
        let (
            inner_g,
            _,
            inner_shallow_c,
            inner_class_idx_c,
            _,
            mut inner_state,
            _inner_refwalk_csr,
            _inner_sv,
            _inner_sv_trunc,
        ) = crate::pass2::Pass2::build(
            source_inner,
            p1_inner,
            crate::cvec::Codec::Deflate9,
            &opts,
            &simple_inner_queries,
            &mut empty,
            &mut empty_exists_inner,
        )?;
        // Take the per-inner-slot source-index sidecar (armed only under
        // reachable-only) BEFORE `resume_without_late_ctx` consumes the state,
        // then compute GC-reachability over the inner scan's forward CSR.
        let inner_src_by_slot = inner_state.take_row_src_by_slot();
        let inner_dfn: Option<Vec<u32>> = reachable_only.then(|| {
            crate::rpo_dfs::rpo_dfs(
                inner_g.n,
                &inner_g.gc_root_indices,
                &inner_g.fwd_offsets,
                &inner_g.fwd_targets,
            )
            .dfn
        });
        // Under reachable-only the scan defers histogram-only inner queries
        // (`SELECT COUNT(*) FROM C`): answer them from a reachable class
        // histogram, as the outer pass does, or the inner result is missing.
        if let Some(dfn) = &inner_dfn {
            let inner_class_idx: Vec<u32> = inner_class_idx_c.restore().unwrap_or_default();
            let inner_shallow: Vec<u32> = inner_shallow_c.restore().unwrap_or_default();
            let inner_class_names: Vec<String> = inner_g
                .class_names
                .iter()
                .map(|n| crate::report::format::pretty_class_name(n))
                .collect();
            let summaries = crate::query::histogram::build_reachable_summaries(
                &inner_class_idx,
                dfn,
                Some(&inner_shallow),
                &inner_class_names,
            );
            for (slot, r) in
                crate::query::histogram::run_histogram_batch(&simple_inner_queries, &summaries)
            {
                inner_state.push_finished(slot, r);
            }
        }
        let mut inner_simple_results =
            crate::query::stage_runner::resume_without_late_ctx(inner_state);

        // Prune inner results to GC-reachable objects (MAT parity), keyed by the
        // scan-captured source dense index — same mechanism as the outer/fast paths.
        if let Some(dfn) = &inner_dfn {
            for (slot, r) in inner_simple_results.iter_mut().enumerate() {
                if let Some(src) = inner_src_by_slot.get(&slot) {
                    filter_result_by_src(r, src, dfn);
                }
                // Window columns were left as placeholders by the scan while
                // reachability capture was armed: rank over the pruned rows now.
                if let Some((iq, _)) = simple_inner_queries.get(slot) {
                    apply_deferred_windows(r, iq);
                }
                // Re-apply the inner LIMIT after reachable-only pruning.
                if let Some(lim) = simple_inner_queries.get(slot).and_then(|(_, p)| p.limit) {
                    let lim = lim as usize;
                    if r.rows.len() > lim {
                        r.rows.truncate(lim);
                        r.row_count = lim as u64;
                        if lim > 0 {
                            r.truncated = true;
                        }
                    }
                }
            }
        }

        for (orig_idx, start, group) in simple_inner_spans {
            let n = group.count + group.intersect_count + group.except_count;
            let end = (start + n).min(inner_simple_results.len());
            let slice: Vec<QueryResult> = inner_simple_results[start..end].to_vec();
            let mut collapsed = collapse_union_results(slice, std::slice::from_ref(&group));
            if let Some(r) = collapsed.pop() {
                inner_results_by_index[orig_idx] = Some(r);
            }
        }
    }

    let inner_results: Vec<QueryResult> = inner_results_by_index
        .into_iter()
        .map(|r| {
            r.unwrap_or_else(|| QueryResult {
                name: "q1".into(),
                oql: "".into(),
                columns: vec![],
                rows: vec![],
                row_count: 0,
                truncated: false,
                error: Some("internal error: missing inner subquery result".into()),
                note: None,
                viz: None,
                elapsed_ms: None,
            })
        })
        .collect();

    // ── Materialize inner results into injectable sets ───────────────────────
    // IN-subqueries → per-outer-slot address membership sets (injected into the
    // outer executors). FROM-subqueries → per-outer-slot sorted dense-index
    // sets (applied as a post-scan semi-join).
    // EXISTS-subqueries → per-outer-slot bool (did inner produce ≥1 row?).
    let mut in_sets_by_slot: std::collections::HashMap<usize, Vec<crate::query::execute::InSet>> =
        std::collections::HashMap::new();
    // outer_slot → (sorted inner dense indices, inner truncated)
    let mut from_index_by_slot: std::collections::HashMap<usize, (Vec<u32>, bool)> =
        std::collections::HashMap::new();
    // outer_slot → fully materialized result computed from inner projected rows.
    let mut from_projected_by_slot: std::collections::HashMap<usize, QueryResult> =
        std::collections::HashMap::new();
    // outer_slot → Vec<bool> (one per ExistsSubplan, in encounter order)
    // outer_slot → error from a failed inner subquery (propagated to the outer result)
    let mut inner_errors_by_slot: std::collections::HashMap<usize, String> =
        std::collections::HashMap::new();
    let mut exists_bools_by_slot: std::collections::HashMap<usize, Vec<bool>> =
        std::collections::HashMap::new();
    // outer_slot → inner row count for CountFromSubquery outer plans.
    let mut count_from_subquery_by_slot: std::collections::HashMap<usize, u64> =
        std::collections::HashMap::new();
    for (inner_idx, meta) in inners.iter().enumerate() {
        let res = &inner_results[inner_idx];
        // If the inner subquery errored (e.g. it needs @retainedHeapSize but the
        // query-only path can't build retained sizes), propagate the error to
        // the outer slot so the caller sees it instead of silently 0 rows.
        if let Some(err) = &res.error {
            inner_errors_by_slot
                .entry(meta.outer_slot)
                .or_insert_with(|| format!("inner subquery failed: {err}"));
        }
        match &meta.role {
            SubqueryRole::In => {
                let addrs: Vec<u64> = res.rows.iter().filter_map(|r| row_address(r)).collect();
                let (set, cap_trunc) =
                    build_in_subquery_set(&addrs, crate::query::SUBQUERY_SET_CAP);
                in_sets_by_slot.entry(meta.outer_slot).or_default().push(
                    crate::query::execute::InSet {
                        set,
                        truncated: cap_trunc || res.truncated,
                    },
                );
            }
            SubqueryRole::From => {
                // Check if the outer query is a CountFromSubquery — in that case
                // the outer heap scan is not needed; we just record the inner count.
                let outer_is_count = flat
                    .get(meta.outer_slot)
                    .map(|(_, p)| p.kind == crate::query::plan::StageKind::CountFromSubquery)
                    == Some(true);
                if outer_is_count {
                    count_from_subquery_by_slot.insert(meta.outer_slot, res.row_count);
                } else if let Some((outer_q, outer_plan)) = flat.get(meta.outer_slot)
                    && can_run_from_subquery_projected_rows(outer_q)
                {
                    let projected = run_from_subquery_projected_rows(outer_q, outer_plan, res);
                    from_projected_by_slot.insert(meta.outer_slot, projected);
                } else {
                    let mut idx: Vec<u32> =
                        res.rows.iter().filter_map(|r| row_dense_index(r)).collect();
                    idx.sort_unstable();
                    from_index_by_slot.insert(meta.outer_slot, (idx, res.truncated));
                }
            }
            SubqueryRole::Exists { negated } => {
                // EXISTS: inner produced ≥1 row → true (before negation).
                let had_rows = res.row_count > 0;
                let result = if *negated { !had_rows } else { had_rows };
                exists_bools_by_slot
                    .entry(meta.outer_slot)
                    .or_default()
                    .push(result);
            }
        }
    }

    // ── Outer pass: scan again with IN sets injected ─────────────────────────
    let source_outer = source;
    let p1_outer = crate::pass1::Pass1::run(source_outer, false)?;
    let needs_sv = flat.iter().any(|(_, p)| p.needs.string_values);
    let needs_addr = needs_sv
        || flat
            .iter()
            .any(|(_, p)| p.finalize_at != crate::query::plan::Phase::P1);
    let outer_addr_vec = if needs_addr {
        id_map_to_addrs(&p1_outer.id_map)
    } else {
        Vec::new()
    };
    let (
        outer_g,
        _,
        outer_shallow_c,
        outer_class_idx_c,
        _,
        outer_state,
        outer_refwalk_csr,
        outer_sv,
        _outer_sv_trunc,
    ) = crate::pass2::Pass2::build(
        source_outer,
        p1_outer,
        crate::cvec::Codec::Deflate9,
        &opts,
        &flat,
        &mut in_sets_by_slot,
        &mut exists_bools_by_slot,
    )?;
    let outer_class_idx: Vec<u32> = outer_class_idx_c.restore().unwrap_or_default();
    let outer_shallow: Vec<u32> = outer_shallow_c.restore().unwrap_or_default();
    let outer_class_names: Vec<String> = outer_g
        .class_names
        .iter()
        .map(|n| crate::report::format::pretty_class_name(n))
        .collect();
    // Reachable-only prune happens INSIDE resume (below), keyed by each flat
    // slot's scan-captured source index, BEFORE the FROM semi-join — so the
    // sidecar stays aligned with the rows (the semi-join then operates only on
    // reachable rows). `None` under --all → prunes nothing.
    let outer_rpo = reachable_only.then(|| {
        crate::rpo_dfs::rpo_dfs(
            outer_g.n,
            &outer_g.gc_root_indices,
            &outer_g.fwd_offsets,
            &outer_g.fwd_targets,
        )
    });
    // OQL-1: add reachable-only HistogramOnly results for the outer scan too.
    let mut outer_state = outer_state;
    if reachable_only {
        if let Some(dfn) = outer_rpo.as_ref().map(|r| r.dfn.as_slice()) {
            // Shallow sizes too, or SUM/AVG(@usedHeapSize) come out 0.
            let reachable_summaries = crate::query::histogram::build_reachable_summaries(
                &outer_class_idx,
                dfn,
                Some(&outer_shallow),
                &outer_class_names,
            );
            for (slot, r) in
                crate::query::histogram::run_histogram_batch(&flat, &reachable_summaries)
            {
                outer_state.push_finished(slot, r);
            }
        }
    }
    // CountFromSubquery slots produce no executor in pass2 (nothing to scan), so
    // they never enter outer_state and resume_with_string_values would produce a
    // Vec shorter than flat.len(), causing an out-of-bounds panic when slot-indexed
    // later. Push an empty finished result for each such slot so resume produces
    // a correctly-sized Vec.
    for (slot, (_, plan)) in flat.iter().enumerate() {
        if plan.kind == crate::query::plan::StageKind::CountFromSubquery {
            outer_state.push_finished(
                slot,
                QueryResult {
                    name: String::new(),
                    oql: String::new(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    row_count: 0,
                    truncated: false,
                    error: None,
                    note: None,
                    viz: None,
                    elapsed_ms: None,
                },
            );
        }
    }
    let mut flat_results = resume_scan_results(
        outer_state,
        &flat,
        outer_sv,
        outer_refwalk_csr,
        outer_rpo.as_ref().map(|r| r.dfn.as_slice()),
        &outer_addr_vec,
        Some(&outer_shallow),
        &outer_class_idx,
        &outer_class_names,
        retained,
    );

    // ── FROM-subquery semi-join: keep only outer rows whose dense index is in
    //    the inner result set (matched by dense index). ───────────────────────
    // First: propagate any inner subquery errors to their outer slots so callers
    // see "inner subquery failed: ..." rather than a silent empty result.
    for (slot, err) in &inner_errors_by_slot {
        if let Some(r) = flat_results.get_mut(*slot) {
            r.error = Some(err.clone());
            r.rows.clear();
            r.row_count = 0;
        }
    }
    for (slot, (inner_idx_sorted, inner_trunc)) in &from_index_by_slot {
        let r = &mut flat_results[*slot];
        // Extract this outer result's own row dense indices, sorted, then
        // intersect. `intersect_from_subquery` returns the kept indices; we use
        // membership to filter the rows in place (preserving row order/shape).
        let keep: std::collections::HashSet<u32> = {
            let mut outer_idx: Vec<u32> =
                r.rows.iter().filter_map(|r| row_dense_index(r)).collect();
            outer_idx.sort_unstable();
            let (kept, _t) = intersect_from_subquery(inner_idx_sorted, *inner_trunc, &outer_idx);
            kept.into_iter().collect()
        };
        r.rows.retain(|row| {
            row_dense_index(row)
                .map(|i| keep.contains(&i))
                .unwrap_or(false)
        });
        // Apply the outer LIMIT now — deferred here because the scan could not
        // early-stop without capping pre-semi-join rows (SW-6). `retain` keeps
        // the outer scan/sort order, so this is the correct first-N / top-N.
        // Truncation semantics (OQL-4): when rows exceed the LIMIT the result is
        // marked truncated so callers know rows were dropped; LIMIT 0 is an
        // explicit "give me nothing" request and never marks truncated.
        if let Some(limit) = flat[*slot].1.limit {
            let lim = limit as usize;
            if r.rows.len() > lim {
                r.rows.truncate(lim);
                if lim > 0 {
                    r.truncated = true;
                }
            }
        }
        r.row_count = r.rows.len() as u64;
        if *inner_trunc {
            r.truncated = true;
        }
    }

    // Slots handled by projected-row execution bypass the semi-join path.
    // Their JOINs already ran inside `execute_values_query`; do not join twice.
    let projected_slots: std::collections::HashSet<usize> =
        from_projected_by_slot.keys().copied().collect();
    for (slot, projected) in from_projected_by_slot {
        if let Some(r) = flat_results.get_mut(slot) {
            *r = projected;
        }
    }

    // CountFromSubquery: the outer scan produced nothing (the plan has no needs);
    // inject the inner row count directly as a single-row COUNT(*) result.
    for (slot, count) in &count_from_subquery_by_slot {
        let r = &mut flat_results[*slot];
        let (q, _) = &flat[*slot];
        let columns = crate::query::execute::query_columns(q);
        r.columns = columns;
        r.rows = vec![vec![QueryValue::Int(*count as i64)]];
        r.row_count = 1;
        r.truncated = false;
    }

    // Reachable-only pruning is fully applied by now: inner membership/identity
    // sets were pruned right after the inner pass (above), and outer rows inside
    // resume (before the FROM semi-join) — both keyed by scan-captured source
    // index. Nothing to prune here.
    //
    // jsonify runs last, after the FROM-subquery semi-join and LIMIT, so it only
    // expands rows that actually survive into the result. It degrades loudly: the
    // scan path has no pass-1 tables to decode with (see `jsonify::NO_SESSION_NOTE`).
    crate::query::jsonify::expand_results(&mut flat_results, &flat, None);
    // Apply JOIN clauses to each flat result using the outer scan's Graph, then
    // re-project to the query's SELECT list.
    let flat_results: Vec<_> = flat_results
        .into_iter()
        .enumerate()
        .map(|(slot, result)| {
            if let Some((q, plan)) = flat.get(slot) {
                if let Some(r) = values_slot_result(q, plan, slot, &groups) {
                    return r;
                }
                if !plan.join_plans.is_empty() && !projected_slots.contains(&slot) {
                    return apply_joins_and_project(result, q, &plan.join_plans, Some(&outer_g));
                }
            }
            result
        })
        .collect();
    Ok(collapse_union_results(flat_results, &groups))
}
/// joined by object identity) or an IN-predicate membership set (on some LHS).
enum SubqueryRole {
    From,
    In,
    /// EXISTS/NOT EXISTS: the bool result is computed from inner row count;
    /// `negated` is already encoded in the planned `ExistsSubplan` but we also
    /// carry it here so the materialization loop doesn't need to re-check.
    Exists {
        negated: bool,
    },
}

/// One inner subquery to run in the earlier pass, tagged with the outer flat-
/// slot it belongs to and its role.
struct SubqueryInner {
    outer_slot: usize,
    role: SubqueryRole,
    inner: Query,
    plan: QueryPlan,
}

/// Gather every inner subquery across the flattened outer queries. Only one
/// level deep is materialized here: a nested inner's own subqueries are planned
/// but this query subset does not run doubly-nested subqueries (the planner
/// still rejects correlation at every level).
fn collect_subquery_inners(flat: &[(Query, QueryPlan)]) -> Vec<SubqueryInner> {
    let mut out = Vec::new();
    for (slot, (_q, plan)) in flat.iter().enumerate() {
        if let Some(fp) = &plan.from_subplan {
            // The inner FROM AST lives on the outer query's FromSource; recover it.
            if let Some(inner) = _q.from.as_subquery() {
                out.push(SubqueryInner {
                    outer_slot: slot,
                    role: SubqueryRole::From,
                    inner: inner.clone(),
                    plan: (**fp).clone(),
                });
            }
        }
        for isp in &plan.in_subplans {
            out.push(SubqueryInner {
                outer_slot: slot,
                role: SubqueryRole::In,
                inner: isp.inner.clone(),
                plan: isp.plan.clone(),
            });
        }
        for esp in &plan.exists_subplans {
            out.push(SubqueryInner {
                outer_slot: slot,
                role: SubqueryRole::Exists {
                    negated: esp.negated,
                },
                inner: esp.inner.clone(),
                plan: esp.plan.clone(),
            });
        }
    }
    out
}

/// Extract the dense object index a result row identifies: `SELECT *` yields an
/// `ObjRef { index }`, `SELECT @objectId` an `Int(index)`. Rows that carry
/// neither (e.g. a scalar projection) yield `None` and never join.
pub(crate) fn row_dense_index(row: &[QueryValue]) -> Option<u32> {
    match row.first()? {
        QueryValue::ObjRef { index, .. } => Some(*index as u32),
        QueryValue::Int(i) if *i >= 0 => Some(*i as u32),
        _ => None,
    }
}

/// Prune one result's rows to GC-reachable objects using the EXACT per-row
/// source dense index `src` captured at scan time (parallel to `r.rows` before
/// this call): row `i` is kept iff `dfn[src[i]] != u32::MAX`. A dense index out
/// of `dfn`'s range is treated as unreachable. `src` shorter than `r.rows`
/// leaves the unmatched tail rows untouched (kept) — a defensive guard; in
/// practice they are always equal length. Recomputes `row_count`. Errored
/// results are left untouched. This replaces the old value-sniffing prune
/// (`row_dense_index`), which mis-read a projected `@objectAddress` (a raw heap
/// address) as a dense index and wrongly dropped every such row.
pub fn filter_result_by_src(r: &mut QueryResult, src: &[u32], dfn: &[u32]) {
    if r.error.is_some() {
        return;
    }
    let mut keep = src.iter();
    r.rows.retain(|_row| match keep.next() {
        Some(&idx) => dfn.get(idx as usize).is_some_and(|&d| d != u32::MAX),
        None => true, // no captured src for this (extra) row → keep
    });
    r.row_count = r.rows.len() as u64;
}

/// Extract the object address a result row identifies for IN-membership:
/// `SELECT @objectAddress` yields an `Int(addr)`.
/// `SELECT @objectId` yields an `ObjRef { index, .. }` — extract index as u64.
/// Non-address/non-identity rows yield `None`.
fn row_address(row: &[QueryValue]) -> Option<u64> {
    match row.first()? {
        QueryValue::Int(i) => Some(*i as u64),
        QueryValue::ObjRef { index, .. } => Some(*index),
        _ => None,
    }
}

/// Concatenate the results of homogeneous `UNION` branches (UNION ALL: no
/// dedup). The first result supplies the column headers; every branch's rows
/// are appended in branch order up to `overall_cap`, past which `truncated` is
/// set. `truncated` also propagates if any individual branch was truncated.
///
/// The cap bounds the TOTAL row count, including the head branch's own rows —
/// so a small `overall_cap` (e.g. a union-wide `LIMIT 0`) truncates the head as
/// well, not just the appended branches.
pub fn concat_union(mut branches: Vec<QueryResult>, overall_cap: usize) -> QueryResult {
    let mut out = branches.remove(0);
    // Cap the head's own rows first: the total union result may not exceed
    // `overall_cap`, and the head alone can already meet or exceed it.
    if out.rows.len() > overall_cap {
        out.rows.truncate(overall_cap);
        out.truncated = true;
    }
    for b in branches {
        out.truncated |= b.truncated;
        for row in b.rows {
            if out.rows.len() >= overall_cap {
                out.truncated = true;
                return finalize(out);
            }
            out.rows.push(row);
        }
    }
    finalize(out)
}

fn finalize(mut r: QueryResult) -> QueryResult {
    r.row_count = r.rows.len() as u64;
    r
}

/// Semi-join by dense object index for a `FROM (<subquery>)` source: keep outer
/// rows whose dense index appears in the inner query's result set. Both inputs
/// must be sorted ascending. Inner truncation propagates: a truncated inner set
/// means the membership test is incomplete, so the outer result is truncated too.
pub fn intersect_from_subquery(
    inner_sorted: &[u32],
    inner_truncated: bool,
    outer_sorted: &[u32],
) -> (Vec<u32>, bool) {
    let (mut i, mut j) = (0usize, 0usize);
    let mut out = Vec::new();
    while i < inner_sorted.len() && j < outer_sorted.len() {
        match inner_sorted[i].cmp(&outer_sorted[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(outer_sorted[j]);
                i += 1;
                j += 1;
            }
        }
    }
    (out, inner_truncated)
}

/// Build an object-address membership set from an `IN (<subquery>)` inner
/// query's projected addresses, capped at `cap` distinct entries. Returns the
/// set and whether the cap was hit (truncated — membership is then incomplete).
pub fn build_in_subquery_set(addrs: &[u64], cap: usize) -> (std::collections::HashSet<u64>, bool) {
    let mut set = std::collections::HashSet::with_capacity(addrs.len().min(cap));
    let mut truncated = false;
    for &a in addrs {
        if set.len() >= cap {
            truncated = true;
            break;
        }
        set.insert(a);
    }
    (set, truncated)
}

/// Membership test for an `IN (<subquery>)` predicate: is the outer row's LHS
/// address present in the inner result's address set?
pub fn in_subquery_contains(set: &std::collections::HashSet<u64>, lhs_addr: u64) -> bool {
    set.contains(&lhs_addr)
}

/// One original query's footprint in the flattened scan list: `count`
/// consecutive slots starting at `head`. `count == 1` for a plain query;
/// `1 + N` when the query has N `UNION` branches (head slot followed by one
/// slot per branch, in branch order). `union_limit` is the union-wide trailing
/// LIMIT (MAT gap #6), applied to the concatenated result at collapse time;
/// `None` when there is no trailing union LIMIT.
/// `distinct` mirrors the original query's `SELECT DISTINCT` flag; when true,
/// `collapse_union_results` will stable-dedup the result rows before capping.
/// `limit` is the per-query LIMIT to apply AFTER dedup (only meaningful when
/// `distinct` is true; for non-distinct queries the scan already caps rows).
#[derive(Debug, Clone, PartialEq)]
pub struct UnionGroup {
    pub head: usize,
    pub count: usize,
    pub union_limit: Option<u64>,
    pub distinct: bool,
    /// `true` when the original query used `UNION ALL`; `false` for plain `UNION`
    /// (which deduplicates rows). Ignored when `count == 1`.
    pub union_all: bool,
    /// For a chain that mixes `UNION` and `UNION ALL`: per branch, whether the operator in
    /// front of it was `ALL`. Empty when every operator is the same (`union_all` decides).
    pub branch_all: Vec<bool>,
    /// Per UNION branch after the head: whether that branch is `SELECT DISTINCT`. Empty when
    /// none is (DISTINCT of a branch dedups that branch only, before the concatenation).
    pub branch_distinct: Vec<bool>,
    pub limit: Option<u64>,
    /// Rows to skip after sorting/dedup, before applying LIMIT.
    pub offset: Option<u64>,
    /// Number of INTERSECT branch slots immediately following the UNION slots.
    pub intersect_count: usize,
    /// Number of EXCEPT branch slots immediately following the INTERSECT slots.
    pub except_count: usize,
    /// ORDER BY column name and direction from the head query — used to re-sort
    /// the concatenated UNION result so the global ORDER BY is respected.
    pub order_by: Vec<(String, crate::query::ast::SortDir)>,
    /// The same ORDER BY keys as expressions (`ORDER BY LENGTH(t)`), evaluated on
    /// the result rows after INTERSECT/EXCEPT, where a key need not be a column.
    pub order_exprs: Vec<(crate::query::ast::Expr, crate::query::ast::SortDir)>,
}

/// Flatten a caller's query list so every `UNION` branch becomes its own scan
/// slot (head first, then each branch). Branches are cloned with their own
/// `union_branches` cleared (both AST and plan) so each runs as an ordinary
/// single query through the normal execute/carry/histogram path. Returns the
/// flat `(Query, QueryPlan)` list plus, in caller order, the `UnionGroup`
/// describing how to re-collapse each original query's slots.
/// The ORDER BY that orders a query's whole combined result: the union-wide
/// one for a UNION (the head's own `order_by` is branch-local there), else the
/// query's own (INTERSECT / EXCEPT chains lift theirs onto the head).
fn set_order(q: &Query) -> Option<&crate::query::ast::OrderBy> {
    if q.union_branches.is_empty() {
        q.order_by.as_ref()
    } else {
        q.union_order_by.as_ref()
    }
}

/// Sort a combined (UNION / INTERSECT / EXCEPT) result by ORDER BY keys that are
/// expressions over its output columns (`ORDER BY -q`, `ORDER BY LENGTH(t)`) or
/// 1-based column positions (`ORDER BY 2`). A stable sort.
fn sort_result_by_exprs(
    result: &mut QueryResult,
    order_exprs: &[(crate::query::ast::Expr, crate::query::ast::SortDir)],
) {
    use crate::query::ast::{Expr, Value};
    if order_exprs.is_empty() || result.rows.is_empty() {
        return;
    }
    let names: Vec<String> = result.columns.iter().map(|c| c.name.clone()).collect();
    let keys: Vec<Vec<QueryValue>> = order_exprs
        .iter()
        .map(|(e, _)| {
            result
                .rows
                .iter()
                .map(|r| match e {
                    Expr::Lit(Value::Int(n)) if *n >= 1 && (*n as usize) <= names.len() => {
                        r.get(*n as usize - 1).cloned().unwrap_or(QueryValue::Null)
                    }
                    _ => eval_expr_on_row(e, &names, r),
                })
                .collect()
        })
        .collect();
    let mut perm: Vec<usize> = (0..result.rows.len()).collect();
    perm.sort_by(|&a, &b| {
        for (ki, (_, dir)) in order_exprs.iter().enumerate() {
            let o = crate::query::execute::total_cmp_query_value(&keys[ki][a], &keys[ki][b]);
            let o = match dir {
                crate::query::ast::SortDir::Asc => o,
                crate::query::ast::SortDir::Desc => o.reverse(),
            };
            if o != std::cmp::Ordering::Equal {
                return o;
            }
        }
        std::cmp::Ordering::Equal
    });
    let mut taken: Vec<Option<Vec<QueryValue>>> = std::mem::take(&mut result.rows)
        .into_iter()
        .map(Some)
        .collect();
    result.rows = perm
        .into_iter()
        .map(|i| taken[i].take().unwrap_or_default())
        .collect();
}

pub fn expand_union_queries(
    queries: &[(Query, QueryPlan)],
) -> (Vec<(Query, QueryPlan)>, Vec<UnionGroup>) {
    let mut flat: Vec<(Query, QueryPlan)> = Vec::with_capacity(queries.len());
    let mut groups: Vec<UnionGroup> = Vec::with_capacity(queries.len());
    for (q, plan) in queries {
        let head = flat.len();
        // Head slot: same query/plan but without the branch tail (branches run
        // as their own slots below).
        let mut head_q = q.clone();
        head_q.union_branches.clear();
        head_q.intersect_branches.clear();
        head_q.except_branches.clear();
        let mut head_plan = plan.clone();
        let branch_plans = std::mem::take(&mut head_plan.union_branches);
        let intersect_plans = std::mem::take(&mut head_plan.intersect_branch_plans);
        let except_plans = std::mem::take(&mut head_plan.except_branch_plans);
        flat.push((head_q, head_plan));
        // One slot per UNION branch, AST paired with its pre-planned counterpart.
        for (bq, bplan) in q.union_branches.iter().zip(branch_plans) {
            let mut bq = bq.clone();
            bq.union_branches.clear();
            flat.push((bq, bplan));
        }
        // One slot per INTERSECT branch.
        let intersect_count = q.intersect_branches.len();
        for (bq, bplan) in q.intersect_branches.iter().zip(intersect_plans) {
            let mut bq = bq.clone();
            bq.union_branches.clear();
            bq.intersect_branches.clear();
            bq.except_branches.clear();
            flat.push((bq, bplan));
        }
        // One slot per EXCEPT branch.
        let except_count = q.except_branches.len();
        for (bq, bplan) in q.except_branches.iter().zip(except_plans) {
            let mut bq = bq.clone();
            bq.union_branches.clear();
            bq.intersect_branches.clear();
            bq.except_branches.clear();
            flat.push((bq, bplan));
        }
        groups.push(UnionGroup {
            head,
            count: 1 + q.union_branches.len(),
            // Union-wide trailing LIMIT (MAT gap #6). Sourced from the plan so it
            // is applied when the branch slots are re-collapsed.
            union_limit: plan.union_limit,
            distinct: q.distinct,
            union_all: q.union_all,
            branch_all: {
                let flags: Vec<bool> = q.union_branches.iter().map(|b| b.union_all).collect();
                if flags.iter().any(|f| *f) && flags.iter().any(|f| !*f) {
                    flags
                } else {
                    Vec::new()
                }
            },
            branch_distinct: {
                let flags: Vec<bool> = q.union_branches.iter().map(|b| b.distinct).collect();
                if flags.iter().any(|f| *f) {
                    flags
                } else {
                    Vec::new()
                }
            },
            // The per-query LIMIT was cleared from the scan plan for DISTINCT queries;
            // capture it here from the AST so collapse can apply it post-dedup.
            limit: q.limit,
            offset: q.offset,
            intersect_count,
            except_count,
            // Capture the head query's ORDER BY so collapse can globally re-sort
            // the concatenated UNION result — each branch is pre-sorted but the
            // merged result is not.
            order_by: set_order(q)
                .map(|ob| {
                    ob.keys
                        .iter()
                        .map(|(key, dir)| (crate::query::execute::expr_name(key), *dir))
                        .collect()
                })
                .unwrap_or_default(),
            // A key written as the source expression of an output column (`ORDER BY i.qty`
            // for `SELECT i.qty AS q`) sorts by that output column.
            order_exprs: set_order(q)
                .map(|ob| {
                    ob.keys
                        .iter()
                        .map(|(k, d)| {
                            let col = q.select.iter().enumerate().find_map(|(i, it)| {
                                let same = match (it, k) {
                                    (
                                        crate::query::ast::SelectItem::Attr(a),
                                        crate::query::ast::Expr::Attr(b),
                                    ) => a == b,
                                    (crate::query::ast::SelectItem::Expr(a), b) => a.as_ref() == b,
                                    _ => false,
                                };
                                same.then(|| {
                                    q.select_aliases
                                        .get(i)
                                        .and_then(|a| a.clone())
                                        .unwrap_or_else(|| crate::query::execute::column_name(it))
                                })
                            });
                            match col {
                                Some(name) => (
                                    crate::query::ast::Expr::Attr(crate::query::ast::Attr::Field(
                                        name,
                                    )),
                                    *d,
                                ),
                                None => (k.clone(), *d),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    (flat, groups)
}

/// Apply the deferred window functions of a reachable-pruned row result, then
/// restore the ORDER BY when it sorts on a window column (`ORDER BY rn`): the
/// scan sorted before the window values existed.
pub(crate) fn apply_deferred_windows(r: &mut QueryResult, q: &Query) {
    if !q
        .select
        .iter()
        .any(|it| matches!(it, crate::query::ast::SelectItem::Window { .. }))
    {
        return;
    }
    crate::query::execute::apply_window_functions(&mut r.rows, &r.columns, q, 0, &[]);
    let Some(ob) = &q.order_by else {
        return;
    };
    let keys = crate::query::execute::resolve_order_by_keys(q, &r.columns, ob);
    if keys.len() == ob.keys.len()
        && keys.iter().any(|(ci, _)| {
            matches!(
                q.select.get(*ci),
                Some(crate::query::ast::SelectItem::Window { .. })
            )
        })
    {
        crate::query::execute::sort_rows_by_columns(&mut r.rows, &keys);
    }
}

/// Drop the hidden key columns (`__hkN`) from a finished result.
pub(crate) fn strip_hidden_key_columns(r: &mut QueryResult) {
    if !r
        .columns
        .iter()
        .any(|c| crate::query::parse::is_hidden_key(&c.name))
    {
        return;
    }
    let keep: Vec<bool> = r
        .columns
        .iter()
        .map(|c| !crate::query::parse::is_hidden_key(&c.name))
        .collect();
    let mut it = keep.iter();
    r.columns.retain(|_| *it.next().unwrap());
    for row in r.rows.iter_mut() {
        let mut it = keep.iter();
        row.retain(|_| *it.next().unwrap_or(&true));
    }
}

/// Re-collapse flat scan results (in flattened-slot order) back to one result
/// per original query, applying `concat_union` to each `UnionGroup` that spans
/// more than one slot. `results` must be exactly the `flat` list produced by
/// [`expand_union_queries`], in the same order.
pub fn collapse_union_results(
    mut results: Vec<QueryResult>,
    groups: &[UnionGroup],
) -> Vec<QueryResult> {
    // Hidden key columns (window / ORDER BY keys, see `parse::hoist_hidden_keys`)
    // did their job in the engines; they are not part of any query's output.
    for r in results.iter_mut() {
        strip_hidden_key_columns(r);
    }
    // Drain by group so slot indices stay valid regardless of per-group counts.
    let mut it = results.drain(..);
    let mut out: Vec<QueryResult> = Vec::with_capacity(groups.len());
    for g in groups {
        let mut branch_results: Vec<QueryResult> = (0..g.count)
            .map(|_| {
                it.next()
                    .expect("flat results shorter than groups describe")
            })
            .collect();
        // `SELECT DISTINCT a UNION ALL SELECT b`: DISTINCT belongs to the head
        // SELECT only, not to the whole union (plain UNION dedups it all anyway).
        let mixed = !g.branch_all.is_empty();
        let head_only_distinct = g.count > 1 && (g.union_all || mixed);
        if head_only_distinct && g.distinct {
            let head = branch_results.remove(0);
            branch_results.insert(0, stable_dedup(head));
        }
        // `... UNION ALL SELECT DISTINCT ...`: a branch's DISTINCT dedups that branch only.
        if g.count > 1 && (g.union_all || mixed) {
            for (k, flag) in g.branch_distinct.iter().enumerate() {
                if *flag {
                    if k + 1 < branch_results.len() {
                        let b = branch_results.remove(k + 1);
                        branch_results.insert(k + 1, stable_dedup(b));
                    }
                }
            }
        }
        let mut result = if g.count == 1 {
            branch_results.into_iter().next().unwrap()
        } else {
            // Apply the union-wide trailing LIMIT (MAT gap #6) as the row cap.
            // When ORDER BY is present, collect all rows first so the global sort
            // can pick the correct top-N after re-ordering; the LIMIT is applied
            // post-sort below. Otherwise cap early to bound memory.
            let has_order_by = !g.order_by.is_empty();
            // Plain UNION dedups after concatenation, so an early cap would
            // count duplicates against the LIMIT; OFFSET rows are skipped after
            // the cap, so they must be collected on top of it.
            let cap = if has_order_by || !g.union_all {
                crate::query::OVERALL_UNION_CAP
            } else {
                match g.union_limit {
                    Some(n) => (n as usize)
                        .saturating_add(g.offset.unwrap_or(0) as usize)
                        .min(crate::query::OVERALL_UNION_CAP),
                    None => crate::query::OVERALL_UNION_CAP,
                }
            };
            if mixed {
                // Left to right, as SQL: `(A UNION ALL B) UNION C` removes the
                // duplicates of everything before `C`, `A UNION B UNION ALL C` only of `A, B`.
                let mut it = branch_results.into_iter();
                let mut acc = it.next().expect("a union has a head");
                for (k, b) in it.enumerate() {
                    acc = concat_union(vec![acc, b], cap);
                    if !g.branch_all.get(k).copied().unwrap_or(false) {
                        acc = stable_dedup(acc);
                    }
                }
                acc
            } else {
                concat_union(branch_results, cap)
            }
        };
        // Re-sort the merged UNION result so the global ORDER BY is honoured.
        // Each branch was sorted independently; concatenation breaks the global
        // order. Apply the LIMIT after sorting so the top-N is correct.
        if g.count > 1 {
            sort_result_by_exprs(&mut result, &g.order_exprs);
        }
        // Plain UNION (not UNION ALL) deduplicates rows across branches.
        // UNION ALL keeps all rows; SELECT DISTINCT deduplicates the final result.
        if g.count > 1 && !g.union_all && !mixed {
            result = stable_dedup(result);
        }
        // DISTINCT: stable first-occurrence dedup on the full row tuple, then
        // apply the deferred per-query LIMIT. This path is only entered when
        // the query carried SELECT DISTINCT; non-distinct queries are untouched.
        if g.distinct && !head_only_distinct {
            result = stable_dedup(result);
            if let Some(n) = g.limit {
                // OFFSET is dropped below, so keep limit + offset rows here.
                let n = n as usize + g.offset.unwrap_or(0) as usize;
                if result.rows.len() > n {
                    result.rows.truncate(n);
                    result.truncated = true;
                    result.row_count = result.rows.len() as u64;
                }
            }
        }

        // Union-wide LIMIT (+ OFFSET, skipped below) once the rows are globally
        // sorted and deduplicated.
        if g.count > 1 {
            if let Some(lim) = g.union_limit {
                let keep = (lim as usize).saturating_add(g.offset.unwrap_or(0) as usize);
                if result.rows.len() > keep {
                    result.rows.truncate(keep);
                    result.truncated = true;
                    result.row_count = result.rows.len() as u64;
                }
            }
        }

        // INTERSECT: drain each INTERSECT branch result and intersect row-sets.
        // E-06: use canonical_distinct_key so Int(1) == Float(1.0) and NaN is
        // handled consistently, matching COUNT DISTINCT semantics.
        for _ in 0..g.intersect_count {
            let right = it
                .next()
                .expect("flat results shorter than groups describe (intersect)");
            // Build a set of right-side row keys.
            let right_set: std::collections::HashSet<String> = right
                .rows
                .iter()
                .map(|row| row_canonical_key(row))
                .collect();
            result
                .rows
                .retain(|row| right_set.contains(&row_canonical_key(row)));
            result.truncated |= right.truncated;
        }
        // Dedup the intersect result (INTERSECT has DISTINCT semantics).
        if g.intersect_count > 0 {
            result = stable_dedup(result);
        }

        // EXCEPT: drain each EXCEPT branch result and subtract row-sets.
        for _ in 0..g.except_count {
            let right = it
                .next()
                .expect("flat results shorter than groups describe (except)");
            let right_set: std::collections::HashSet<String> = right
                .rows
                .iter()
                .map(|row| row_canonical_key(row))
                .collect();
            result
                .rows
                .retain(|row| !right_set.contains(&row_canonical_key(row)));
            result.truncated |= right.truncated;
        }
        // Dedup the except result (EXCEPT has DISTINCT semantics).
        if g.except_count > 0 {
            result = stable_dedup(result);
        }

        // Recompute row_count after any set operations.
        if g.intersect_count > 0 || g.except_count > 0 {
            result.row_count = result.rows.len() as u64;
        }

        // ORDER BY on an INTERSECT/EXCEPT result: the keys may be expressions over
        // the output columns (`ORDER BY LENGTH(t)`), which no column lookup finds.
        if g.intersect_count > 0 || g.except_count > 0 {
            sort_result_by_exprs(&mut result, &g.order_exprs);
        }

        // OFFSET: skip the first n rows (applied after all sorting/dedup/set ops).
        if let Some(n) = g.offset {
            let n = n as usize;
            if n > 0 && !result.rows.is_empty() {
                let drop = n.min(result.rows.len());
                result.rows.drain(..drop);
                result.row_count = result.rows.len() as u64;
            }
        }

        if g.count > 1 {
            if let Some(lim) = g.union_limit {
                let lim = lim as usize;
                if result.rows.len() > lim {
                    result.rows.truncate(lim);
                    result.truncated = true;
                    result.row_count = result.rows.len() as u64;
                }
            }
        }

        // LIMIT: re-apply the user LIMIT after OFFSET and set ops. When OFFSET is
        // present the scan may have collected more rows than limit to account for
        // skipping; for INTERSECT/EXCEPT the LIMIT was deferred from the scan so
        // the set operation sees all rows and the cap applies to the final result.
        if g.offset.is_some() || g.count == 1 || g.intersect_count > 0 || g.except_count > 0 {
            if let Some(n) = g.limit {
                let n = n as usize;
                if result.rows.len() > n {
                    result.rows.truncate(n);
                    result.truncated = true;
                    result.row_count = result.rows.len() as u64;
                }
            }
        }

        out.push(result);
    }
    out
}

/// Stable first-occurrence row dedup: keep the first row for each unique key,
/// preserving original order. Uses `Debug` formatting as a total canonical key
/// (handles `Float(NaN)` without panic; allocation is acceptable since dedup is
/// query-result post-processing, not per-object hot path).
/// Canonical key for a result row: joins each value's canonical_distinct_key
/// with a separator. Ensures Int(1) == Float(1.0) and 0.0 == -0.0.
fn row_canonical_key(row: &[QueryValue]) -> String {
    row.iter()
        .map(canonical_distinct_key_pub)
        .collect::<Vec<_>>()
        .join("\x00")
}

fn stable_dedup(mut r: QueryResult) -> QueryResult {
    use std::collections::HashSet;
    let mut seen: HashSet<String> = HashSet::with_capacity(r.rows.len());
    r.rows.retain(|row| seen.insert(row_canonical_key(row)));
    r.row_count = r.rows.len() as u64;
    r
}

/// Warm REPL cache: heap scanned ONCE, resident tables kept alive so
/// resident-only queries (see `QueryPlan::is_resident_only`) can be re-served
/// without re-scanning. REPL-ONLY — never used by the one-shot query/analyze
/// paths, which keep a byte/RSS-identity contract.
pub struct ReplCache {
    pub p1: crate::pass1::Pass1,
    pub n: usize,
    pub shallow: Vec<u32>,
    pub class_ids: Vec<u32>,
    pub dfn: Option<Vec<u32>>,
    pub id_size: usize,
    pub reachable_only: bool,
    pub source: crate::source::HprofSource,
    /// Dense-object-index → class-histogram row (same mapping as Pass2.class_idx).
    /// Used to resolve `@classOf`/`@displayName` in the REPL cached query path.
    pub class_idx: Vec<u32>,
    /// Class-histogram row names (indexed by class_idx values).
    pub class_names: Vec<String>,
    /// Per-dense-index byte offsets of each object's HPROF record in the
    /// decompressed stream, captured during pass1. Used by jsonify() and array
    /// subscript to seek directly to any object without re-scanning the dump.
    /// Empty when the dump was loaded without offset capture (should not happen
    /// in practice — `build_with_progress` always sets `capture_hprof_offsets`).
    pub offsets: Vec<u64>,
    /// Decoded String values, built on the first `toString(s)` query and kept
    /// for the session (building them re-reads the whole dump).
    pub string_values_memo: std::sync::OnceLock<std::collections::HashMap<u32, String>>,
    /// Dense indices in HPROF record (file) order, or `None` when dense order
    /// already is file order (or offsets are unavailable). See [`ReplCache::file_order`].
    pub file_order_memo: std::sync::OnceLock<Option<Vec<u32>>>,
}

/// String dense index → `(owner_class, field_label)` referrers.
pub type StringReferrers = std::collections::HashMap<u32, Vec<(String, String)>>;

/// Decodes the Strings with the given dense indices (map keys outside the batch).
pub type KeyResolver<'a> =
    dyn FnMut(&[u32]) -> std::io::Result<std::collections::HashMap<u32, String>> + 'a;

/// Coverage numbers of `ReplCache::scan_strings_in_batches`.
#[derive(Debug, Clone, Copy)]
pub struct StringScanStats {
    /// Non-empty `java.lang.String` instances found in the dump.
    pub total: usize,
    /// Of those, how many had their backing array decoded and scanned.
    pub decoded: usize,
    /// Number of batches the Strings were processed in.
    pub batches: usize,
}

impl ReplCache {
    /// Dense indices in the order the scan pipeline visits objects (HPROF record
    /// order). Dense indices are address-sorted, so a resident walk over
    /// `0..n` would visit objects in a different order than the scan, making
    /// unordered `LIMIT n`, tie winners and unsorted row order differ between
    /// the cached and the scanned answer. `None` = dense order already is file
    /// order (or the offsets are unavailable): walk `0..n`.
    pub fn file_order(&self) -> Option<&[u32]> {
        self.file_order_memo
            .get_or_init(|| {
                if self.offsets.len() != self.n {
                    return None;
                }
                let mut prev = 0u64;
                let mut sorted = true;
                for &o in &self.offsets {
                    if o == 0 {
                        continue;
                    }
                    if o < prev {
                        sorted = false;
                        break;
                    }
                    prev = o;
                }
                if sorted {
                    return None;
                }
                let mut v: Vec<u32> = (0..self.n as u32).collect();
                v.sort_by_key(|&i| (self.offsets[i as usize], i));
                Some(v)
            })
            .as_deref()
    }

    /// Decoded String values for `toString(s)`, computed once per session.
    pub fn string_values_cached(&self) -> std::collections::HashMap<u32, String> {
        self.string_values_memo
            .get_or_init(|| self.build_string_values().unwrap_or_default())
            .clone()
    }

    pub fn build(
        source: &crate::source::HprofSource,
        reachable_only: bool,
    ) -> std::io::Result<ReplCache> {
        Self::build_with_progress(source, reachable_only, &mut |_, _| {})
    }

    /// Like `build` but fires `progress(phase, fraction)` between phases so
    /// callers can update a UI progress bar.  Called at:
    ///   - `("pass1_a", 1.0)` after the first Pass1 (for p1_owned)
    ///   - `("pass1_b", 1.0)` after the second Pass1 (for Pass2)
    ///   - `("pass2",   1.0)` after Pass2 completes
    pub fn build_with_progress(
        source: &crate::source::HprofSource,
        reachable_only: bool,
        progress: &mut dyn FnMut(&str, f32),
    ) -> std::io::Result<ReplCache> {
        let opts = crate::AnalyzeOptions {
            reachable_only,
            ..crate::AnalyzeOptions::default()
        };
        let source_cache = source.clone();
        let mut p1_owned = crate::pass1::Pass1::run(&source_cache, true)?;
        let offsets = std::mem::take(&mut p1_owned.hprof_offsets);
        progress("pass1_a", 1.0);
        let p1_for_pass2 = crate::pass1::Pass1::run(&source_cache, false)?;
        progress("pass1_b", 1.0);
        let flat: Vec<(Query, QueryPlan)> = Vec::new();
        let mut empty = std::collections::HashMap::new();
        let mut empty_exists = std::collections::HashMap::new();
        let (g, _, shallow_c, class_idx_c, ..) = crate::pass2::Pass2::build(
            &source_cache,
            p1_for_pass2,
            crate::cvec::Codec::Deflate9,
            &opts,
            &flat,
            &mut empty,
            &mut empty_exists,
        )?;
        progress("pass2", 1.0);
        let n = g.n;
        // g.shallow / g.class_idx are emptied during build (compressed). Restore.
        let shallow: Vec<u32> = shallow_c.restore()?;
        let class_idx: Vec<u32> = class_idx_c.restore()?;
        let class_names: Vec<String> = g
            .class_names
            .iter()
            .map(|n| crate::report::format::pretty_class_name(n))
            .collect();
        let class_ids = p1_owned.class_ids.clone();
        let dfn = if reachable_only {
            Some(
                crate::rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets)
                    .dfn,
            )
        } else {
            None
        };
        let id_size = p1_owned.id_size as usize;
        let cache = ReplCache {
            p1: p1_owned,
            n,
            shallow,
            class_ids,
            class_idx,
            class_names,
            dfn,
            id_size,
            reachable_only,
            source: source.clone(),
            offsets,
            string_values_memo: std::sync::OnceLock::new(),
            file_order_memo: std::sync::OnceLock::new(),
        };
        // Write offsets.bin to the default cache dir so future `heap query` runs
        // can use jsonify without a prior `heap load`. Ignore errors — the query
        // still works via the in-memory offsets captured above.
        #[cfg(feature = "native")]
        if let Ok(cd) = crate::cache::CacheDir::for_dump(std::path::Path::new(source.file_path())) {
            if !cd.has_hprof_offsets() && !cache.offsets.is_empty() {
                let _ = cd.write_hprof_offsets(&cache.offsets);
            }
        }
        Ok(cache)
    }

    /// Assemble a warm session from the on-disk cache (`<dump>.hprof-cache/`)
    /// WITHOUT reading the dump: no pass 1, no pass 2, no GC-reachability DFS.
    ///
    /// Needs a valid cache written with `--cache` (the `kind`/`class_ids` tables
    /// in `arrays.bin`) plus `offsets.bin`. `Ok(Err(reason))` says in one line
    /// why the cache cannot serve (callers fall back to [`ReplCache::build`]).
    /// GC-reachability for `reachable_only` comes from the cached `idom` array:
    /// an object the dominator pass never reached keeps the `u32::MAX` sentinel.
    #[cfg(feature = "native")]
    pub fn from_disk(
        source: &crate::source::HprofSource,
        reachable_only: bool,
    ) -> std::io::Result<Result<ReplCache, String>> {
        use crate::cache::CacheDir;
        let path = std::path::Path::new(source.file_path());
        if !path.exists() {
            return Ok(Err("not a file on disk".into()));
        }
        let Some(cd) = CacheDir::existing_for_dump(path) else {
            return Ok(Err(
                "no disk cache for this dump (or the dump changed since it was written: \
                 size/mtime differ); run `heap report --cache <dump>`"
                    .into(),
            ));
        };
        if let Some(why) = cd.query_cache_problem() {
            return Ok(Err(why));
        }
        let (Some(snap), Some((kind, class_ids)), Some(shallow), Some(class_idx)) = (
            cd.read_pass1()?,
            cd.read_query_tables()?,
            cd.read_shallow()?,
            cd.read_class_idx()?,
        ) else {
            return Ok(Err(
                "cache is incomplete; run `heap report --cache <dump>`".into()
            ));
        };
        let n = kind.len();
        if class_ids.len() != n || shallow.len() != n || class_idx.len() != n {
            return Ok(Err(
                "cache tables disagree in length (written by different runs); \
                 run `heap cache-clear <dump>` and `heap report --cache <dump>`"
                    .into(),
            ));
        }
        let Some(offsets) = cd.read_hprof_offsets()? else {
            return Ok(Err("cache lacks offsets.bin".into()));
        };
        if offsets.len() != n {
            return Ok(Err(
                "offsets.bin does not match the cached object count".into()
            ));
        }
        let class_names = cd.read_class_names()?.unwrap_or_default();
        if class_names.is_empty() {
            return Ok(Err("cache lacks the class name table".into()));
        }
        let dfn = if reachable_only {
            let Some(mut idom) = cd.read_idom()? else {
                return Ok(Err("cache lacks the dominator array".into()));
            };
            if idom.len() < n {
                return Ok(Err(
                    "cached dominator array is shorter than the object count".into(),
                ));
            }
            idom.truncate(n);
            // Reachable -> 0, unreachable -> u32::MAX (only `!= u32::MAX` is read).
            for v in idom.iter_mut() {
                *v = if *v == u32::MAX { u32::MAX } else { 0 };
            }
            Some(idom)
        } else {
            None
        };
        let id_size = snap.id_size as usize;
        let class_ids_copy = class_ids.clone();
        let p1 = snap.into_query_pass1(kind, class_ids);
        Ok(Ok(ReplCache {
            p1,
            n,
            shallow,
            class_ids: class_ids_copy,
            class_idx,
            class_names,
            dfn,
            id_size,
            reachable_only,
            source: source.clone(),
            offsets,
            string_values_memo: std::sync::OnceLock::new(),
            file_order_memo: std::sync::OnceLock::new(),
        }))
    }

    /// [`ReplCache::from_disk`] when the cache can serve, else a full
    /// [`ReplCache::build`] scan. `warm` reports which one ran.
    pub fn build_or_load(
        source: &crate::source::HprofSource,
        reachable_only: bool,
        warm: &mut bool,
    ) -> std::io::Result<ReplCache> {
        #[cfg(feature = "native")]
        if let Ok(c) = Self::from_disk(source, reachable_only)? {
            *warm = true;
            return Ok(c);
        }
        *warm = false;
        Self::build(source, reachable_only)
    }

    /// Scan the HPROF source and decode all String instance values.
    /// Used by the resident-only query path when `toString(s)` is requested
    /// (that path uses empty blobs so can't capture `value` field pointers
    /// from the cache; this re-scans the file once on demand).
    pub fn build_string_values(&self) -> std::io::Result<std::collections::HashMap<u32, String>> {
        use crate::query::stringvals::{StringCapture, string_values_cap};
        let mut capture = StringCapture::new(string_values_cap());
        self.scan_string_instances(|dense_idx, backing| match backing {
            None => capture.insert_empty(dense_idx),
            Some((arr_addr, coder)) => capture.insert(dense_idx, arr_addr, coder),
        })?;
        let id_size = self.id_size as u8;
        let source2 = self.source.clone();
        let id_map = &self.p1.id_map;
        capture.decode_all_with(
            move || source2.open(),
            id_size,
            |a| id_map.index_of(a).map(|i| i as u32),
        )
    }

    /// One scan over every `java.lang.String` instance. Calls
    /// `sink(dense_idx, None)` for an empty String (null backing array) and
    /// `sink(dense_idx, Some((backing_array_addr, coder)))` otherwise.
    fn scan_string_instances(
        &self,
        mut sink: impl FnMut(u32, Option<(u64, u8)>),
    ) -> std::io::Result<()> {
        use crate::types::HprofType;

        let resolver = LiveResolver::new(
            &self.p1.class_map,
            &self.p1.strings,
            self.id_size,
            &self.p1.id_map,
            &self.shallow,
        );
        let id_size = self.id_size as u8;
        let ref_width = resolver.ref_width();

        // Collect (value_off, coder_off) for each String class_id we encounter,
        // memoized so we compute it at most once per class.
        let mut off_cache: std::collections::HashMap<u64, Option<(usize, Option<usize>)>> =
            std::collections::HashMap::new();
        let id_map = &self.p1.id_map;
        // Only `java.lang.String` itself: many other classes (`HashMap$Node`,
        // `AtomicReference`, ...) also have an Object field named `value`, and
        // reading it as a String backing array yields no or garbage text.
        let string_class_ids: std::collections::HashSet<u64> = self
            .p1
            .class_map
            .iter()
            .filter(|(_, ci)| {
                self.p1
                    .strings
                    .get(&ci.name_id)
                    .is_some_and(|n| n == "java/lang/String" || n == "java.lang.String")
            })
            .map(|(&addr, _)| addr)
            .collect();

        let source = self.source.clone();
        let open = move || source.open();
        crate::pass2::scan_all_instances(&open, id_size, |obj_addr, class_id, blob| {
            let offs = *off_cache.entry(class_id).or_insert_with(|| {
                if !string_class_ids.contains(&class_id) {
                    return None;
                }
                let value_off = match resolver.field(class_id, "value") {
                    Some((off, HprofType::Object)) => off as usize,
                    _ => return None,
                };
                let coder_off = resolver
                    .field(class_id, "coder")
                    .filter(|&(_, ty)| ty == HprofType::Byte)
                    .map(|(off, _)| off as usize);
                Some((value_off, coder_off))
            });
            let Some((value_off, coder_off)) = offs else {
                return;
            };
            if value_off + ref_width > blob.len() {
                return;
            }
            let mut arr_addr: u64 = 0;
            for &b in &blob[value_off..value_off + ref_width] {
                arr_addr = (arr_addr << 8) | b as u64;
            }
            let Some(dense_idx) = id_map.index_of(obj_addr) else {
                return;
            };
            if arr_addr == 0 {
                // Java "" has a null/zero backing array; record it as empty string
                // so toString("") returns "" instead of null.
                sink(dense_idx as u32, None);
                return;
            }
            let coder = match coder_off {
                Some(co) if co < blob.len() => blob[co],
                _ => crate::pass2::CODER_CHAR_ARRAY,
            };
            sink(dense_idx as u32, Some((arr_addr, coder)));
        })
    }

    /// Scan ALL Strings of the dump in bounded batches, never truncating.
    ///
    /// One scan records a compact `(dense_idx, backing_array_addr, coder)` triple
    /// per non-empty String (16 bytes each). The triples are then processed
    /// `batch_size` at a time: each batch decodes its backing arrays (one
    /// `scan_prim_arrays` pass), attributes its Strings to their referrers (one
    /// record pass) and is handed to `on_batch`; the decoded text is dropped
    /// before the next batch. With a single batch (the common case) this costs
    /// the same as the old unbounded path.
    ///
    /// A map value's label is its key String's text even when that key landed in
    /// another batch: such keys are decoded on demand (one extra array scan per
    /// batch that needs it).
    pub fn scan_strings_in_batches(
        &self,
        batch_size: usize,
        progress: &mut dyn FnMut(&str),
        on_batch: &mut dyn FnMut(&std::collections::HashMap<u32, String>, &StringReferrers),
    ) -> std::io::Result<StringScanStats> {
        let batch_size = batch_size.max(1);
        progress("collecting Strings");
        // (dense_idx, backing array, coder), sorted by dense index so a key String
        // outside the current batch can be found by binary search.
        let mut refs: Vec<(u32, u64, u8)> = Vec::new();
        self.scan_string_instances(|dense_idx, backing| {
            if let Some((arr_addr, coder)) = backing {
                refs.push((dense_idx, arr_addr, coder));
            }
        })?;
        refs.sort_unstable_by_key(|r| r.0);
        let total = refs.len();
        let batches = total.div_ceil(batch_size);
        let mut decoded = 0usize;
        let id_size = self.id_size as u8;
        for (bi, chunk) in refs.chunks(batch_size).enumerate() {
            if batches > 1 {
                progress(&format!("decoding batch {}/{batches}", bi + 1));
            } else {
                progress("decoding Strings");
            }
            let mut capture = crate::query::stringvals::StringCapture::new(usize::MAX);
            for &(dense_idx, arr_addr, coder) in chunk {
                capture.insert(dense_idx, arr_addr, coder);
            }
            let source = self.source.clone();
            let values = capture.decode_all(move || source.open(), id_size)?;
            decoded += values.len();
            progress("scanning referrers");
            let idxs: std::collections::HashSet<u32> = values.keys().copied().collect();
            // Map keys that live in another batch: decode just those Strings.
            let mut resolve_keys =
                |ids: &[u32]| -> std::io::Result<std::collections::HashMap<u32, String>> {
                    let mut cap = crate::query::stringvals::StringCapture::new(usize::MAX);
                    for id in ids {
                        if let Ok(i) = refs.binary_search_by_key(id, |r| r.0) {
                            cap.insert(refs[i].0, refs[i].1, refs[i].2);
                        }
                    }
                    let source = self.source.clone();
                    cap.decode_all(move || source.open(), id_size)
                };
            let attribution = self.build_string_referrers(&idxs, &values, &mut resolve_keys)?;
            on_batch(&values, &attribution);
        }
        Ok(StringScanStats {
            total,
            decoded,
            batches,
        })
    }

    /// Scan all instances and record which (owner_class, field_label) holds
    /// a reference to each String object in `string_dense_idxs`.
    ///
    /// `string_values` is the dense_idx→text map so that when a Map Entry's
    /// `key` field points to a String, we can use its text as the field label
    /// instead of the generic "value", producing attribution like
    /// `(java.util.HashMap, apiKey)` rather than `(HashMap$Entry, value)`.
    ///
    /// Also scans OBJ_ARRAY_DUMP records so that the backing `table` arrays of
    /// HashMap / Hashtable / Properties are traversed.
    ///
    /// Returns `HashMap<string_dense_idx, Vec<(owner_class_name, field_label)>>`.
    // Called from main.rs (binary), not from the lib — suppress spurious dead_code lint.
    #[allow(dead_code)]
    pub fn build_string_referrers(
        &self,
        string_dense_idxs: &std::collections::HashSet<u32>,
        string_values: &std::collections::HashMap<u32, String>,
        key_resolver: &mut KeyResolver,
    ) -> std::io::Result<std::collections::HashMap<u32, Vec<(String, String)>>> {
        use crate::pass2::Record;
        use crate::types::HprofType;

        let id_size = self.id_size as u8;
        let ref_width = self.id_size;
        let id_map = &self.p1.id_map;
        let class_map = &self.p1.class_map;
        let strings = &self.p1.strings;

        // Resolve the dot-form name for each class.
        let mut class_names: std::collections::HashMap<u64, String> =
            std::collections::HashMap::with_capacity(class_map.len());
        for (&addr, ci) in class_map {
            if let Some(raw) = strings.get(&ci.name_id) {
                class_names.insert(addr, raw.replace('/', "."));
            }
        }

        // String class IDs — skip attributing String→String references.
        let string_class_ids: std::collections::HashSet<u64> = class_names
            .iter()
            .filter(|(_, n)| *n == "java.lang.String")
            .map(|(&id, _)| id)
            .collect();

        // Map entry class IDs — these need special key→value attribution.
        // Covers HashMap$Entry, LinkedHashMap$Entry, Hashtable$Entry,
        // ConcurrentHashMap$Node, WeakHashMap$Entry, LinkedList$Node,
        // Properties (inherits Hashtable), and similar naming patterns.
        let is_map_entry = |name: &str| -> bool {
            let s = name.to_ascii_lowercase();
            s.contains("$entry")
                || s.contains("$node")
                || s.contains("mapentry")
                || (s.contains("entry")
                    && (s.contains("map") || s.contains("hash") || s.contains("table")))
        };

        let field_type_width = |t: HprofType| -> usize {
            match t {
                HprofType::Object => ref_width,
                HprofType::Boolean | HprofType::Byte => 1,
                HprofType::Char | HprofType::Short => 2,
                HprofType::Float | HprofType::Int => 4,
                HprofType::Double | HprofType::Long => 8,
            }
        };

        // Compute all Object-typed (field_name, byte_offset) pairs for a class,
        // walking the super-chain (subclass fields first, matching HPROF layout).
        let compute_obj_fields = |class_id: u64| -> Option<Vec<(String, usize)>> {
            let mut chain: Vec<u64> = Vec::new();
            let mut cur = class_id;
            loop {
                chain.push(cur);
                match class_map.get(&cur) {
                    Some(ci) if ci.super_id != 0 => cur = ci.super_id,
                    _ => break,
                }
            }
            let mut fields: Vec<(String, usize)> = Vec::new();
            let mut offset = 0usize;
            for caddr in &chain {
                let ci = class_map.get(caddr)?;
                for &(fname_id, ftype) in &ci.fields {
                    let w = field_type_width(ftype);
                    if ftype == HprofType::Object {
                        let fname = strings
                            .get(&fname_id)
                            .cloned()
                            .unwrap_or_else(|| fname_id.to_string());
                        fields.push((fname, offset));
                    }
                    offset += w;
                }
            }
            Some(fields)
        };

        // Helper: read a ref-width big-endian address from blob[offset..].
        let read_ref = |blob: &[u8], offset: usize| -> Option<u64> {
            if offset + ref_width > blob.len() {
                return None;
            }
            let mut addr: u64 = 0;
            for &b in &blob[offset..offset + ref_width] {
                addr = (addr << 8) | b as u64;
            }
            if addr == 0 { None } else { Some(addr) }
        };

        // Helper: look up whether an object address is a known String dense_idx,
        // and if so return its text.
        let addr_to_string = |addr: u64| -> Option<(u32, &str)> {
            let didx = id_map.index_of(addr)? as u32;
            if string_dense_idxs.contains(&didx) {
                Some((
                    didx,
                    string_values.get(&didx).map(String::as_str).unwrap_or(""),
                ))
            } else {
                None
            }
        };

        let mut field_cache: std::collections::HashMap<u64, Option<Vec<(String, usize)>>> =
            std::collections::HashMap::new();

        // Phase 1: single-pass scan with scan_all_records.
        // For each Instance: attribute Object-typed fields to string referents.
        //   - If the instance is a Map Entry: read `key` and `value` fields,
        //     and if key is a String, label the value attribution as that key text.
        //   - Otherwise: use the class-name + field-name as attribution.
        // For each ObjArray: iterate element references and attribute each
        //   String element as `(array_class_short_name, [n])`.
        let mut result: std::collections::HashMap<u32, Vec<(String, String)>> =
            std::collections::HashMap::new();

        // Attribute a Map entry's String value to its String key's text (label
        // `value` when the key is not a captured String); the String key itself is
        // attributed as `key`.
        let emit_entry = |result: &mut std::collections::HashMap<u32, Vec<(String, String)>>,
                          pending: &mut Vec<(u32, String, u32)>,
                          container: &str,
                          key_addr: Option<u64>,
                          val_addr: Option<u64>| {
            if let Some(va) = val_addr {
                if let Some((val_didx, _)) = addr_to_string(va) {
                    let label = key_addr
                        .and_then(addr_to_string)
                        .map(|(_, kt)| kt.to_owned());
                    match label {
                        Some(label) => result
                            .entry(val_didx)
                            .or_default()
                            .push((container.to_owned(), label)),
                        // Key outside this batch (or not a String): resolve after the scan.
                        None => match key_addr.and_then(|a| id_map.index_of(a)) {
                            Some(kd) => pending.push((val_didx, container.to_owned(), kd as u32)),
                            None => result
                                .entry(val_didx)
                                .or_default()
                                .push((container.to_owned(), "value".to_owned())),
                        },
                    }
                }
            }
            if let Some(ka) = key_addr {
                if let Some((key_didx, _)) = addr_to_string(ka) {
                    result
                        .entry(key_didx)
                        .or_default()
                        .push((container.to_owned(), "key".to_owned()));
                }
            }
        };

        // `java.lang.ProcessEnvironment$Variable` / `$Value` wrap the env var
        // name / value String in a `str` field. Remember those class ids, the
        // histogram rows of their instances, and (during the scan) obj → str.
        let is_env_wrapper_name = |n: &str| {
            n.ends_with("ProcessEnvironment$Variable") || n.ends_with("ProcessEnvironment$Value")
        };
        let wrapper_class_ids: std::collections::HashSet<u64> = class_names
            .iter()
            .filter(|(_, n)| is_env_wrapper_name(n))
            .map(|(&id, _)| id)
            .collect();
        let wrapper_rows: std::collections::HashSet<u32> = self
            .class_names
            .iter()
            .enumerate()
            .filter(|(_, n)| is_env_wrapper_name(&n.replace('/', ".")))
            .map(|(i, _)| i as u32)
            .collect();
        let is_wrapper = |addr: Option<u64>| -> bool {
            !wrapper_rows.is_empty()
                && addr
                    .and_then(|a| id_map.index_of(a))
                    .and_then(|d| self.class_idx.get(d))
                    .is_some_and(|r| wrapper_rows.contains(r))
        };
        let mut wrapper_str: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
        let mut deferred: Vec<(String, Option<u64>, Option<u64>)> = Vec::new();
        // (value dense idx, container, key dense idx) whose key text is not in this batch.
        let mut pending: Vec<(u32, String, u32)> = Vec::new();

        let source = self.source.clone();
        let open = move || source.open();
        crate::pass2::scan_all_records(&open, id_size, |record| {
            match record {
                Record::Instance(obj_addr, class_id, blob) => {
                    if string_class_ids.contains(&class_id) {
                        return;
                    }
                    if wrapper_class_ids.contains(&class_id) {
                        let wfields = field_cache
                            .entry(class_id)
                            .or_insert_with(|| compute_obj_fields(class_id));
                        if let Some(fields) = wfields {
                            if let Some((_, off)) = fields.iter().find(|(n, _)| n == "str") {
                                if let Some(sa) = read_ref(blob, *off) {
                                    wrapper_str.insert(obj_addr, sa);
                                }
                            }
                        }
                        return;
                    }
                    let owner_class = match class_names.get(&class_id) {
                        Some(n) => n,
                        None => return,
                    };

                    // For Map entry types, try to read key→value and produce
                    // attribution like (HashMap, "apiKey") for the value String.
                    if is_map_entry(owner_class) {
                        let obj_fields = field_cache
                            .entry(class_id)
                            .or_insert_with(|| compute_obj_fields(class_id));
                        let fields = match obj_fields {
                            Some(f) => f,
                            None => return,
                        };
                        // Find "key" and "value" fields.
                        let mut key_addr: Option<u64> = None;
                        let mut val_addr: Option<u64> = None;
                        for (fname, offset) in fields.iter() {
                            if fname == "key" {
                                key_addr = read_ref(blob, *offset);
                            } else if fname == "value" {
                                val_addr = read_ref(blob, *offset);
                            }
                        }
                        let container = owner_class
                            .split('$')
                            .next()
                            .unwrap_or(owner_class)
                            .to_owned();
                        // ProcessEnvironment maps wrap both key and value in
                        // Variable/Value objects (`str` field): resolve after the scan.
                        if is_wrapper(key_addr) || is_wrapper(val_addr) {
                            deferred.push((container, key_addr, val_addr));
                            return;
                        }
                        emit_entry(&mut result, &mut pending, &container, key_addr, val_addr);
                        return;
                    }

                    // Generic instance: attribute each Object field.
                    let obj_fields = field_cache
                        .entry(class_id)
                        .or_insert_with(|| compute_obj_fields(class_id));
                    let fields = match obj_fields {
                        Some(f) => f,
                        None => return,
                    };
                    for (field_name, offset) in fields.iter() {
                        if let Some(ref_addr) = read_ref(blob, *offset) {
                            if let Some((didx, _)) = addr_to_string(ref_addr) {
                                result
                                    .entry(didx)
                                    .or_default()
                                    .push((owner_class.clone(), field_name.clone()));
                            }
                        }
                    }
                }
                Record::ObjArray(addr, array_class_id, _count, elem_bytes) => {
                    // Attribute each String element in an object array.
                    // Only emit attribution when the array itself has a meaningful class name
                    // (skip raw Object[] used as generic backing storage unless we know the
                    // parent container — that would require two-pass resolution).
                    let arr_class = class_names
                        .get(&array_class_id)
                        .map(String::as_str)
                        .unwrap_or("");
                    // Skip java.lang.Object[] — too generic; noise ratio is high.
                    if arr_class == "java.lang.Object[]" || arr_class.is_empty() {
                        return;
                    }
                    let _ = addr; // array address unused for now
                    let mut off = 0usize;
                    while off + ref_width <= elem_bytes.len() {
                        let mut ref_addr: u64 = 0;
                        for &b in &elem_bytes[off..off + ref_width] {
                            ref_addr = (ref_addr << 8) | b as u64;
                        }
                        if ref_addr != 0 {
                            if let Some((didx, _)) = addr_to_string(ref_addr) {
                                result
                                    .entry(didx)
                                    .or_default()
                                    .push((arr_class.to_owned(), "[]".to_owned()));
                            }
                        }
                        off += ref_width;
                    }
                }
                Record::PrimArray(..) => {}
            }
        })?;

        for (container, key_addr, val_addr) in deferred {
            let unwrap = |a: Option<u64>| a.map(|a| wrapper_str.get(&a).copied().unwrap_or(a));
            emit_entry(
                &mut result,
                &mut pending,
                &container,
                unwrap(key_addr),
                unwrap(val_addr),
            );
        }

        if !pending.is_empty() {
            let mut ids: Vec<u32> = pending.iter().map(|p| p.2).collect();
            ids.sort_unstable();
            ids.dedup();
            let texts = key_resolver(&ids)?;
            for (val_didx, container, key_didx) in pending {
                let label = texts
                    .get(&key_didx)
                    .cloned()
                    .unwrap_or_else(|| "value".to_owned());
                result.entry(val_didx).or_default().push((container, label));
            }
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::model::QueryColumn;
    use crate::query::parse::parse;
    use crate::query::plan::plan_query;

    /// Parse+plan+optimize an OQL string exactly as the REPL's `run_one` does,
    /// so plans match the scan path bit-for-bit.
    fn parse_plan_opt(oql: &str) -> (crate::query::ast::Query, QueryPlan) {
        let q = crate::query::parse::parse_or_report(oql).expect("parse");
        let plan = crate::query::plan::plan_query(&q, 0).expect("plan");
        let plan = crate::query::optimize::optimize(
            plan,
            &q,
            &crate::query::optimize::SchemaStats::default(),
        );
        (q, plan)
    }

    #[test]
    fn from_subquery_projected_rows_path_filters_and_orders() {
        let q = parse(
            "SELECT idx, ret FROM (SELECT @objectId AS idx, @retainedHeapSize AS ret FROM java.lang.String) x \
             WHERE ret > 1000 ORDER BY ret DESC LIMIT 2",
        )
        .unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert!(
            can_run_from_subquery_projected_rows(&q),
            "query should be row-projectable"
        );

        let inner = QueryResult {
            name: "inner".to_string(),
            oql: String::new(),
            columns: vec![
                QueryColumn {
                    name: "idx".to_string(),
                },
                QueryColumn {
                    name: "ret".to_string(),
                },
            ],
            rows: vec![
                vec![QueryValue::Int(1), QueryValue::Int(500)],
                vec![QueryValue::Int(2), QueryValue::Int(3000)],
                vec![QueryValue::Int(3), QueryValue::Int(1500)],
                vec![QueryValue::Int(4), QueryValue::Int(2000)],
            ],
            row_count: 4,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };

        let out = run_from_subquery_projected_rows(&q, &plan, &inner);
        assert!(out.error.is_none(), "unexpected error: {:?}", out.error);
        assert_eq!(out.row_count, 2);
        assert_eq!(out.rows.len(), 2);
        assert_eq!(out.rows[0], vec![QueryValue::Int(2), QueryValue::Int(3000)]);
        assert_eq!(out.rows[1], vec![QueryValue::Int(4), QueryValue::Int(2000)]);
    }

    /// Collect a canonical set of row-identifying values from a set of results:
    /// object refs by dense index, and scalars tagged distinctly so a COUNT(*)
    /// or @objectId value never collides with an ObjRef index.
    fn addr_set(results: &[QueryResult]) -> std::collections::BTreeSet<u64> {
        let mut s = std::collections::BTreeSet::new();
        for r in results {
            for row in &r.rows {
                for v in row {
                    match v {
                        QueryValue::ObjRef { index, .. } => {
                            s.insert(*index);
                        }
                        QueryValue::Int(i) => {
                            s.insert(*i as u64 | (1u64 << 62));
                        }
                        _ => {}
                    }
                }
            }
        }
        s
    }

    #[test]
    fn resident_only_matches_scan_path() {
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let cache = ReplCache::build(&crate::source::HprofSource::from(path), true).expect("cache");

        // Aggregate queries (COUNT(*)) are intentionally excluded here: the scan
        // path computes DFN only after the full scan completes, so aggregate
        // executors (which never capture per-row source indices) cannot be
        // retroactively filtered by reachability. That known limitation is tested
        // separately in aggregate_reachability_consistent_with_filter.
        for oql in [
            "SELECT @objectAddress FROM java.lang.Thread",
            "SELECT @objectAddress FROM INSTANCEOF java.lang.Thread",
        ] {
            let (q, plan) = parse_plan_opt(oql);
            assert!(plan.is_resident_only(), "{oql} must be resident-only");

            let cache_out =
                run_resident_only(&cache, &[(q.clone(), plan.clone())], true).expect("cache run");
            let scan_out = run_single_dump(path, &[(q, plan)], true).expect("scan run");

            assert_eq!(cache_out.len(), scan_out.len(), "result count for {oql}");
            assert_eq!(
                cache_out[0].row_count, scan_out[0].row_count,
                "row_count for {oql}: cache={} scan={}",
                cache_out[0].row_count, scan_out[0].row_count
            );
            assert_eq!(
                addr_set(&cache_out),
                addr_set(&scan_out),
                "row-value set parity for {oql}"
            );
        }
    }

    #[test]
    fn resident_only_matches_scan_path_more() {
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let cache = ReplCache::build(&crate::source::HprofSource::from(path), true).expect("cache");

        for oql in [
            "SELECT * FROM java.lang.Thread",
            "SELECT classof(t) FROM java.lang.Thread t",
            "SELECT @objectId FROM java.lang.String",
            "SELECT @objectAddress FROM java.lang.Thread \
             UNION SELECT @objectAddress FROM java.util.HashMap",
        ] {
            let (q, plan) = parse_plan_opt(oql);
            assert!(
                plan.is_resident_only(),
                "{oql} is expected resident-only for this test"
            );

            let cache_out =
                run_resident_only(&cache, &[(q.clone(), plan.clone())], true).expect("cache run");
            let scan_out = run_single_dump(path, &[(q, plan)], true).expect("scan run");

            assert_eq!(
                cache_out.len(),
                scan_out.len(),
                "result count for {oql}: cache={} scan={}",
                cache_out.len(),
                scan_out.len()
            );
            assert_eq!(
                cache_out[0].row_count, scan_out[0].row_count,
                "row_count for {oql}: cache={} scan={}",
                cache_out[0].row_count, scan_out[0].row_count
            );
            assert_eq!(
                addr_set(&cache_out),
                addr_set(&scan_out),
                "row-value set parity for {oql}"
            );
        }
    }

    #[test]
    fn aggregate_reachability_consistent_with_filter() {
        // COUNT(*) with --reachable-only must return the same count as a
        // row-mode query filtered to the same set. Before the fix, aggregate
        // executors ignored the reachability pre-filter and counted ALL objects.
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let meta = std::fs::metadata(path);
        match meta {
            Ok(m) if m.len() >= 1024 => {}
            _ => return, // fixture absent (CI without LFS)
        }
        let cache = ReplCache::build(&crate::source::HprofSource::from(path), true).expect("cache");

        let (q_count, plan_count) = parse_plan_opt("SELECT COUNT(*) FROM java.lang.String");
        let (q_rows, plan_rows) = parse_plan_opt("SELECT @objectId FROM java.lang.String");

        let count_out =
            run_resident_only(&cache, &[(q_count, plan_count)], true).expect("count run");
        let rows_out = run_resident_only(&cache, &[(q_rows, plan_rows)], true).expect("rows run");

        let count_val = match &count_out[0].rows[0][0] {
            QueryValue::Int(n) => *n as u64,
            other => panic!("expected Int count, got {other:?}"),
        };
        assert_eq!(
            count_val, rows_out[0].row_count,
            "COUNT(*) ({count_val}) must match row-mode count ({}) with --reachable-only",
            rows_out[0].row_count
        );

        // With --all (no reachability filter), both must agree on the larger total.
        let (q_count2, plan_count2) = parse_plan_opt("SELECT COUNT(*) FROM java.lang.String");
        let (q_rows2, plan_rows2) = parse_plan_opt("SELECT @objectId FROM java.lang.String");
        let count_all =
            run_resident_only(&cache, &[(q_count2, plan_count2)], false).expect("count-all run");
        let rows_all =
            run_resident_only(&cache, &[(q_rows2, plan_rows2)], false).expect("rows-all run");
        let count_all_val = match &count_all[0].rows[0][0] {
            QueryValue::Int(n) => *n as u64,
            other => panic!("expected Int, got {other:?}"),
        };
        assert_eq!(
            count_all_val, rows_all[0].row_count,
            "COUNT(*) and row-mode must agree with --all too"
        );
        // --all should return >= reachable-only (unreachable objects are a superset).
        assert!(
            count_all_val >= count_val,
            "--all count ({count_all_val}) must be >= reachable-only count ({count_val})"
        );
    }

    #[test]
    fn where_instanceof_supertype_matches_all_strings() {
        // Regression guard for BUG-12: `WHERE s INSTANCEOF java.lang.Object`
        // on a String scan must include all String rows.
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let meta = std::fs::metadata(path);
        match meta {
            Ok(m) if m.len() >= 1024 => {}
            _ => return, // fixture absent (CI without LFS)
        }
        let cache = ReplCache::build(&crate::source::HprofSource::from(path), true).expect("cache");

        let (q_all, plan_all) = parse_plan_opt("SELECT COUNT(*) FROM java.lang.String");
        let (q_obj, plan_obj) = parse_plan_opt(
            "SELECT COUNT(*) FROM java.lang.String s WHERE s INSTANCEOF java.lang.Object",
        );

        let all_out = run_resident_only(&cache, &[(q_all, plan_all)], true).expect("all run");
        let obj_out = run_resident_only(&cache, &[(q_obj, plan_obj)], true).expect("obj run");

        let all_n = match &all_out[0].rows[0][0] {
            QueryValue::Int(n) => *n as u64,
            other => panic!("expected Int, got {other:?}"),
        };
        let obj_n = match &obj_out[0].rows[0][0] {
            QueryValue::Int(n) => *n as u64,
            other => panic!("expected Int, got {other:?}"),
        };

        assert_eq!(
            obj_n, all_n,
            "String rows must satisfy INSTANCEOF java.lang.Object: expected {all_n}, got {obj_n}"
        );
    }

    #[test]
    fn eval_pred_like_filters_null_rows() {
        use crate::query::ast::{Attr, CompareOp, Expr, Predicate, Value};

        let pred = Predicate::Compare {
            lhs: Expr::Attr(Attr::Field("s".into())),
            op: CompareOp::Like,
            rhs: Expr::Lit(Value::Str("h%".into())),
        };
        let cols = vec!["s".to_string()];

        let row_hello = vec![QueryValue::Str("hello".into())];
        let row_null = vec![QueryValue::Null];

        assert_eq!(
            eval_pred_on_row(&pred, &cols, &row_hello),
            Some(true),
            "LIKE should match the hello row"
        );
        assert_eq!(
            eval_pred_on_row(&pred, &cols, &row_null),
            None,
            "LIKE against NULL should be UNKNOWN so WHERE excludes the row"
        );
    }

    #[test]
    fn eval_pred_not_like_filters_null_rows() {
        use crate::query::ast::{Attr, CompareOp, Expr, Predicate, Value};

        let pred = Predicate::Compare {
            lhs: Expr::Attr(Attr::Field("s".into())),
            op: CompareOp::NotLike,
            rhs: Expr::Lit(Value::Str("h%".into())),
        };
        let cols = vec!["s".to_string()];

        let row_hello = vec![QueryValue::Str("hello".into())];
        let row_null = vec![QueryValue::Null];

        assert_eq!(
            eval_pred_on_row(&pred, &cols, &row_hello),
            Some(false),
            "NOT LIKE should reject the hello row"
        );
        assert_eq!(
            eval_pred_on_row(&pred, &cols, &row_null),
            None,
            "NOT LIKE against NULL should be UNKNOWN so WHERE excludes the row"
        );
    }

    #[test]
    fn eval_pred_unsupported_instanceof_is_unknown() {
        use crate::query::ast::Predicate;

        let pred = Predicate::InstanceOf("java.lang.String".into());
        let cols = vec!["s".to_string()];
        let row = vec![QueryValue::Str("hello".into())];

        assert_eq!(
            eval_pred_on_row(&pred, &cols, &row),
            None,
            "unsupported VALUES predicate should evaluate to UNKNOWN"
        );
    }

    #[test]
    fn eval_pred_in_subquery_missing_set_is_unknown() {
        use crate::query::ast::{Attr, Predicate};
        use crate::query::parse::parse;

        let inner = parse("SELECT @objectId FROM java.lang.String LIMIT 1").expect("inner parse");
        let pred = Predicate::InSubquery {
            lhs: Attr::Field("id".into()),
            inner: Box::new(inner),
        };
        let cols = vec!["id".to_string()];
        let row = vec![QueryValue::Int(1)];
        let mut cursor = 0usize;

        assert_eq!(
            eval_pred_on_row_with_sets(&pred, &cols, &row, &[], &mut cursor),
            None,
            "missing IN-subquery materialization should be UNKNOWN"
        );
    }

    #[test]
    fn repl_cache_builds_from_fixture() {
        let cache = ReplCache::build(
            &crate::source::HprofSource::from("tests/fixtures/dump_4_philosophers.hprof"),
            true,
        )
        .expect("cache build");
        assert!(cache.n > 0, "some objects");
        assert_eq!(cache.shallow.len(), cache.n, "shallow covers all objects");
        assert_eq!(
            cache.class_ids.len(),
            cache.n,
            "class_ids covers all objects"
        );
        assert!(cache.dfn.is_some(), "reachable-only build computes dfn");

        // --all build: no dfn.
        let raw = ReplCache::build(
            &crate::source::HprofSource::from("tests/fixtures/dump_4_philosophers.hprof"),
            false,
        )
        .expect("raw");
        assert!(raw.dfn.is_none(), "raw build has no dfn");
    }

    #[test]
    fn resident_only_tostring_returns_non_null() {
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let cache = ReplCache::build(&crate::source::HprofSource::from(path), true).expect("cache");

        // toString(s) needs string_values — resident path must re-scan to get them.
        let oql = "SELECT toString(s) FROM java.lang.String s LIMIT 10";
        let (q, plan) = parse_plan_opt(oql);

        assert!(
            plan.needs.string_values,
            "plan must need string_values for this query"
        );
        let sv = cache.build_string_values().expect("build_string_values");
        assert!(
            !sv.is_empty(),
            "build_string_values must return a non-empty map"
        );

        let results = run_resident_only(&cache, &[(q, plan)], true).expect("run");
        let result = &results[0];
        // At least some strings must be non-null (not every String has a value array, but most do).
        let non_null = result
            .rows
            .iter()
            .filter(|row| row.iter().any(|v| !matches!(v, QueryValue::Null)))
            .count();
        assert!(
            non_null > 0,
            "expected at least some non-null toString values, got 0 out of {}",
            result.row_count
        );
    }

    #[test]
    fn tostring_with_retained_heap_size_non_null_and_sorted() {
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let source = crate::source::HprofSource::from(path);
        let cache = ReplCache::build(&source, true).expect("cache");

        // Combined carry-mode query: toString needs string_values, @retainedHeapSize needs retained.
        let oql = "SELECT toString(s) AS value, @retainedHeapSize AS bytes FROM java.lang.String s ORDER BY bytes DESC LIMIT 10";
        let (q, plan) = parse_plan_opt(oql);

        assert!(plan.needs.string_values, "must need string_values");
        assert!(plan.needs.retained, "must need retained");

        let retained = {
            let (_report, ret) =
                crate::analyze_to_report_with_retained(&source, &crate::AnalyzeOptions::default())
                    .expect("analyze");
            ret
        };
        let results =
            run_resident_with_retained(&cache, &[(q, plan)], true, &retained).expect("run");
        let result = &results[0];

        assert!(
            result.error.is_none(),
            "unexpected error: {:?}",
            result.error
        );
        assert!(result.row_count > 0, "expected rows");

        // All @retainedHeapSize values must be non-null and non-zero.
        let bytes_col = result
            .columns
            .iter()
            .position(|c| c.name == "bytes")
            .expect("bytes column");
        for row in &result.rows {
            let v = &row[bytes_col];
            assert!(!matches!(v, QueryValue::Null), "bytes must not be null");
            if let QueryValue::Int(n) = v {
                assert!(*n > 0, "retained heap size must be positive, got {n}");
            }
        }

        // Rows must be sorted descending by bytes.
        let vals: Vec<i64> = result
            .rows
            .iter()
            .map(|r| {
                if let QueryValue::Int(n) = r[bytes_col] {
                    n
                } else {
                    0
                }
            })
            .collect();
        for w in vals.windows(2) {
            assert!(w[0] >= w[1], "rows not sorted DESC: {} < {}", w[0], w[1]);
        }
    }

    #[test]
    fn object_address_in_carry_mode_is_nonzero() {
        // Regression: @objectAddress returned 0 for all rows when toString(s) was
        // present in SELECT, because the file-scan path never passed the addr_vec
        // to resume_with_string_values.
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let (q, plan) = parse_plan_opt(
            "SELECT @objectAddress, toString(s) AS value FROM java.lang.String s LIMIT 5",
        );
        assert!(plan.needs.string_values, "must be carry mode");

        let results =
            crate::query::run::run_single_dump(path, &[(q, plan)], false).expect("run_single_dump");
        let result = &results[0];
        assert!(
            result.error.is_none(),
            "unexpected error: {:?}",
            result.error
        );
        assert!(result.row_count > 0, "expected rows");

        let addr_col = result
            .columns
            .iter()
            .position(|c| c.name == "@objectAddress")
            .expect("@objectAddress column");
        for row in &result.rows {
            if let QueryValue::Int(addr) = row[addr_col] {
                assert!(addr != 0, "@objectAddress must not be 0 in carry mode");
            }
        }
    }

    #[test]
    fn window_row_number_not_null_in_scan_pipeline() {
        // Regression guard: window function columns must be materialized after
        // ORDER BY instead of remaining Null placeholders.
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let meta = std::fs::metadata(path);
        match meta {
            Ok(m) if m.len() >= 1024 => {}
            _ => return, // fixture absent (CI without LFS)
        }

        let (q, plan) = parse_plan_opt(
            "SELECT @objectId, ROW_NUMBER() OVER (ORDER BY @objectId) AS rn FROM java.lang.String LIMIT 5",
        );
        let out = crate::query::run::run_single_dump(path, &[(q, plan)], false).expect("run");
        let result = &out[0];

        assert!(
            result.error.is_none(),
            "unexpected query error: {:?}",
            result.error
        );
        assert!(result.row_count > 0, "expected at least one row");

        let rn_col = result
            .columns
            .iter()
            .position(|c| c.name == "rn")
            .expect("rn column");

        for row in &result.rows {
            match row.get(rn_col) {
                Some(QueryValue::Int(n)) => {
                    assert!(*n > 0, "ROW_NUMBER must be positive");
                }
                other => panic!("ROW_NUMBER must not be NULL/non-int, got {other:?}"),
            }
        }
    }

    #[test]
    fn window_row_number_not_null_with_retained_ordering() {
        // Reproducer from bug report: ROW_NUMBER over @retainedHeapSize used to
        // stay NULL on the late (retained) pipeline.
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let meta = std::fs::metadata(path);
        match meta {
            Ok(m) if m.len() >= 1024 => {}
            _ => return, // fixture absent (CI without LFS)
        }

        let source = crate::source::HprofSource::from(path);
        let cache = ReplCache::build(&source, true).expect("cache");
        let (_report, retained) =
            crate::analyze_to_report_with_retained(&source, &crate::AnalyzeOptions::default())
                .expect("analyze with retained");

        let (q, plan) = parse_plan_opt(
            "SELECT @objectId, @retainedHeapSize, ROW_NUMBER() OVER (ORDER BY @retainedHeapSize DESC) AS rn FROM java.lang.String LIMIT 5",
        );
        assert!(
            matches!(
                q.select.get(2),
                Some(crate::query::ast::SelectItem::Window { .. })
            ),
            "expected third SELECT item to be a window function"
        );
        assert!(
            plan.needs.retained,
            "query must route through retained phase"
        );
        assert!(
            !matches!(plan.kind, crate::query::plan::StageKind::GroupBy),
            "query should not route through GroupBy stage"
        );
        let out = run_resident_with_retained(&cache, &[(q, plan)], true, &retained).expect("run");
        let result = &out[0];

        assert!(
            result.error.is_none(),
            "unexpected query error: {:?}",
            result.error
        );
        assert!(result.row_count > 0, "expected at least one row");

        let rn_col = result
            .columns
            .iter()
            .position(|c| c.name == "rn")
            .expect("rn column");

        for row in &result.rows {
            match row.get(rn_col) {
                Some(QueryValue::Int(n)) => {
                    assert!(*n > 0, "ROW_NUMBER must be positive");
                }
                other => panic!("ROW_NUMBER must not be NULL/non-int, got {other:?}"),
            }
        }
    }

    #[test]
    fn window_rank_not_null_with_retained_ordering() {
        // Companion regression: RANK() over retained ordering must also be
        // materialized in the late retained pipeline.
        let path = "tests/fixtures/dump_4_philosophers.hprof";
        let meta = std::fs::metadata(path);
        match meta {
            Ok(m) if m.len() >= 1024 => {}
            _ => return, // fixture absent (CI without LFS)
        }

        let source = crate::source::HprofSource::from(path);
        let cache = ReplCache::build(&source, true).expect("cache");
        let (_report, retained) =
            crate::analyze_to_report_with_retained(&source, &crate::AnalyzeOptions::default())
                .expect("analyze with retained");

        let (q, plan) = parse_plan_opt(
            "SELECT @objectId, @retainedHeapSize, RANK() OVER (ORDER BY @retainedHeapSize DESC) AS rk FROM java.lang.String LIMIT 5",
        );
        let out = run_resident_with_retained(&cache, &[(q, plan)], true, &retained).expect("run");
        let result = &out[0];

        assert!(
            result.error.is_none(),
            "unexpected query error: {:?}",
            result.error
        );
        assert!(result.row_count > 0, "expected at least one row");

        let rk_col = result
            .columns
            .iter()
            .position(|c| c.name == "rk")
            .expect("rk column");

        for row in &result.rows {
            match row.get(rk_col) {
                Some(QueryValue::Int(n)) => {
                    assert!(*n > 0, "RANK must be positive");
                }
                other => panic!("RANK must not be NULL/non-int, got {other:?}"),
            }
        }
    }

    #[test]
    fn from_objects_decimal_dense_index_matches_hex_address() {
        // Decimal `FROM OBJECTS N` treats N as a dense index (not a heap address).
        // Pick the first object via hex address, then confirm the same object is
        // returned by its decimal dense index.
        let path = "tests/fixtures/dump_4_philosophers.hprof";

        // Step 1: get the first row's @objectId and @objectAddress via a class scan.
        let (q, plan) =
            parse_plan_opt("SELECT @objectId, @objectAddress FROM java.lang.String LIMIT 1");
        let results = crate::query::run::run_single_dump(path, &[(q, plan)], false).expect("run 1");
        let row0 = &results[0];
        assert!(row0.error.is_none(), "unexpected error: {:?}", row0.error);
        assert_eq!(row0.row_count, 1, "expected exactly one row");

        let id_col = row0
            .columns
            .iter()
            .position(|c| c.name == "@objectId")
            .unwrap();
        let addr_col = row0
            .columns
            .iter()
            .position(|c| c.name == "@objectAddress")
            .unwrap();
        let dense_idx = match row0.rows[0][id_col] {
            QueryValue::Int(i) => i as u64,
            _ => panic!("expected Int for @objectId"),
        };
        let addr = match row0.rows[0][addr_col] {
            QueryValue::Int(i) => i as u64,
            _ => panic!("expected Int for @objectAddress"),
        };

        // Step 2: look up by hex address — should return 1 row.
        let hex_sql = format!("SELECT @objectId FROM OBJECTS 0x{addr:x}");
        let (q2, plan2) = parse_plan_opt(&hex_sql);
        let results2 =
            crate::query::run::run_single_dump(path, &[(q2, plan2)], false).expect("run 2");
        let r2 = &results2[0];
        assert!(r2.error.is_none(), "hex: {:?}", r2.error);
        assert_eq!(
            r2.row_count, 1,
            "hex address should match exactly one object"
        );

        // Step 3: look up by decimal dense index — should return the same object.
        let dec_sql = format!("SELECT @objectId FROM OBJECTS {dense_idx}");
        let (q3, plan3) = parse_plan_opt(&dec_sql);
        let results3 =
            crate::query::run::run_single_dump(path, &[(q3, plan3)], false).expect("run 3");
        let r3 = &results3[0];
        assert!(r3.error.is_none(), "decimal: {:?}", r3.error);
        assert_eq!(
            r3.row_count, 1,
            "decimal dense index should match exactly one object"
        );

        // Both should return the same @objectId.
        let id_col2 = r2
            .columns
            .iter()
            .position(|c| c.name == "@objectId")
            .unwrap();
        let id_col3 = r3
            .columns
            .iter()
            .position(|c| c.name == "@objectId")
            .unwrap();
        assert_eq!(
            r2.rows[0][id_col2], r3.rows[0][id_col3],
            "hex and decimal lookup must return the same object"
        );
    }

    #[test]
    fn from_subquery_outer_limit_applied_after_semijoin() {
        // B9 regression: the outer query's LIMIT must be applied AFTER the
        // FROM-subquery semi-join (SW-6), with truncation semantics — the result
        // is marked truncated when rows exceed the LIMIT, and LIMIT 0 is an
        // explicit empty request that never marks truncated (OQL-4).
        let path = "tests/fixtures/dump_4_philosophers.hprof";

        let (q, plan) = parse_plan_opt(
            "SELECT @objectId FROM (SELECT @objectId FROM java.lang.Thread) t LIMIT 3",
        );
        let results = run_single_dump(path, &[(q, plan)], true).expect("run LIMIT 3");
        let r = &results[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(
            r.row_count, 3,
            "outer LIMIT 3 must cap the semi-joined rows"
        );
        assert_eq!(r.rows.len(), 3);
        assert!(
            r.truncated,
            "LIMIT 3 over a larger match set must mark truncated"
        );

        // LIMIT 0: explicit empty — 0 rows, NOT truncated (OQL-4).
        let (q, plan) = parse_plan_opt(
            "SELECT @objectId FROM (SELECT @objectId FROM java.lang.Thread) t LIMIT 0",
        );
        let results = run_single_dump(path, &[(q, plan)], true).expect("run LIMIT 0");
        let r = &results[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 0, "LIMIT 0 is an explicit empty result");
        assert!(!r.truncated, "LIMIT 0 must not mark truncated (OQL-4)");
    }

    /// Minimal `ClassResolver` mapping a couple of class addresses to names;
    /// fields are unused by these class-only queries.
    struct FakeResolver {
        names: HashMap<u64, String>,
    }

    impl ClassResolver for FakeResolver {
        fn class_name(&self, class_id: u64) -> Option<&str> {
            self.names.get(&class_id).map(String::as_str)
        }
    }

    fn pq(q: &crate::query::ast::Query) -> crate::query::plan::QueryPlan {
        plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap()
    }

    #[test]
    fn scan_driver_fans_out_and_finish_tags_name_and_oql() {
        let resolver = FakeResolver {
            names: [
                (10u64, "com.acme.Foo".to_string()),
                (20u64, "com.acme.Bar".to_string()),
            ]
            .into_iter()
            .collect(),
        };

        // Two independent SingleScan queries over the same fake resolver.
        let q_foo = parse("SELECT @objectId FROM com.acme.Foo").unwrap();
        let p_foo = pq(&q_foo);
        let q_bar = parse("SELECT @objectId FROM com.acme.Bar").unwrap();
        let p_bar = pq(&q_bar);

        let entries = vec![
            (0usize, SingleScanExecutor::new(&q_foo, &p_foo, &resolver)),
            (1usize, SingleScanExecutor::new(&q_bar, &p_bar, &resolver)),
        ];
        let mut driver = ScanDriver::new(entries);
        assert!(!driver.is_empty());

        // Drive a few objects: two Foo (class 10), one Bar (class 20).
        driver.visit_instance(1, 10, &[]);
        driver.visit_instance(2, 20, &[]);
        driver.visit_instance(3, 10, &[]);

        let state = driver.finish_state();

        // Both queries are Phase-1 (no @retainedHeapSize), so both finish.
        assert_eq!(state.finished_len(), 2);
        assert_eq!(state.pending_len(), 0);

        let (finished, _pending) = state.into_parts();
        // finished is (slot, QueryResult); slots preserve input order 0,1.
        let by_slot: std::collections::HashMap<usize, &QueryResult> =
            finished.iter().map(|(s, r)| (*s, r)).collect();

        let foo = by_slot[&0];
        assert_eq!(foo.row_count, 2, "two Foo instances matched");

        let bar = by_slot[&1];
        assert_eq!(bar.row_count, 1, "one Bar instance matched");
    }

    #[test]
    fn empty_driver_is_empty() {
        let driver: ScanDriver<'_, FakeResolver> = ScanDriver::new(Vec::new());
        assert!(driver.is_empty());
    }

    #[test]
    fn index_of_addr_default_is_none() {
        struct Bare;
        impl crate::query::execute::ClassResolver for Bare {
            fn class_name(&self, _c: u64) -> Option<&str> {
                None
            }
        }
        assert_eq!(Bare.index_of_addr(0x1000), None);
    }

    /// Resolver for RefWalk edge-capture tests: class 1 is "C" with a "parent"
    /// object field at offset 0 (ref width 8); addresses map to dense indices.
    struct RefFakeResolver {
        names: HashMap<u64, String>,
        addr_to_idx: HashMap<u64, usize>,
    }
    impl ClassResolver for RefFakeResolver {
        fn class_name(&self, class_id: u64) -> Option<&str> {
            self.names.get(&class_id).map(String::as_str)
        }
        fn field(&self, _class_id: u64, name: &str) -> Option<(u32, HprofType)> {
            if name == "parent" {
                Some((0, HprofType::Object))
            } else {
                None
            }
        }
        fn index_of_addr(&self, addr: u64) -> Option<usize> {
            self.addr_to_idx.get(&addr).copied()
        }
        fn ref_width(&self) -> usize {
            8
        }
    }

    fn be8(v: u64) -> [u8; 8] {
        v.to_be_bytes()
    }

    #[test]
    fn scan_driver_captures_refwalk_edges() {
        let resolver = RefFakeResolver {
            names: [(1u64, "C".to_string())].into_iter().collect(),
            addr_to_idx: [(0x100u64, 5usize), (0x200u64, 6usize)]
                .into_iter()
                .collect(),
        };
        let q = parse("SELECT x.parent.name FROM C x").unwrap();
        let p = pq(&q);
        assert!(p.needs.ref_walk, "query must arm ref_walk");

        let entries = vec![(0usize, SingleScanExecutor::new(&q, &p, &resolver))];
        let mut driver = ScanDriver::new(entries);

        driver.visit_instance(0, 1, &be8(0x100));
        driver.visit_instance(1, 1, &be8(0x200));

        let csr = driver.take_refwalk_csr(8);
        assert!(csr.is_some(), "armed driver yields a CSR");
        let (_off, tgt, fid) = csr.unwrap();
        assert_eq!(tgt, vec![5, 6]);
        assert_eq!(fid, vec![0, 0]);
    }

    #[test]
    fn scan_driver_null_ref_and_absent_field_and_unarmed() {
        // null ref (addr 0) → no edge; absent field → no edge (no panic).
        let resolver = RefFakeResolver {
            names: [(1u64, "C".to_string())].into_iter().collect(),
            addr_to_idx: [(0x100u64, 5usize)].into_iter().collect(),
        };
        let q = parse("SELECT x.parent.name FROM C x").unwrap();
        let p = pq(&q);
        let entries = vec![(0usize, SingleScanExecutor::new(&q, &p, &resolver))];
        let mut driver = ScanDriver::new(entries);
        driver.visit_instance(0, 1, &be8(0)); // null → no edge
        driver.visit_instance(1, 1, &be8(0x100)); // real → dense 5
        let (_off, tgt, _fid) = driver.take_refwalk_csr(8).unwrap();
        assert_eq!(tgt, vec![5], "only the non-null ref becomes an edge");

        // Unarmed (no RefWalk query) → take_refwalk_csr is None.
        let q2 = parse("SELECT @objectId FROM C").unwrap();
        let p2 = pq(&q2);
        let entries2 = vec![(0usize, SingleScanExecutor::new(&q2, &p2, &resolver))];
        let mut driver2 = ScanDriver::new(entries2);
        driver2.visit_instance(0, 1, &be8(0x100));
        assert!(driver2.take_refwalk_csr(8).is_none());
    }

    #[test]
    fn scan_driver_is_done_when_all_executors_satisfied() {
        let resolver = FakeResolver {
            names: [(10u64, "com.acme.Foo".to_string())].into_iter().collect(),
        };
        let q = parse("SELECT @objectId FROM com.acme.Foo LIMIT 2").unwrap();
        let plan = crate::query::optimize::optimize(
            pq(&q),
            &q,
            &crate::query::optimize::SchemaStats::default(),
        );
        assert_eq!(plan.scan_limit, Some(2), "optimizer must push LIMIT 2 down");
        let entries = vec![(0usize, SingleScanExecutor::new(&q, &plan, &resolver))];
        let mut driver = ScanDriver::new(entries);
        assert!(!driver.is_done(), "not done before any visits");
        driver.visit_instance(0, 10, &[]);
        assert!(!driver.is_done(), "not done after 1 of 2");
        driver.visit_instance(1, 10, &[]);
        assert!(
            !driver.is_done(),
            "exactly scan_limit matches seen: a further match decides `truncated`"
        );
        // The third match proves a row is cut: now the scan may stop.
        driver.visit_instance(2, 10, &[]);
        assert!(driver.is_done(), "done once scan_limit is exceeded");
        // A fourth visit must be skipped (executor already satisfied).
        driver.visit_instance(3, 10, &[]);
        let state = driver.finish_state();
        let (finished, _pending) = state.into_parts();
        let (_slot, res) = finished.into_iter().next().unwrap();
        assert_eq!(res.row_count, 2, "exactly 2 rows after early stop");
    }

    #[test]
    fn concat_union_appends_and_caps() {
        use crate::query::model::{QueryColumn, QueryValue};
        let col = || vec![QueryColumn { name: "c".into() }];
        let a = QueryResult {
            name: "q".into(),
            oql: "".into(),
            columns: col(),
            rows: vec![vec![QueryValue::Int(1)], vec![QueryValue::Int(2)]],
            row_count: 2,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let b = QueryResult {
            name: "q".into(),
            oql: "".into(),
            columns: col(),
            rows: vec![vec![QueryValue::Int(3)]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = concat_union(vec![a, b], 10);
        assert_eq!(out.row_count, 3);
        assert_eq!(out.rows.len(), 3);
        assert!(!out.truncated);
        assert_eq!(out.columns.len(), 1, "headers come from the head branch");

        let big = concat_union(
            vec![
                QueryResult {
                    name: "q".into(),
                    oql: "".into(),
                    columns: col(),
                    rows: (0..8).map(|i| vec![QueryValue::Int(i)]).collect(),
                    row_count: 8,
                    truncated: false,
                    error: None,
                    note: None,
                    viz: None,
                    elapsed_ms: None,
                },
                QueryResult {
                    name: "q".into(),
                    oql: "".into(),
                    columns: col(),
                    rows: (0..8).map(|i| vec![QueryValue::Int(i)]).collect(),
                    row_count: 8,
                    truncated: false,
                    error: None,
                    note: None,
                    viz: None,
                    elapsed_ms: None,
                },
            ],
            10,
        );
        assert_eq!(big.rows.len(), 10);
        assert!(big.truncated, "cap exceeded sets truncated");
    }

    #[test]
    fn concat_union_propagates_branch_truncation() {
        use crate::query::model::{QueryColumn, QueryValue};
        let col = || vec![QueryColumn { name: "c".into() }];
        let a = QueryResult {
            name: "q".into(),
            oql: "".into(),
            columns: col(),
            rows: vec![vec![QueryValue::Int(1)]],
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        // Second branch was itself truncated at scan time; UNION must carry that.
        let b = QueryResult {
            name: "q".into(),
            oql: "".into(),
            columns: col(),
            rows: vec![vec![QueryValue::Int(2)]],
            row_count: 1,
            truncated: true,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let out = concat_union(vec![a, b], 100);
        assert_eq!(out.rows.len(), 2);
        assert!(
            out.truncated,
            "a truncated branch taints the union even under cap"
        );
    }

    fn one_col_result(vals: &[i64]) -> QueryResult {
        use crate::query::model::{QueryColumn, QueryValue};
        QueryResult {
            name: String::new(),
            oql: String::new(),
            columns: vec![QueryColumn { name: "c".into() }],
            rows: vals.iter().map(|&v| vec![QueryValue::Int(v)]).collect(),
            row_count: vals.len() as u64,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        }
    }

    #[test]
    fn expand_union_flattens_head_then_branches() {
        // q0: plain; q1: 2 UNION branches (head + 2). Grouping must record
        // 1 slot for q0 and 3 consecutive slots for q1.
        let q_plain = parse("SELECT * FROM com.acme.Foo").unwrap();
        let p_plain = pq(&q_plain);
        let q_union = parse(
            "SELECT * FROM com.acme.Foo UNION SELECT * FROM com.acme.Bar UNION SELECT * FROM com.acme.Baz",
        )
        .unwrap();
        let p_union = pq(&q_union);

        let (flat, groups) = expand_union_queries(&[(q_plain, p_plain), (q_union, p_union)]);
        assert_eq!(flat.len(), 4, "1 plain + 3 union slots");
        // Every flat entry must carry no residual branch tail.
        for (q, p) in &flat {
            assert!(
                q.union_branches.is_empty(),
                "flattened AST keeps no branch tail"
            );
            assert!(
                p.union_branches.is_empty(),
                "flattened plan keeps no branch tail"
            );
        }
        assert_eq!(
            groups,
            vec![
                UnionGroup {
                    head: 0,
                    count: 1,
                    union_limit: None,
                    distinct: false,
                    union_all: false,
                    branch_all: Vec::new(),
                    branch_distinct: Vec::new(),
                    limit: None,
                    offset: None,
                    intersect_count: 0,
                    except_count: 0,
                    order_by: vec![],
                    order_exprs: vec![],
                },
                UnionGroup {
                    head: 1,
                    count: 3,
                    union_limit: None,
                    distinct: false,
                    union_all: false,
                    branch_all: Vec::new(),
                    branch_distinct: Vec::new(),
                    limit: None,
                    offset: None,
                    intersect_count: 0,
                    except_count: 0,
                    order_by: vec![],
                    order_exprs: vec![],
                },
            ]
        );
    }

    #[test]
    fn collapse_union_merges_branch_slots_only() {
        // Flat results for the layout above: slot0 plain (1 row), slots1-3 the
        // union branches (2 + 1 + 3 rows). After collapse: q0 untouched (1 row),
        // q1 concatenated (6 rows).
        let flat = vec![
            one_col_result(&[10]),
            one_col_result(&[1, 2]),
            one_col_result(&[3]),
            one_col_result(&[4, 5, 6]),
        ];
        let groups = vec![
            UnionGroup {
                head: 0,
                count: 1,
                union_limit: None,
                distinct: false,
                union_all: false,
                branch_all: Vec::new(),
                branch_distinct: Vec::new(),
                limit: None,
                offset: None,
                intersect_count: 0,
                except_count: 0,
                order_by: vec![],
                order_exprs: vec![],
            },
            UnionGroup {
                head: 1,
                count: 3,
                union_limit: None,
                distinct: false,
                union_all: false,
                branch_all: Vec::new(),
                branch_distinct: Vec::new(),
                limit: None,
                offset: None,
                intersect_count: 0,
                except_count: 0,
                order_by: vec![],
                order_exprs: vec![],
            },
        ];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out.len(), 2, "one result per original query");
        assert_eq!(out[0].row_count, 1);
        assert_eq!(out[1].row_count, 6, "2 + 1 + 3 rows concatenated");
        assert!(!out[1].truncated);
    }

    // ---------- union-wide LIMIT (MAT gap #6) ----------

    #[test]
    fn collapse_applies_union_wide_limit_truncating() {
        // Two branches of 2 rows each = 4 total; union_limit 3 caps to 3 rows and
        // marks the result truncated (rows were dropped).
        let flat = vec![one_col_result(&[1, 2]), one_col_result(&[3, 4])];
        let groups = vec![UnionGroup {
            head: 0,
            count: 2,
            union_limit: Some(3),
            distinct: false,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rows.len(), 3, "capped to union_limit");
        assert_eq!(out[0].row_count, 3);
        assert!(
            out[0].truncated,
            "dropping rows for the union LIMIT truncates"
        );
    }

    #[test]
    fn collapse_union_limit_larger_than_total_returns_all() {
        // union_limit 99 exceeds the 3 total rows → all rows, not truncated.
        let flat = vec![one_col_result(&[1, 2]), one_col_result(&[3])];
        let groups = vec![UnionGroup {
            head: 0,
            count: 2,
            union_limit: Some(99),
            distinct: false,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].rows.len(), 3, "all rows returned");
        assert!(!out[0].truncated, "no rows dropped → not truncated");
    }

    #[test]
    fn collapse_union_limit_zero_returns_no_rows() {
        // union_limit 0 → zero rows even though branches have rows; truncated.
        let flat = vec![one_col_result(&[1, 2]), one_col_result(&[3, 4])];
        let groups = vec![UnionGroup {
            head: 0,
            count: 2,
            union_limit: Some(0),
            distinct: false,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        assert!(out[0].rows.is_empty(), "LIMIT 0 → no rows");
        assert_eq!(out[0].row_count, 0);
        assert!(out[0].truncated);
    }

    #[test]
    fn collapse_union_limit_none_uses_overall_cap_only() {
        // No union_limit → old behavior: all rows kept (well under OVERALL cap).
        let flat = vec![one_col_result(&[1, 2]), one_col_result(&[3, 4, 5])];
        let groups = vec![UnionGroup {
            head: 0,
            count: 2,
            union_limit: None,
            distinct: false,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].rows.len(), 5);
        assert!(!out[0].truncated);
    }

    #[test]
    fn collapse_union_limit_equal_to_total_not_truncated() {
        // union_limit exactly equal to the total row count returns all rows and
        // must NOT be marked truncated (nothing was dropped).
        let flat = vec![one_col_result(&[1, 2]), one_col_result(&[3])];
        let groups = vec![UnionGroup {
            head: 0,
            count: 2,
            union_limit: Some(3),
            distinct: false,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].rows.len(), 3);
        assert!(!out[0].truncated, "exact fit is not a truncation");
    }

    #[test]
    fn concat_union_caps_head_rows_too() {
        // A cap smaller than the head branch's own row count must truncate the
        // head, not just the appended branches.
        let out = concat_union(vec![one_col_result(&[1, 2, 3, 4]), one_col_result(&[5])], 2);
        assert_eq!(out.rows.len(), 2, "head alone exceeds the cap → truncated");
        assert!(out.truncated);
    }

    #[test]
    fn expand_union_queries_propagates_union_limit_to_group() {
        // A parsed+planned union with a trailing LIMIT must carry that union_limit
        // onto its UnionGroup so collapse can apply it.
        let q = parse(
            "SELECT @objectId FROM java.lang.String \
             UNION (SELECT @objectId FROM java.lang.Object) LIMIT 7",
        )
        .unwrap();
        assert_eq!(q.union_limit, Some(7), "parser sets union_limit");
        let p = pq(&q);
        assert_eq!(p.union_limit, Some(7), "planner propagates union_limit");
        let (_flat, groups) = expand_union_queries(&[(q, p)]);
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].union_limit,
            Some(7),
            "UnionGroup carries the union-wide LIMIT"
        );
    }

    #[test]
    fn expand_collapse_roundtrip_preserves_plain_query_order() {
        // Two plain queries: flatten is a no-op grouping and collapse returns
        // them in the same order with contents intact.
        let flat = vec![one_col_result(&[1]), one_col_result(&[2, 3])];
        let groups = vec![
            UnionGroup {
                head: 0,
                count: 1,
                union_limit: None,
                distinct: false,
                union_all: false,
                branch_all: Vec::new(),
                branch_distinct: Vec::new(),
                limit: None,
                offset: None,
                intersect_count: 0,
                except_count: 0,
                order_by: vec![],
                order_exprs: vec![],
            },
            UnionGroup {
                head: 1,
                count: 1,
                union_limit: None,
                distinct: false,
                union_all: false,
                branch_all: Vec::new(),
                branch_distinct: Vec::new(),
                limit: None,
                offset: None,
                intersect_count: 0,
                except_count: 0,
                order_by: vec![],
                order_exprs: vec![],
            },
        ];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].row_count, 1);
        assert_eq!(out[1].row_count, 2);
    }

    // ---------- SELECT DISTINCT dedup (Task 4) ----------

    fn distinct_group(rows: &[i64]) -> (Vec<QueryResult>, Vec<UnionGroup>) {
        (
            vec![one_col_result(rows)],
            vec![UnionGroup {
                head: 0,
                count: 1,
                union_limit: None,
                distinct: true,
                union_all: false,
                branch_all: Vec::new(),
                branch_distinct: Vec::new(),
                limit: None,
                offset: None,
                intersect_count: 0,
                except_count: 0,
                order_by: vec![],
                order_exprs: vec![],
            }],
        )
    }

    #[test]
    fn distinct_single_group_deduplicates_rows() {
        // Rows [1,2,1,3,2] → deduped to [1,2,3] (stable first-occurrence order).
        let (flat, groups) = distinct_group(&[1, 2, 1, 3, 2]);
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        use crate::query::model::QueryValue;
        let vals: Vec<i64> = r
            .rows
            .iter()
            .map(|row| match row[0] {
                QueryValue::Int(v) => v,
                _ => panic!("unexpected"),
            })
            .collect();
        assert_eq!(vals, vec![1, 2, 3], "first-occurrence stable dedup");
        assert_eq!(r.row_count, 3);
    }

    #[test]
    fn distinct_single_group_all_unique_unchanged() {
        // All unique: dedup is a no-op.
        let (flat, groups) = distinct_group(&[5, 3, 1]);
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].row_count, 3);
    }

    #[test]
    fn distinct_single_group_all_same_returns_one() {
        let (flat, groups) = distinct_group(&[7, 7, 7, 7]);
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].row_count, 1);
    }

    #[test]
    fn distinct_union_group_removes_cross_branch_dupes() {
        // Two branches both producing [1,2,3]: DISTINCT must yield [1,2,3], not [1,2,3,1,2,3].
        use crate::query::model::{QueryColumn, QueryValue};
        let col = || vec![QueryColumn { name: "v".into() }];
        let branch = |vals: &[i64]| QueryResult {
            name: String::new(),
            oql: String::new(),
            columns: col(),
            rows: vals.iter().map(|&v| vec![QueryValue::Int(v)]).collect(),
            row_count: vals.len() as u64,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let flat = vec![branch(&[1, 2, 3]), branch(&[2, 3, 4])];
        let groups = vec![UnionGroup {
            head: 0,
            count: 2,
            union_limit: None,
            distinct: true,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].row_count, 4, "cross-branch dupes removed: 1,2,3,4");
        let vals: Vec<i64> = out[0]
            .rows
            .iter()
            .map(|row| match row[0] {
                QueryValue::Int(v) => v,
                _ => panic!(),
            })
            .collect();
        assert_eq!(vals, vec![1, 2, 3, 4]);
    }

    #[test]
    fn distinct_float_column_deduplicates_without_panic() {
        // Float rows with equal values are deduped; NaN must not panic.
        use crate::query::model::{QueryColumn, QueryValue};
        let col = || vec![QueryColumn { name: "f".into() }];
        let flat = vec![QueryResult {
            name: String::new(),
            oql: String::new(),
            columns: col(),
            rows: vec![
                vec![QueryValue::Float(1.5)],
                vec![QueryValue::Float(1.5)],
                vec![QueryValue::Float(f64::NAN)],
                vec![QueryValue::Float(f64::NAN)],
                vec![QueryValue::Float(2.0)],
            ],
            row_count: 5,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        }];
        let groups = vec![UnionGroup {
            head: 0,
            count: 1,
            union_limit: None,
            distinct: true,
            union_all: false,
            branch_all: Vec::new(),
            branch_distinct: Vec::new(),
            limit: None,
            offset: None,
            intersect_count: 0,
            except_count: 0,
            order_by: vec![],
            order_exprs: vec![],
        }];
        let out = collapse_union_results(flat, &groups);
        // Two NaN rows should also dedup (Debug format is total: "Float(NaN)" == "Float(NaN)").
        assert_eq!(out[0].row_count, 3, "1.5, NaN, 2.0 remain after dedup");
    }

    #[test]
    fn non_distinct_group_with_dupes_is_not_deduped() {
        // Non-DISTINCT invariant: duplicate rows must pass through unchanged.
        let (flat, mut groups) = distinct_group(&[1, 1, 2]);
        groups[0].distinct = false;
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].row_count, 3, "non-distinct must preserve duplicates");
    }

    #[test]
    fn distinct_with_limit_applies_limit_after_dedup() {
        // 5 rows where [1,2,1,3,2,4,5] → distinct [1,2,3,4,5], then LIMIT 3 → [1,2,3].
        let (flat, mut groups) = distinct_group(&[1, 2, 1, 3, 2, 4, 5]);
        groups[0].limit = Some(3);
        let out = collapse_union_results(flat, &groups);
        use crate::query::model::QueryValue;
        let vals: Vec<i64> = out[0]
            .rows
            .iter()
            .map(|row| match row[0] {
                QueryValue::Int(v) => v,
                _ => panic!(),
            })
            .collect();
        assert_eq!(vals, vec![1, 2, 3], "LIMIT applied after dedup");
        assert_eq!(out[0].row_count, 3);
        assert!(out[0].truncated, "truncated because limit dropped rows");
    }

    #[test]
    fn distinct_with_limit_ge_distinct_count_returns_all() {
        // LIMIT 10 on 3 distinct rows → all 3, not truncated.
        let (flat, mut groups) = distinct_group(&[1, 2, 1, 3]);
        groups[0].limit = Some(10);
        let out = collapse_union_results(flat, &groups);
        assert_eq!(out[0].row_count, 3);
        assert!(!out[0].truncated, "limit not reached → not truncated");
    }

    #[test]
    fn expand_union_propagates_distinct_and_limit_to_group() {
        // A DISTINCT query with LIMIT must set both fields on its UnionGroup.
        let q = parse("SELECT DISTINCT @objectId FROM java.lang.String LIMIT 5").unwrap();
        assert!(q.distinct, "parser must set distinct");
        assert_eq!(q.limit, Some(5));
        let p = pq(&q);
        // Scan-time limit is cleared for DISTINCT (deferred to collapse).
        assert_eq!(p.limit, None, "scan-time limit cleared for DISTINCT");
        let (_flat, groups) = expand_union_queries(&[(q, p)]);
        assert_eq!(groups.len(), 1);
        assert!(groups[0].distinct, "UnionGroup.distinct must be true");
        assert_eq!(
            groups[0].limit,
            Some(5),
            "UnionGroup.limit carries the deferred limit"
        );
    }

    #[test]
    fn expand_union_non_distinct_limit_not_deferred() {
        // A non-DISTINCT query with LIMIT must NOT set the distinct flag.
        let q = parse("SELECT @objectId FROM java.lang.String LIMIT 5").unwrap();
        assert!(!q.distinct);
        let p = pq(&q);
        assert_eq!(p.limit, Some(5), "non-distinct keeps scan-time limit");
        let (_flat, groups) = expand_union_queries(&[(q, p)]);
        assert!(!groups[0].distinct);
        assert_eq!(groups[0].limit, Some(5));
        // limit is populated from q.limit but only READ for distinct groups; this asserts population, not use.
    }

    // ---------- subquery helpers (Task 23) ----------

    #[test]
    fn intersect_from_subquery_semijoin() {
        // outer scan produced dense idx [1,2,3,5]; inner produced [2,3,4]
        let (kept, trunc) = intersect_from_subquery(&[2, 3, 4], false, &[1, 2, 3, 5]);
        assert_eq!(kept, vec![2, 3]);
        assert!(!trunc);
    }

    #[test]
    fn intersect_from_subquery_propagates_truncation() {
        let (_k, trunc) = intersect_from_subquery(&[2, 3], true, &[2, 3]);
        assert!(
            trunc,
            "inner truncation must propagate — result is incomplete"
        );
    }

    #[test]
    fn intersect_from_subquery_disjoint_is_empty() {
        let (kept, _t) = intersect_from_subquery(&[10, 11], false, &[1, 2, 3]);
        assert!(kept.is_empty());
    }

    #[test]
    fn in_subquery_set_membership() {
        let (set, trunc) = build_in_subquery_set(&[10, 20, 30], 100);
        assert!(!trunc);
        assert!(in_subquery_contains(&set, 20));
        assert!(!in_subquery_contains(&set, 99));
        let (_s, t) = build_in_subquery_set(&[1, 2, 3, 4], 2);
        assert!(t, "cap exceeded sets truncated");
    }

    #[test]
    fn in_subquery_set_dedups() {
        // Duplicate addresses collapse; membership unaffected, cap counts uniques.
        let (set, trunc) = build_in_subquery_set(&[5, 5, 5], 100);
        assert!(!trunc);
        assert_eq!(set.len(), 1);
        assert!(in_subquery_contains(&set, 5));
    }

    #[test]
    fn reachability_filter_drops_unreachable_rows() {
        use crate::query::model::QueryValue;
        // dfn: idx 0 reachable (0), idx 1 unreachable (u32::MAX), idx 2 reachable (5)
        let dfn = vec![0u32, u32::MAX, 5];
        let mut result = QueryResult {
            name: "t".into(),
            oql: String::new(),
            columns: vec![],
            rows: vec![
                vec![QueryValue::ObjRef {
                    index: 0,
                    class: "C".into(),
                    addr: None,
                }],
                vec![QueryValue::ObjRef {
                    index: 1,
                    class: "C".into(),
                    addr: None,
                }],
                vec![QueryValue::ObjRef {
                    index: 2,
                    class: "C".into(),
                    addr: None,
                }],
                vec![QueryValue::Int(99)],
            ],
            row_count: 4,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        // Explicit per-row source dense indices captured at scan time. The row
        // VALUES are irrelevant now — pruning is by the captured src, not by
        // sniffing the projected value.
        let src = vec![0u32, 1, 2, 99];
        filter_result_by_src(&mut result, &src, &dfn);
        // src[1]=1 dropped (unreachable); src[3]=99 dropped (out-of-range);
        // src[0]=0 and src[2]=2 kept.
        assert_eq!(
            result.row_count, 2,
            "unreachable + out-of-range src dropped"
        );
        assert_eq!(result.rows.len(), 2);
    }

    /// `@objectAddress` projects the raw heap address as `Int`, which the OLD
    /// value-sniffing prune mis-read as a dense index and dropped. With the
    /// scan-captured source index, the row is kept iff its SOURCE object (not the
    /// projected address) is reachable — even for a huge address value.
    #[test]
    fn reachability_filter_keeps_object_address_rows_by_source() {
        use crate::query::model::QueryValue;
        let dfn = vec![0u32, u32::MAX]; // idx 0 reachable, idx 1 unreachable
        let mut result = QueryResult {
            name: "t".into(),
            oql: String::new(),
            columns: vec![],
            // Projected values are big heap addresses, NOT dense indices.
            rows: vec![
                vec![QueryValue::Int(0x7f00_1234_5678)], // src 0 → reachable → KEPT
                vec![QueryValue::Int(0x7f00_9abc_def0)], // src 1 → unreachable → DROPPED
            ],
            row_count: 2,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        let src = vec![0u32, 1];
        filter_result_by_src(&mut result, &src, &dfn);
        assert_eq!(result.rows.len(), 1, "reachable @objectAddress row kept");
        assert_eq!(result.rows[0][0], QueryValue::Int(0x7f00_1234_5678));
    }

    /// A slot with NO captured src (aggregate `COUNT(*)`, scalar, error) is never
    /// pruned: the resume layer simply skips `filter_result_by_src` for it, so
    /// the single aggregate row survives regardless of reachability.
    #[test]
    fn reachability_filter_never_prunes_when_no_src_captured() {
        use crate::query::model::QueryValue;
        let dfn = vec![u32::MAX, u32::MAX]; // nothing reachable
        let mut result = QueryResult {
            name: "count".into(),
            oql: String::new(),
            columns: vec![],
            rows: vec![vec![QueryValue::Int(42)]], // COUNT(*) = 42
            row_count: 1,
            truncated: false,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
        // Empty src (no captured source object) → keep all rows.
        filter_result_by_src(&mut result, &[], &dfn);
        assert_eq!(result.rows.len(), 1, "aggregate row is never pruned");
        assert_eq!(result.rows[0][0], QueryValue::Int(42));
    }
}
