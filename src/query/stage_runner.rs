//! Late-phase query runner. Consumes the cross-phase carries in a
//! QueryExecState after dominators + retained sizes exist, applies each plan's
//! late_ops, and reassembles all results in original query order.

use crate::query::PATH_FRONTIER_CAP;
use crate::query::ast::{Attr, CompareOp, Expr, Predicate, Query, SelectItem, SortDir};
use crate::query::execute::{
    CrossPhaseEntry, QueryExecState, arith, compare_values, unary, value_to_qv,
};
use crate::query::model::{QueryColumn, QueryResult, QueryValue};
use crate::query::plan::StageOp;
use crate::query::runflags::EdgeDir;

/// S-11: single definition for the dominator-tree depth cap used in all traversals.
const DOMINATOR_DEPTH_CAP: u32 = 100_000;

/// A shared empty tail-scalar table, used as the default `refwalk_tails` borrow
/// when no RefWalk query ran (the common case). `LazyLock` derefs to a `'static`
/// `&HashMap`, so it can back any `LateCtx` lifetime.
pub static EMPTY_REFWALK_TAILS: std::sync::LazyLock<std::collections::HashMap<u64, QueryValue>> =
    std::sync::LazyLock::new(std::collections::HashMap::new);

/// A shared empty string-values table, used as the default `string_values` borrow
/// when no toString(s) query ran (the common case). Zero-cost for non-toString runs.
pub static EMPTY_STRING_VALUES: std::sync::LazyLock<std::collections::HashMap<u32, String>> =
    std::sync::LazyLock::new(std::collections::HashMap::new);

/// A shared empty gc-root-tags table, used as the default `gc_root_tags` borrow
/// when no `@GCRoots`/`@GCRootInfo`/`@info` query ran (the common case). Keeps
/// non-gcroot runs byte/RSS-identical: nothing is built or borrowed beyond this
/// zero-entry map. Mirrors `EMPTY_STRING_VALUES`.
pub static EMPTY_GC_ROOT_TAGS: std::sync::LazyLock<std::collections::HashMap<u32, u8>> =
    std::sync::LazyLock::new(std::collections::HashMap::new);

/// Returns the row cap to use when collecting rows in a late stage.
/// When OFFSET is set, the stage must collect `limit + offset` rows so
/// `collapse_union_results` can drain the first `offset` then re-apply LIMIT.
fn stage_limit(q: &Query) -> Option<u64> {
    // With JOINs the LIMIT/OFFSET apply to the joined rows (collapse step).
    if !q.joins.is_empty() || q.distinct {
        return None;
    }
    match (q.limit, q.offset) {
        (Some(lim), Some(off)) => Some(lim.saturating_add(off)),
        (Some(lim), None) => Some(lim),
        (None, _) => None,
    }
}

/// Human-readable label for an HPROF GC-root sub-tag (`types::heap::ROOT_*`), for
/// `@GCRoots`/`@GCRootInfo`/`@info` in analyze mode. Labels follow MAT's GC-root
/// naming (matching `report::format::gc_root_type_label`); an unrecognised code
/// falls back to `"root tag N"` so the value is never silently empty for a root.
pub fn root_tag_name(tag: u8) -> std::borrow::Cow<'static, str> {
    use crate::types::heap;
    let name = match tag {
        heap::ROOT_SYSTEM_CLASS => "System Class",
        heap::ROOT_JNI_GLOBAL => "JNI Global",
        heap::ROOT_JNI_LOCAL => "JNI Local",
        heap::ROOT_JAVA_FRAME => "Java Frame",
        heap::ROOT_NATIVE_STACK => "Native Stack",
        heap::ROOT_STICKY_CLASS => "Sticky Class",
        heap::ROOT_THREAD_BLOCK => "Thread Block",
        heap::ROOT_MONITOR_USED => "Busy Monitor",
        heap::ROOT_THREAD_OBJ => "Thread",
        heap::ROOT_UNKNOWN => "Unknown",
        heap::ROOT_INTERNED_STRING => "Interned String",
        heap::ROOT_DEBUGGER => "Debugger",
        heap::ROOT_VM_INTERNAL => "VM Internal",
        heap::ROOT_JNI_MONITOR => "JNI Monitor",
        // Any code outside the known HPROF sub-tag set: surface the numeric tag
        // rather than a misleading "Unknown" so the value stays diagnosable.
        other => return std::borrow::Cow::Owned(format!("root tag {other}")),
    };
    std::borrow::Cow::Borrowed(name)
}

/// Maps a dense object index to its object address (and back, if needed) for
/// building result rows in the late phase.
pub struct IdMap<'a> {
    /// Object address per dense index. Borrowed from the pass2 id tables.
    addr_of: &'a [u64],
}
impl<'a> IdMap<'a> {
    pub fn new(addr_of: &'a [u64]) -> Self {
        Self { addr_of }
    }
    pub fn to_addr(&self, dense: u32) -> u64 {
        self.addr_of.get(dense as usize).copied().unwrap_or(0)
    }
    pub fn has_addresses(&self) -> bool {
        !self.addr_of.is_empty()
    }
    pub fn to_addr_opt(&self, dense: u32) -> Option<u64> {
        self.addr_of.get(dense as usize).copied()
    }
    /// The dense index of the object at `addr`. Built once per address table on first use
    /// (reference-array elements are the only caller), then a hash lookup.
    pub fn to_dense(&self, addr: u64) -> Option<u32> {
        /// (address-table pointer, length, address -> dense index): keyed on the table it was built from.
        type ReverseIndex = (usize, usize, std::collections::HashMap<u64, u32>);
        thread_local! {
            static REVERSE: std::cell::RefCell<Option<ReverseIndex>> = const { std::cell::RefCell::new(None) };
        }
        let key = (self.addr_of.as_ptr() as usize, self.addr_of.len());
        REVERSE.with(|r| {
            let mut r = r.borrow_mut();
            if r.as_ref().is_none_or(|(p, l, _)| (*p, *l) != key) {
                let m: std::collections::HashMap<u64, u32> = self
                    .addr_of
                    .iter()
                    .enumerate()
                    .map(|(i, &a)| (a, i as u32))
                    .collect();
                *r = Some((key.0, key.1, m));
            }
            r.as_ref().and_then(|(_, _, m)| m.get(&addr).copied())
        })
    }
    #[cfg(test)]
    pub fn identity(_n: usize) -> Self {
        Self { addr_of: &[] }
    }
}

/// Borrowed late-phase context. Lives only inside the `dc_*`/retained window in
/// main. Later stages grow this struct — never remove fields.
pub struct LateCtx<'a> {
    /// Retained size per dense object index (bytes).
    pub retained: &'a [u64],
    /// Immediate dominator per dense index (`u32::MAX` for roots).
    pub idom: &'a [u32],
    /// Dominator-children CSR offsets (len = n+1).
    pub dc_off: &'a [u32],
    /// Dominator-children CSR targets (dense indices).
    pub dc_tgt: &'a [u32],
    /// Shallow size per dense index (bytes).
    pub shallow: &'a [u32],
    /// Dense-index → address mapping for building result rows.
    pub id_map: &'a IdMap<'a>,
    /// Forward-reference CSR offsets (len = n+1): node `i`'s out-edges are
    /// `fwd_tgt[fwd_off[i]..fwd_off[i+1]]`. Empty when RefWalk is not armed.
    /// The production forward CSR is freed before this window; RefWalk instead
    /// preserves a small query-gated per-field CSR (built only when a RefWalk
    /// query ran) and threads it in here (see `main.rs` resume site).
    pub fwd_off: &'a [u32],
    /// Forward-reference CSR targets (dense indices), parallel to `fwd_field`.
    pub fwd_tgt: &'a [u32],
    /// Per-edge field id, parallel to `fwd_tgt`: the interned field name of the
    /// reference that produced each out-edge. Used to follow a *named* hop.
    pub fwd_field: &'a [u32],
    /// Field-name → interned id table (name at index `id`). `field_id` scans it.
    pub field_names: &'a [String],
    /// Scan-captured RefWalk *tail* scalars, keyed by the resolved-target dense
    /// index. Populated (query-gated) only when a RefWalk query with a primitive
    /// field tail ran; empty otherwise. The late window joins the walked-to dense
    /// index against this to project the real tail value (option (b)).
    pub refwalk_tails: &'a std::collections::HashMap<u64, QueryValue>,
    /// True when RefWalk edge or tail capture overflowed its cap during the scan,
    /// so the per-field CSR is incomplete and RefPath results may be partial.
    /// OR'd into each RefPath result's `truncated` flag.
    pub refwalk_truncated: bool,
    /// True when the toString(s) string-capture table overflowed its cap during
    /// the scan, meaning some String instances were not captured and toString(s)
    /// results may be partial. OR'd into each `ResolveStringValues` result's
    /// `truncated` flag.
    pub string_values_truncated: bool,
    /// Inbound-reference CSR offsets (len n+1): node i's referrers are
    /// `in_tgt[in_off[i]..in_off[i+1]]`. Empty when `@inbounds` is not armed.
    pub in_off: &'a [u32],
    /// Inbound-reference CSR targets (dense referrer indices), parallel to in_off.
    pub in_tgt: &'a [u32],
    /// Retained forward-edge store for `@outbounds`/`path` (L1+L2 compressed),
    /// or `None` when no forward-edge feature is armed.
    pub retained_edges: Option<&'a crate::query::retained_edges::RetainedEdges>,
    /// Decoded `toString(s)` values: `dense_idx → String`. Populated (query-gated)
    /// only when a toString(s) query ran; empty otherwise (non-toString runs keep
    /// the shared `EMPTY_STRING_VALUES` borrow, byte/RSS-identical to before).
    pub string_values: &'a std::collections::HashMap<u32, String>,
    /// GC-root sub-tag per root object: `dense_idx → heap::ROOT_*`. Populated
    /// (query-gated) only when a `@GCRoots`/`@GCRootInfo`/`@info` query armed
    /// `needs.gc_roots`; empty otherwise (non-gcroot runs keep the shared
    /// `EMPTY_GC_ROOT_TAGS` borrow, byte/RSS-identical to before). A dense index
    /// absent from the map is a non-root object → `@GCRootInfo`/`@info` project
    /// `Null`. Built by zipping `g.gc_root_indices` with `g.gc_root_types` (the
    /// two are aligned 1:1 by construction — see `pass2::mod` and
    /// `report::build`), so no address→dense re-derivation is needed.
    pub gc_root_tags: &'a std::collections::HashMap<u32, u8>,
    /// Per-object class histogram row index, 1:1 with dense object indices.
    /// `class_names[class_idx[dense]]` gives the object's class name. Empty when
    /// not needed (non-classof queries) — `class_name_of` returns `None`.
    pub class_idx: &'a [u32],
    /// Class histogram row names, indexed by the values in `class_idx`.
    pub class_names: &'a [String],
    /// Pre-classified category per class-histogram-row index.
    /// `class_categories[class_idx[dense_obj_idx]]` = `"jdk"` | `"framework"` | `"other"` | user-name.
    /// Empty slice when not available (test contexts).
    pub class_categories: &'a [String],
    /// Per-class-table-row superclass index (u32::MAX = no superclass / java.lang.Object).
    /// See `Graph::class_super_idx`. Empty slice when not available (test contexts).
    pub class_super_idx: &'a [u32],
    /// Per-dense-index element count for known collection objects.
    /// `(dense_idx, element count)` sorted by index; see `pass2::coll_size_of`.
    /// Empty when not available or shorter than `n` (non-collection indices stay u32::MAX).
    pub coll_sizes: &'a [(u32, u32)],
    /// Collection descriptors for `@fillRatio` computation. The forward CSR
    /// (`fwd_off`/`fwd_tgt`/`fwd_field`) must be non-empty for `@fillRatio` to
    /// return meaningful results; otherwise it returns `Null` silently.
    pub coll_descs: &'a [crate::collections::CollDesc],
    /// Absolute path to the dump file. Used by `array_index_rows` to seek to
    /// object records for `s[i]` / `s[start:end]` evaluation. `None` when the
    /// late context is constructed without a file reference (e.g. unit tests).
    pub dump_path: Option<std::path::PathBuf>,
    /// In-memory per-dense-index byte offsets captured during pass1 (from
    /// `ReplCache`). When non-empty, `array_index_rows` uses these directly
    /// instead of looking up the disk `offsets.bin`. Empty when the late context
    /// was built without offset capture (fallback: disk read).
    pub offsets: &'a [u64],
    /// HPROF identifier width (4 or 8 bytes). Needed by `array_index_rows` to
    /// parse array element type/class fields when seeking by offset.
    pub id_size: usize,
}

impl LateCtx<'_> {
    /// The interned id of a field name, or `None` if the name is unknown. Linear
    /// scan over the (small) interning table; RefWalk resolves one id per hop.
    pub fn field_id(&self, name: &str) -> Option<u32> {
        self.field_names
            .iter()
            .position(|f| f == name)
            .map(|p| p as u32)
    }

    /// The scan-captured tail scalar for a resolved-target dense index, if one
    /// was captured (primitive tail). `None` for object-ref tails or dead ends.
    pub fn refwalk_tail(&self, dense: u32, kind: u32) -> Option<&QueryValue> {
        self.refwalk_tails
            .get(&crate::query::refwalk::tail_key(dense, kind))
    }

    /// The decoded toString(s) text for a String instance at `dense`. `None`
    /// when no toString query ran or the instance was not captured (cap overflow).
    pub fn string_value(&self, dense: u32) -> Option<&str> {
        self.string_values.get(&dense).map(String::as_str)
    }

    /// The GC-root sub-tag of the object at `dense`, or `None` if it is not a
    /// GC root (or no gcroot query armed the map). `@GCRootInfo`/`@GCRoots`
    /// project the tag's label for a root and `Null` for a non-root.
    pub fn gc_root_tag(&self, dense: u32) -> Option<u8> {
        self.gc_root_tags.get(&dense).copied()
    }

    /// The class name of the object at `dense`, or `None` when class data is
    /// not available (empty `class_idx` means not threaded into this window).
    pub fn class_name_of(&self, dense: u32) -> Option<&str> {
        let row = *self.class_idx.get(dense as usize)? as usize;
        self.class_names.get(row).map(String::as_str)
    }

    /// True when the object at `dense` is an instance of `class_name`, using
    /// late-window class hierarchy data when available.
    pub fn is_instance_of_dense(&self, dense: u32, class_name: &str) -> bool {
        let Some(mut row) = self.class_idx.get(dense as usize).copied() else {
            return false;
        };
        loop {
            let Some(name) = self.class_names.get(row as usize) else {
                return false;
            };
            if crate::query::execute::class_name_matches(name, class_name) {
                return true;
            }
            let Some(next) = self.class_super_idx.get(row as usize).copied() else {
                return false;
            };
            if next == u32::MAX {
                return false;
            }
            row = next;
        }
    }

    /// The immediate dominator's dense index, or `None` when the object has no
    /// dominator: either it is a GC root (its idom is the virtual super-root at
    /// index `n`, stored as `idom.len() - 1`) or it is unreachable/undefined
    /// (`u32::MAX`). Mirrors `@dominatorClass`, which returns Null in both cases.
    pub fn dominator_of(&self, dense: u32) -> Option<u32> {
        let d = *self.idom.get(dense as usize)?;
        if d == u32::MAX || (d as usize) + 1 == self.idom.len() {
            None
        } else {
            Some(d)
        }
    }

    /// `@dominatorDepth` of `dense`: NULL for an unreachable object (no
    /// dominator chain exists), else [`LateCtx::dominator_depth`].
    pub fn dominator_depth_value(&self, dense: u32) -> QueryValue {
        // Unreachable objects (idom undefined) have no depth: NULL, as in
        // `heap export-db`'s `dominator_depth`.
        if self.idom.get(dense as usize).copied() == Some(u32::MAX) {
            QueryValue::Null
        } else {
            QueryValue::Int(self.dominator_depth(dense) as i64)
        }
    }

    /// Distance (in dominator hops) from the GC roots. `0` when the object has no
    /// real dominator — it is a GC root / directly retained by the virtual
    /// super-root. This keeps `@dominatorDepth` consistent with `dominator_of`
    /// and `@dominatorClass`, which both report Null for such objects.
    pub fn dominator_depth(&self, dense: u32) -> u32 {
        let mut depth: u32 = 0;
        let mut cur = dense;
        while let Some(dom) = self.dominator_of(cur) {
            depth += 1;
            cur = dom;
            if depth > DOMINATOR_DEPTH_CAP {
                break;
            }
        }
        depth
    }
}

/// Resolve one reference hop: for each source dense index, emit the target dense
/// indices reachable via a forward-ref edge whose field name matches `field`.
/// An unknown field name (or an empty forward CSR) yields no targets.
pub fn resolve_hop(sources: &[u32], field: &str, ctx: &LateCtx) -> Vec<u32> {
    let Some(fid) = ctx.field_id(field) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &s in sources {
        let si = s as usize;
        if si + 1 >= ctx.fwd_off.len() {
            continue;
        }
        let (start, end) = (ctx.fwd_off[si] as usize, ctx.fwd_off[si + 1] as usize);
        // S-09: cap end against both target arrays to avoid OOB on corrupt CSR.
        let end = end.min(ctx.fwd_tgt.len()).min(ctx.fwd_field.len());
        for k in start..end {
            if ctx.fwd_field[k] == fid {
                out.push(ctx.fwd_tgt[k]);
            }
        }
    }
    out
}

/// Walk a full RefPath: fold `resolve_hop` over each hop, returning the final
/// frontier of resolved dense indices. An empty `hops` returns the seeds.
pub fn walk_refpath(seeds: &[u32], hops: &[String], ctx: &LateCtx) -> Vec<u32> {
    let mut frontier = seeds.to_vec();
    for h in hops {
        frontier = resolve_hop(&frontier, h, ctx);
    }
    frontier
}

/// Gather the neighbours of each row in `rows` in direction `dir`.
/// `Inbound`: referrers via the inbound CSR (`in_off`/`in_tgt`).
/// `Outbound`: forward targets via the retained edge store (`retained_edges`);
/// yields nothing if that store is absent.
/// Returns the concatenated neighbour dense indices (duplicates possible across
/// rows; dedup is the caller's concern). Bounds-checked against the CSR length.
pub fn edge_lookup(rows: &[u32], dir: EdgeDir, ctx: &LateCtx) -> Vec<u32> {
    let mut out = Vec::new();
    match dir {
        EdgeDir::Inbound => {
            for &r in rows {
                let ri = r as usize;
                // node ri's referrers live in in_tgt[in_off[ri]..in_off[ri+1]];
                // guard both offset reads against a too-short (or empty) CSR.
                if ri + 1 >= ctx.in_off.len() {
                    continue;
                }
                let (start, end) = (ctx.in_off[ri] as usize, ctx.in_off[ri + 1] as usize);
                out.extend_from_slice(&ctx.in_tgt[start..end]);
            }
        }
        EdgeDir::Outbound => {
            if let Some(re) = ctx.retained_edges {
                for &r in rows {
                    out.extend(re.targets_of(r));
                }
            }
        }
    }
    out
}

/// Bounded forward BFS from `from`, at most `depth_cap` levels, following the
/// retained forward edge store. Stops early if a node whose dense index is in
/// `target_rows` is reached. Frontier truncated at `PATH_FRONTIER_CAP` (returns
/// `capped=true` when hit). Returns `(reached_nodes, capped)` where reached_nodes
/// is the set of dense indices visited (BFS order, deduped). Never materializes
/// the whole graph — walks only the retained subgraph via `retained_edges`.
pub fn bounded_path(
    from: u32,
    target_rows: &[u32],
    depth_cap: usize,
    ctx: &LateCtx,
) -> (Vec<u32>, bool) {
    // No forward edge store armed: only the seed is "reached".
    let Some(re) = ctx.retained_edges else {
        return (vec![from], false);
    };
    let targets: std::collections::HashSet<u32> = target_rows.iter().copied().collect();

    let mut visited: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut reached: Vec<u32> = Vec::new();
    let mut capped = false;

    visited.insert(from);
    reached.push(from);
    // Early stop: the seed itself may already be a target.
    if targets.contains(&from) {
        return (reached, capped);
    }

    let mut frontier: Vec<u32> = vec![from];
    for _ in 0..depth_cap {
        if frontier.is_empty() {
            break;
        }
        let mut next: Vec<u32> = Vec::new();
        let mut hit_target = false;
        for &node in &frontier {
            for t in re.targets_of(node) {
                if visited.insert(t) {
                    reached.push(t);
                    if targets.contains(&t) {
                        hit_target = true;
                    }
                    next.push(t);
                    // S-04: cap both the next frontier and the total reached set.
                    if next.len() > PATH_FRONTIER_CAP || reached.len() > PATH_FRONTIER_CAP {
                        next.truncate(PATH_FRONTIER_CAP);
                        capped = true;
                        break;
                    }
                }
            }
            if capped {
                break;
            }
        }
        // A target was reached at this level: stop expanding further.
        if hit_target {
            break;
        }
        frontier = next;
    }
    (reached, capped)
}

/// Finalize a Phase-1 QueryExecState: run each pending carry through its
/// `late_ops`, merge with finished results in original slot order.
pub fn resume(state: QueryExecState, queries: &[Query], ctx: &LateCtx) -> Vec<QueryResult> {
    let (finished, pending) = state.into_parts();
    let mut slotted: Vec<(usize, QueryResult)> = finished;
    // Results already finalized at scan time were produced from the same edge
    // table; if its cap was hit they must carry the truncation disclosure too.
    for (slot, r) in slotted.iter_mut() {
        if let Some(q) = queries.get(*slot) {
            flag_refwalk_truncation(r, q, ctx);
        }
    }
    for entry in pending {
        let r = run_entry_flagged(&entry, &queries[entry.slot], ctx);
        slotted.push((entry.slot, r));
    }
    slotted.sort_by_key(|(slot, _)| *slot);
    slotted.into_iter().map(|(_, r)| r).collect()
}

/// Finalize a Phase-1 QueryExecState WITHOUT a late context: used by the
/// query-only fast path (`run_single_dump`) that never computes retained sizes
/// or dominators. Finished results pass through in slot order; any pending
/// cross-phase carry (a `@retainedHeapSize` query) cannot be answered here, so
/// it produces an actionable error result rather than silently empty rows.
pub fn resume_without_late_ctx(state: QueryExecState) -> Vec<QueryResult> {
    let (finished, pending) = state.into_parts();
    let mut slotted: Vec<(usize, QueryResult)> = finished;
    for entry in pending {
        // Tailor the error to what the entry actually needs so the message names
        // the real cause (a generic "@retainedHeapSize" message would mislead a
        // user running an edge or dominator query). Every one of these features
        // needs a structure built only in the full analyze scan (reference CSR,
        // inbound/forward edge store, dominator tree, or post-scan retained
        // sizes), none of which the query-only path builds. Classify by the plan
        // so the fix ("run the full report") is attached to the right feature.
        let error = if entry
            .plan
            .late_ops
            .iter()
            .any(|op| matches!(op, StageOp::EntriesExpand { .. }))
        {
            // Check FROM ENTRIES before ref_walk: FROM ENTRIES also sets
            // needs.ref_walk, so the ref_walk branch would fire first and give
            // a misleading "reference-path" message.
            "FROM ENTRIES requires the forward reference graph; \
             it is not available in the query-only path. Run the full \
             report (drop --query-only) to use FROM ENTRIES queries."
        } else if entry.plan.needs.ref_walk {
            "reference-path (N-hop `x.field.tail`) queries require the full \
             analysis pipeline; the reference graph is not built in the \
             query-only path. Run the full report (drop --query-only) to use \
             reference-path queries."
        } else if entry
            .plan
            .late_ops
            .iter()
            .any(|op| matches!(op, StageOp::EdgeLookup { .. } | StageOp::BoundedPath { .. }))
        {
            "edge queries (`@inbounds`/`@outbounds`/`path(a, b)`) require the \
             full analysis pipeline; the reference edge index is not built in \
             the query-only path. Run the full report (drop --query-only) to \
             use edge queries."
        } else if entry.plan.needs.dominator_children {
            "dominator queries (`dominators(x)`/`AS RETAINED SET`) require the \
             full analysis pipeline; the dominator tree is not built in the \
             query-only path. Run the full report (drop --query-only) to use \
             dominator queries."
        } else if entry.plan.needs.gc_roots {
            "@GCRoots/@GCRootInfo require the full analysis pipeline; \
             GC-root type data is not collected in the query-only path. \
             Use `@root` (boolean GC-root flag) instead, or run the full \
             report (drop --query-only) to use @GCRoots/@GCRootInfo."
        } else {
            "@retainedHeapSize requires the full analysis pipeline; \
             it is not available in the query-only path. Run the full \
             report (drop --query-only) to use retained-size queries."
        };
        slotted.push((
            entry.slot,
            QueryResult {
                name: entry.name.clone(),
                oql: String::new(),
                columns: Vec::new(),
                rows: Vec::new(),
                row_count: 0,
                truncated: false,
                error: Some(error.to_string()),
                note: None,
                viz: None,
                elapsed_ms: None,
            },
        ));
    }
    slotted.sort_by_key(|(slot, _)| *slot);
    slotted.into_iter().map(|(_, r)| r).collect()
}

/// Run a single cross-phase entry against the given late context.
/// Exposed `pub(crate)` for the query-only hybrid resume path.
pub(crate) fn run_entry_pub(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    run_entry_flagged(entry, q, ctx)
}

/// ORDER BY for late rows (`rows[i]` came from dense object `idxs[i]`). A key that
/// is an output column sorts by that column; any other key (`ORDER BY l.value`
/// while only decoded text is selected) used to be dropped, leaving the rows
/// unsorted. Its value is read from what the scan captured for the object
/// (plain fields) or evaluated in the late window (paths, decoded text).
fn sort_late_rows(
    q: &Query,
    columns: &[QueryColumn],
    rows: &mut Vec<Vec<QueryValue>>,
    idxs: &[u32],
    carry: &crate::query::carry::Carry,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) {
    let Some(ob) = &q.order_by else { return };
    if rows.len() != idxs.len() {
        // Defensive: rows and indices must be parallel; fall back to column keys.
        let resolved = crate::query::execute::resolve_order_by_keys(q, columns, ob);
        crate::query::execute::sort_rows_by_columns(rows, &resolved);
        return;
    }
    enum Key {
        Col(usize),
        Hidden(Vec<QueryValue>),
    }
    let mut keys: Vec<(Key, crate::query::ast::SortDir)> = Vec::new();
    for (ki, (expr, dir)) in ob.keys.iter().enumerate() {
        if let Some(ci) = crate::query::execute::order_by_column_index(q, columns, expr) {
            keys.push((Key::Col(ci), *dir));
            continue;
        }
        let col = q.select.len() + ki;
        let vals: Vec<QueryValue> = idxs
            .iter()
            .map(|&i| match carry.scan_value(i, col) {
                Some(v) => v.clone(),
                None => {
                    let ret = ctx.retained.get(i as usize).copied().unwrap_or(0);
                    eval_late_expr_multi(expr, i, ret, ctx, like_regexes)
                }
            })
            .collect();
        keys.push((Key::Hidden(vals), *dir));
    }
    if keys.is_empty() {
        return;
    }
    let mut perm: Vec<usize> = (0..rows.len()).collect();
    perm.sort_by(|&a, &b| {
        for (k, dir) in &keys {
            let (av, bv) = match k {
                Key::Col(c) => (
                    rows[a].get(*c).unwrap_or(&QueryValue::Null),
                    rows[b].get(*c).unwrap_or(&QueryValue::Null),
                ),
                Key::Hidden(v) => (&v[a], &v[b]),
            };
            let ord = crate::query::execute::total_cmp_query_value(av, bv);
            let ord = match dir {
                crate::query::ast::SortDir::Asc => ord,
                crate::query::ast::SortDir::Desc => ord.reverse(),
            };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    let mut taken: Vec<Option<Vec<QueryValue>>> = rows.drain(..).map(Some).collect();
    *rows = perm
        .into_iter()
        .map(|i| taken[i].take().unwrap_or_default())
        .collect();
}

/// Append one hidden `__join:<expr>` column per JOIN to late rows: the join
/// key of the FROM side (often `toString(x.f)` or a plain field) is not part
/// of the SELECT list, so the join step could not otherwise see it.
#[allow(clippy::too_many_arguments)]
fn append_join_keys(
    q: &Query,
    entry: &CrossPhaseEntry,
    columns: &mut Vec<QueryColumn>,
    rows: &mut [Vec<QueryValue>],
    idxs: &[u32],
    carry: &crate::query::carry::Carry,
    ctx: &LateCtx,
    like: &std::collections::HashMap<String, regex::Regex>,
) {
    if entry.plan.join_plans.is_empty() || rows.len() != idxs.len() {
        return;
    }
    let slots = crate::query::plan::late_slots(q);
    for e in crate::query::run::join_lhs_exprs(&entry.plan.join_plans) {
        columns.push(QueryColumn {
            name: crate::query::run::join_key_column(e),
        });
        let ne = crate::query::plan::norm_window_expr(q, e);
        for (row, &i) in rows.iter_mut().zip(idxs) {
            let ret = ctx.retained.get(i as usize).copied().unwrap_or(0);
            row.push(late_val(&ne, i, ret, carry, &slots, ctx, like));
        }
    }
}

/// Window functions over carried objects. Window keys (`PARTITION BY` /
/// `ORDER BY` / the LAG/LEAD argument) are often not output columns
/// (`ORDER BY toString(n.label)`), so each key is materialized per row as a
/// hidden trailing column — copied from the output column that already holds
/// it, else evaluated for the object — and the standard window pass runs on
/// the widened rows. Window values do not depend on the final row order, so
/// this runs before the outer ORDER BY (which may sort by a window column).
#[allow(clippy::too_many_arguments)]
fn apply_windows_late(
    q: &Query,
    columns: &[QueryColumn],
    rows: &mut [Vec<QueryValue>],
    idxs: &[u32],
    carry: &crate::query::carry::Carry,
    ctx: &LateCtx,
    like: &std::collections::HashMap<String, regex::Regex>,
) {
    use crate::query::ast::SelectItem as SI;
    if !q.select.iter().any(|it| matches!(it, SI::Window { .. })) {
        return;
    }
    if rows.len() != idxs.len() {
        apply_windows_after_sort(q, columns, rows);
        return;
    }
    let slots = crate::query::plan::late_slots(q);
    let mut wq = q.clone();
    let mut cols: Vec<QueryColumn> = columns.to_vec();
    let mut hidden: Vec<Vec<QueryValue>> = Vec::new();
    let mut materialize = |e: &Expr, rows: &[Vec<QueryValue>]| -> Expr {
        let e = &crate::query::plan::norm_window_expr(q, e);
        let name = format!("__wk{}", hidden.len());
        let vals: Vec<QueryValue> =
            match crate::query::execute::order_by_column_index(q, columns, e) {
                Some(ci) => rows
                    .iter()
                    .map(|r| r.get(ci).cloned().unwrap_or(QueryValue::Null))
                    .collect(),
                None => idxs
                    .iter()
                    .map(|&i| {
                        let ret = ctx.retained.get(i as usize).copied().unwrap_or(0);
                        late_val(e, i, ret, carry, &slots, ctx, like)
                    })
                    .collect(),
            };
        hidden.push(vals);
        cols.push(QueryColumn { name: name.clone() });
        Expr::Attr(Attr::Field(name))
    };
    for it in wq.select.iter_mut() {
        if let SI::Window { arg, over, .. } = it {
            if let Some(a) = arg {
                **a = materialize(a, rows);
            }
            for e in over.partition_by.iter_mut() {
                *e = materialize(e, rows);
            }
            for (e, _) in over.order_by.iter_mut() {
                *e = materialize(e, rows);
            }
        }
    }
    let width = columns.len();
    let mut wide: Vec<Vec<QueryValue>> = rows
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
    for (r, w) in rows.iter_mut().zip(wide) {
        for (ci, it) in q.select.iter().enumerate() {
            if matches!(it, SI::Window { .. }) {
                if let Some(v) = w.get(ci) {
                    r[ci] = v.clone();
                }
            }
        }
    }
}

/// B7: window-function columns (`ROW_NUMBER()`/`RANK()`/`DENSE_RANK() OVER …`)
/// are materialized as Null placeholders during the scan; the executors in
/// `execute.rs` fill them via `apply_window_functions`, but the stage-runner
/// paths never did — so window columns stayed Null for every row on the
/// scan pipeline. Call this once the rows are in final ORDER BY order:
/// `apply_window_functions` sorts partition-index copies internally and never
/// reorders `rows`, so the outer sort is preserved.
#[allow(dead_code)]
fn apply_windows_after_sort(q: &Query, columns: &[QueryColumn], rows: &mut [Vec<QueryValue>]) {
    if q.select
        .iter()
        .any(|it| matches!(it, crate::query::ast::SelectItem::Window { .. }))
    {
        crate::query::execute::apply_window_functions(rows, columns, q, 0, &[]);
    }
}

/// True when any SELECT item or the WHERE clause walks a reference path.
fn query_walks_refpath(q: &Query) -> bool {
    let attr_walks = |a: &Attr| matches!(a, Attr::RefPath { .. });
    q.select.iter().any(|it| match it {
        SelectItem::Attr(a) => attr_walks(a),
        SelectItem::Aggregate { arg, .. } => matches!(&**arg, SelectItem::Attr(a) if attr_walks(a)),
        SelectItem::Expr(e) => expr_has_attr(e, &attr_walks),
        _ => false,
    }) || q
        .where_
        .as_ref()
        .is_some_and(crate::query::plan::pred_uses_refpath)
}

/// `run_entry` plus the truncation disclosure: when the reference-path edge table
/// hit its cap (`--refwalk-edge-cap`), every path read through it may be `null`
/// for objects past the cap, so the result must say so rather than look complete.
fn run_entry_flagged(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    let mut r = run_entry(entry, q, ctx);
    flag_refwalk_truncation(&mut r, q, ctx);
    r
}

fn flag_refwalk_truncation(r: &mut QueryResult, q: &Query, ctx: &LateCtx) {
    if r.error.is_none() && ctx.refwalk_truncated && query_walks_refpath(q) {
        r.truncated = true;
        r.note.get_or_insert_with(|| {
            "reference-path edge capture hit its cap (--refwalk-edge-cap / \
             HPROF_REFWALK_EDGE_CAP): paths through objects past the cap read \
             null and rows may be missing. Raise or remove the cap."
                .to_string()
        });
    }
}

fn run_entry(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    // Dominator/retained-set ops each produce a one-column ObjRef result and
    // fully own row building; they never fall through to join_retained.
    //
    // Pre-filter carried indices by any deferred WHERE predicate (one that was
    // skipped at scan time because it contains @retainedHeapSize / toString /
    // RefPath). Dominator/edge/retained-set ops use their own early-return plan
    // paths (not JoinRetained), so they must apply the deferred filter themselves.
    // join_retained, string_values_rows, and array_index_rows apply it internally per row.
    let has_deferred_where = q.where_.as_ref().is_some_and(|p| {
        crate::query::plan::pred_uses_retained(p)
            || crate::query::plan::pred_uses_tostring(p)
            || crate::query::plan::pred_uses_refpath(p)
            || crate::query::plan::pred_uses_class_metadata(p)
            || crate::query::plan::pred_uses_edge(p)
            || crate::query::plan::pred_uses_dominator_of(p)
            || crate::query::plan::pred_uses_fill_ratio(p)
            || crate::query::plan::pred_uses_gc_roots(p)
    });
    let like_regexes = crate::query::execute::compile_like_regexes(q).unwrap_or_default();
    let get_filtered_idx = |carry: &CrossPhaseEntry| -> Vec<u32> {
        if has_deferred_where {
            carry
                .carry
                .indices()
                .into_iter()
                .filter(|&s| {
                    let ret = *ctx.retained.get(s as usize).unwrap_or(&0);
                    deferred_where_passes(q, s, ret, ctx, &like_regexes)
                })
                .collect()
        } else {
            carry.carry.indices()
        }
    };
    for op in &entry.plan.late_ops {
        match op {
            StageOp::JoinRetained => {}
            StageOp::DominatorChildren { cap } => {
                let idx = get_filtered_idx(entry);
                let children = run_dominator_children(&idx, *cap, ctx);
                let truncated = entry.carry.truncated() || children.len() >= *cap;
                return dominator_rows(entry, q, &children, truncated, ctx);
            }
            StageOp::DominatorOf => {
                let idx = get_filtered_idx(entry);
                let idoms = run_dominator_of(&idx, ctx);
                return dominator_rows(entry, q, &idoms, entry.carry.truncated(), ctx);
            }
            StageOp::PathToRoot => {
                let seeds = get_filtered_idx(entry);
                let chain = run_path_to_root(&seeds, ctx);
                return dominator_rows(entry, q, &chain, entry.carry.truncated(), ctx);
            }
            StageOp::RetainedSet { cap } => {
                let seeds = get_filtered_idx(entry);
                let (set, trunc) = run_retained_set_per_seed(&seeds, *cap, ctx);
                let truncated = entry.carry.truncated() || trunc;
                return retained_set_rows(entry, q, &set, truncated, ctx);
            }
            // The plan emits one RefWalkResolve op per hop, but the whole walk is
            // driven off the query's RefPath AST in one pass here — the first op
            // handles the entire path, so later per-hop ops are skipped.
            // Exception: for GROUP BY queries with a RefPath GROUP BY key, the
            // RefPath resolution happens inside join_retained_group_by (via
            // eval_late_gb_key), not here. Fall through to join_retained instead.
            StageOp::RefWalkResolve { .. } => {
                // `refpath_rows` projects 1:1 and has no aggregation, so an ungrouped
                // aggregate over a path (`SUM(x.a.b)`, `MAX(x.a.@retainedHeapSize)`)
                // used to come out as one `null` row per object. Those queries fall
                // through to `join_retained`, whose aggregate path evaluates the path
                // through `eval_late_expr_multi`.
                let aggregates = q
                    .select
                    .iter()
                    .any(|it| matches!(it, SelectItem::Aggregate { .. }));
                if entry.plan.kind != crate::query::plan::StageKind::GroupBy && !aggregates {
                    return refpath_rows(entry, q, ctx);
                }
                // GroupBy: let the op loop continue; join_retained will dispatch to
                // join_retained_group_by which uses eval_late_gb_key.
            }
            StageOp::EdgeLookup { dir } => {
                let idx = get_filtered_idx(entry);
                let neighbours = edge_lookup(&idx, *dir, ctx);
                return dominator_rows(entry, q, &neighbours, entry.carry.truncated(), ctx);
            }
            StageOp::BoundedPath { depth_cap } => {
                // Bounded forward walk from each carried seed; concatenate reached
                // nodes. `target_rows` is empty by design (parity-lite): path(a, b)
                // emits the bounded forward-reachable subgraph from the FROM seeds.
                // `to`-operand early-stop needs a per-index class map we intentionally
                // don't keep (MEMORY-CRITICAL: no flat per-object Vec<u32>).
                let seeds = get_filtered_idx(entry);
                let mut reached = Vec::new();
                let mut capped = false;
                for s in seeds {
                    let (nodes, c) = bounded_path(s, &[], *depth_cap, ctx);
                    reached.extend(nodes);
                    capped |= c;
                }
                return dominator_rows(entry, q, &reached, entry.carry.truncated() || capped, ctx);
            }
            StageOp::ResolveStringValues => {
                return string_values_rows(entry, q, ctx);
            }
            StageOp::ResolveArrayIndex => {
                return array_index_rows(entry, q, ctx);
            }
            StageOp::ResolveClassMetadata => {
                // Gate-only op: the actual @category/@superclass/@collectionSize
                // projection is handled by project_late_row; no early return.
            }
            StageOp::ResolveDominatorAttrs => {
                // Gate-only op: preserves needs.dominator_children through
                // eliminate_dead_needs so idom[] is built for @dominatorClass /
                // @dominatorDepth / dominatorof(x) in mixed-select queries.
                // Projection is handled by project_late_row; no early return.
            }
            StageOp::EntriesExpand { class } => {
                if ctx.fwd_off.is_empty() {
                    return QueryResult {
                        name: entry.name.clone(),
                        oql: String::new(),
                        columns: Vec::new(),
                        rows: Vec::new(),
                        row_count: 0,
                        truncated: false,
                        error: Some(
                            "FROM ENTRIES requires the full analysis pipeline \
                             (forward reference graph). Run without --query-only."
                                .to_string(),
                        ),
                        note: None,
                        viz: None,
                        elapsed_ms: None,
                    };
                }
                let r = entries_expand_rows(entry, class, ctx);
                // The expanded `(index, element)` / `(key, value)` rows are the row source: the
                // query's select list, WHERE, GROUP BY, HAVING and ORDER BY run over them.
                let bare_star = q.select.len() == 1 && matches!(q.select[0], SelectItem::Star);
                return if r.error.is_none() && !bare_star {
                    crate::query::run::run_rows_query(q, &entry.plan, &r)
                } else {
                    r
                };
            }
            // Later phases add more StageOp variants; an unhandled op must fail
            // loudly rather than silently dropping the query's late work.
            #[allow(unreachable_patterns)]
            other => {
                return QueryResult {
                    name: entry.name.clone(),
                    oql: String::new(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    row_count: 0,
                    truncated: false,
                    error: Some(format!("stage op {other:?} not supported in this phase")),
                    note: None,
                    viz: None,
                    elapsed_ms: None,
                };
            }
        }
    }
    join_retained(entry, q, ctx)
}

/// Build a single-column result of object references from a set of dense
/// indices (dominator children / idoms / retained closure). LIMIT is applied
/// here since these ops don't route through join_retained.
fn dominator_rows(
    entry: &CrossPhaseEntry,
    q: &Query,
    indices: &[u32],
    mut truncated: bool,
    ctx: &LateCtx,
) -> QueryResult {
    let mut indices = indices.to_vec();
    if let Some(limit) = stage_limit(q) {
        if indices.len() as u64 > limit {
            indices.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }
    let col = q
        .select_aliases
        .first()
        .and_then(|o| o.as_deref())
        .map(|s| s.to_string())
        .or_else(|| q.select.first().map(crate::query::execute::column_name))
        .unwrap_or_else(|| "*".to_string());
    let rows: Vec<Vec<QueryValue>> = indices
        .iter()
        .map(|&i| {
            vec![QueryValue::ObjRef {
                index: i as u64,
                class: ctx.class_name_of(i).unwrap_or("?").to_string(),
                addr: ctx.id_map.to_addr_opt(i),
            }]
        })
        .collect();
    // OFFSET is applied by collapse_union_results after stage_limit over-collects.
    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns: vec![QueryColumn { name: col }],
        row_count: rows.len() as u64,
        rows,
        truncated,
        error: None,
        note: None,
        viz: None,
        elapsed_ms: None,
    }
}

/// Build a two-column result `(source, retained)` for `AS RETAINED SET`: each row
/// associates one retained-closure member back to the seed (source) object it
/// belongs to. Unlike `dominator_rows`, the closure is computed PER SEED so the
/// retained objects are attributed to their source rather than merged into one
/// flat table. The source column is named after the FROM alias (`x` in
/// `FROM Thread x`) and the second column is `retained`.
fn retained_set_rows(
    entry: &CrossPhaseEntry,
    q: &Query,
    pairs: &[(u32, u32)],
    mut truncated: bool,
    ctx: &LateCtx,
) -> QueryResult {
    let mut pairs = pairs.to_vec();
    if let Some(limit) = stage_limit(q) {
        if pairs.len() as u64 > limit {
            pairs.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }
    let source_col = q.alias.clone().unwrap_or_else(|| "source".to_string());
    let rows: Vec<Vec<QueryValue>> = pairs
        .iter()
        .map(|&(s, m)| {
            vec![
                QueryValue::ObjRef {
                    index: s as u64,
                    class: ctx.class_name_of(s).unwrap_or("?").to_string(),
                    addr: ctx.id_map.to_addr_opt(s),
                },
                QueryValue::ObjRef {
                    index: m as u64,
                    class: ctx.class_name_of(m).unwrap_or("?").to_string(),
                    addr: ctx.id_map.to_addr_opt(m),
                },
            ]
        })
        .collect();
    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns: vec![
            QueryColumn { name: source_col },
            QueryColumn {
                name: "retained".to_string(),
            },
        ],
        row_count: rows.len() as u64,
        rows,
        truncated,
        error: None,
        note: None,
        viz: None,
        elapsed_ms: None,
    }
}

/// Resolve an N-hop `RefPath` projection in the P2 late window. For each carried
/// seed, walk the hop fields to the resolved target's dense index and project the
/// tail: an identity attr (`@objectId`/`@objectAddress`) answered directly from
/// the dense index; a scalar field tail looked up in the scan-captured tail table
/// (`ctx.refwalk_tail`). Dead ends and object-ref/absent tails project `Null`; an
/// absent tail attaches an advisory note. A predicate-critical RefPath in WHERE
/// filters seeds by comparing the resolved tail against the predicate RHS.
fn refpath_rows(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    // Compile LIKE/NOT LIKE regexes for this query's WHERE predicates. They were
    // already validated at plan time, so compilation here is infallible for
    // well-formed queries; errors fall back to an empty map (LIKE never matches).
    // This is called once per query entry (not per row), so it does not hot-path.
    let like_regexes = crate::query::execute::compile_like_regexes(q).unwrap_or_default();

    let seeds: Vec<u32> = entry.carry.indices();
    let mut note: Option<String> = None;

    // Apply all deferred WHERE predicates (retained, toString, and RefPath) using
    // the unified evaluator. Since eval_late_expr_multi now resolves Attr::RefPath
    // by walking hops from the seed, this correctly handles queries that mix
    // multiple distinct RefPath comparisons in the WHERE clause.
    let has_where = q.where_.is_some();
    let kept: Vec<u32> = if has_where {
        seeds
            .iter()
            .copied()
            .filter(|&s| {
                let ret = *ctx.retained.get(s as usize).unwrap_or(&0);
                deferred_where_passes(q, s, ret, ctx, &like_regexes)
            })
            .collect()
    } else {
        seeds.clone()
    };

    let columns: Vec<QueryColumn> = crate::query::execute::query_columns(q);
    let mut rows: Vec<Vec<QueryValue>> = Vec::new();
    for &s in &kept {
        let row: Vec<QueryValue> = q
            .select
            .iter()
            .enumerate()
            .map(|(col, it)| match it {
                // Plain primitive field of the seed: captured during the scan.
                SelectItem::Attr(Attr::Field(_)) => entry
                    .carry
                    .scan_value(s, col)
                    .map(|v| fix_scan_ref(v, ctx))
                    .unwrap_or(QueryValue::Null),
                // Arithmetic over plain fields (`n.count * 2`): evaluated at scan
                // time too, where the instance blob is available.
                SelectItem::Expr(_)
                | SelectItem::Attr(Attr::ToString(_) | Attr::ToHex(_))
                | SelectItem::ToString(_)
                    if entry.carry.scan_value(s, col).is_some() =>
                {
                    entry
                        .carry
                        .scan_value(s, col)
                        .map(|v| fix_scan_ref(v, ctx))
                        .unwrap_or(QueryValue::Null)
                }
                SelectItem::Attr(Attr::RefPath { hops, tail, .. }) => {
                    let resolved = walk_refpath(&[s], hops, ctx);
                    match resolved.first() {
                        Some(&d) => {
                            project_tail(tail, d, ctx, &mut note).unwrap_or(QueryValue::Null)
                        }
                        None => QueryValue::Null,
                    }
                }
                // @valueArray rewrites to RefPath{hops:["value"], tail:ObjectAddress} at plan
                // time, but the original pre-rewrite query has Attr::ValueArray here.
                // Walk the same single "value" hop and project the resolved object's address.
                SelectItem::Attr(Attr::ValueArray) => {
                    let resolved = walk_refpath(&[s], &["value".to_string()], ctx);
                    match resolved.first() {
                        Some(&d) => project_tail(&Attr::ObjectAddress, d, ctx, &mut note)
                            .unwrap_or(QueryValue::Null),
                        None => QueryValue::Null,
                    }
                }
                // @referenceArray: the array IS the reference array; return it as ObjRef.
                SelectItem::Attr(Attr::ReferenceArray) => QueryValue::ObjRef {
                    index: s as u64,
                    class: ctx.class_name_of(s).unwrap_or("unknown[]").to_string(),
                    addr: ctx.id_map.to_addr_opt(s),
                },
                SelectItem::Attr(Attr::ObjectId) => QueryValue::Int(s as i64),
                SelectItem::Attr(Attr::ObjectAddress) => {
                    QueryValue::Int(ctx.id_map.to_addr(s) as i64)
                }
                SelectItem::Attr(Attr::UsedHeapSize) => {
                    QueryValue::Int(ctx.shallow.get(s as usize).copied().unwrap_or(0) as i64)
                }
                SelectItem::Attr(Attr::RetainedHeapSize) => {
                    QueryValue::Int(ctx.retained.get(s as usize).copied().unwrap_or(0) as i64)
                }
                SelectItem::Attr(Attr::DominatorOf(_)) => ctx
                    .dominator_of(s)
                    .map(|d| QueryValue::Int(d as i64))
                    .unwrap_or(QueryValue::Null),
                SelectItem::Attr(Attr::DominatorClass) => {
                    let dom = ctx.idom.get(s as usize).copied().unwrap_or(u32::MAX);
                    if dom == u32::MAX {
                        QueryValue::Null
                    } else {
                        let ci =
                            ctx.class_idx.get(dom as usize).copied().unwrap_or(u32::MAX) as usize;
                        ctx.class_names
                            .get(ci)
                            .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                            .unwrap_or(QueryValue::Null)
                    }
                }
                SelectItem::Attr(Attr::Superclass) => {
                    let ci = ctx.class_idx.get(s as usize).copied().unwrap_or(u32::MAX) as usize;
                    let super_row = ctx.class_super_idx.get(ci).copied().unwrap_or(u32::MAX);
                    if super_row == u32::MAX {
                        QueryValue::Null
                    } else {
                        ctx.class_names
                            .get(super_row as usize)
                            .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                            .unwrap_or(QueryValue::Null)
                    }
                }
                SelectItem::Attr(Attr::CollectionSize) => {
                    let size = crate::pass2::coll_size_of(ctx.coll_sizes, s).unwrap_or(u32::MAX);
                    if size == u32::MAX {
                        QueryValue::Null
                    } else {
                        QueryValue::Int(size as i64)
                    }
                }
                SelectItem::Attr(Attr::FillRatio) => compute_fill_ratio(s, ctx)
                    .map(QueryValue::Float)
                    .unwrap_or(QueryValue::Null),
                SelectItem::Attr(Attr::DominatorDepth) => ctx.dominator_depth_value(s),
                SelectItem::Attr(Attr::ClassOf) | SelectItem::Attr(Attr::DisplayName) => {
                    match ctx.class_name_of(s) {
                        Some(name) => QueryValue::Str(name.to_string()),
                        None => QueryValue::Null,
                    }
                }
                SelectItem::Attr(Attr::GcRootInfo) | SelectItem::Attr(Attr::GcRoots) => {
                    match ctx.gc_root_tag(s) {
                        Some(tag) => QueryValue::Str(root_tag_name(tag).into_owned()),
                        None => QueryValue::Null,
                    }
                }
                SelectItem::Attr(Attr::IsGcRoot) => QueryValue::Bool(ctx.gc_root_tag(s).is_some()),
                // toString(s) next to a reference path: same lookup as the
                // toString-only route (it used to fall to `_ => Null`).
                SelectItem::ToString(_) | SelectItem::Attr(Attr::ToString(_)) => ctx
                    .string_value(s)
                    .map(|v| QueryValue::Str(v.to_string()))
                    .unwrap_or(QueryValue::Null),
                // `h.data[1]` next to a reference path: the base array is walked from the
                // seed and read from the dump.
                SelectItem::Attr(a @ (Attr::ArrayIndex { .. } | Attr::ArraySlice { .. })) => {
                    let ret = ctx.retained.get(s as usize).copied().unwrap_or(0);
                    eval_late_expr_multi(&Expr::Attr(a.clone()), s, ret, ctx, &like_regexes)
                }
                SelectItem::Attr(Attr::ToHex(inner)) => {
                    let ret = ctx.retained.get(s as usize).copied().unwrap_or(0);
                    match eval_late_expr_multi(inner, s, ret, ctx, &like_regexes) {
                        QueryValue::Int(n) => QueryValue::Str(format!("0x{:x}", n as u64)),
                        _ => QueryValue::Null,
                    }
                }
                SelectItem::Expr(e) => {
                    let ret = ctx.retained.get(s as usize).copied().unwrap_or(0);
                    eval_late_expr_multi(e, s, ret, ctx, &like_regexes)
                }
                SelectItem::Star => QueryValue::ObjRef {
                    index: s as u64,
                    class: ctx.class_name_of(s).unwrap_or("?").to_string(),
                    addr: ctx.id_map.to_addr_opt(s),
                },
                // jsonify(x) is expanded after the scan by
                // `jsonify::expand_results`; the late window emits the same
                // self-describing placeholder the scan-time executor does, so a
                // carry-mode query mixing jsonify with toString()/GROUP BY still
                // hands the post-pass an index to work from.
                SelectItem::Jsonify { .. } => QueryValue::Str(crate::query::jsonify::pending_cell(
                    s as usize,
                    ctx.class_name_of(s).unwrap_or("?"),
                    ctx.id_map.to_addr_opt(s),
                )),
                _ => QueryValue::Null,
            })
            .collect();
        rows.push(row);
    }

    let mut truncated = entry.carry.truncated() || ctx.refwalk_truncated;
    let mut columns = columns;
    append_join_keys(
        q,
        entry,
        &mut columns,
        &mut rows,
        &kept,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    apply_windows_late(
        q,
        &columns,
        &mut rows,
        &kept,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    sort_late_rows(
        q,
        &columns,
        &mut rows,
        &kept,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    if let Some(limit) = stage_limit(q) {
        if rows.len() as u64 > limit {
            rows.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }
    // OFFSET is applied by collapse_union_results after stage_limit over-collects.

    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns,
        row_count: rows.len() as u64,
        rows,
        truncated,
        error: None,
        note,
        viz: None,
        elapsed_ms: None,
    }
}

/// Resolve toString(s) values for each carried dense index. For every String
/// instance carried from the scan, look up its decoded text in `ctx.string_values`,
/// apply any WHERE `toString(s)` predicates, and project result rows with all
/// toString(s) columns filled in. Non-toString SELECT columns (like `*`,
/// `@objectId`, etc.) are projected as far as possible from the dense index.
fn string_values_rows(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    // Compile LIKE regexes once for the query — reuse the shared helper so that
    // patterns are anchored `^(?:...)$` and validated at plan time. On a bad
    // pattern (cannot happen for a planned query), the empty map causes LIKE to
    // never match, which is the correct "no compiled regex → no match" semantics.
    let like_regexes = crate::query::execute::compile_like_regexes(q).unwrap_or_default();

    // Aggregates / GROUP BY next to decoded text run on the general late
    // aggregator: it evaluates every argument, FILTER and key per object
    // (plain fields from the scan-captured slots, toString from the string
    // table) and applies HAVING / ORDER BY / windows / LIMIT.
    if q.select
        .iter()
        .any(|it| matches!(it, SelectItem::Aggregate { .. }))
    {
        let mut r = if q.group_by.is_empty() {
            join_retained(entry, q, ctx)
        } else {
            join_retained_group_by(entry, q, ctx)
        };
        if ctx.string_values_truncated {
            r.truncated = true;
        }
        return r;
    }

    let seeds: Vec<u32> = entry.carry.indices();

    // Apply all deferred WHERE predicates in the late window. The scan skipped
    // any WHERE conjunct containing @retainedHeapSize, toString(s), or a RefPath
    // attr. Here we have the full LateCtx so we evaluate the complete predicate
    // via `deferred_where_passes` (which uses `eval_late_pred_multi`). This
    // correctly handles OR predicates mixing toString with retained/other attrs.
    let has_deferred = q.where_.as_ref().is_some_and(|p| {
        has_to_string_pred(p)
            || crate::query::plan::pred_uses_retained(p)
            || crate::query::plan::pred_uses_refpath(p)
    });
    let kept: Vec<u32> = if has_deferred {
        seeds
            .iter()
            .copied()
            .filter(|&s| {
                let ret = *ctx.retained.get(s as usize).unwrap_or(&0);
                deferred_where_passes(q, s, ret, ctx, &like_regexes)
            })
            .collect()
    } else {
        seeds
    };

    let columns: Vec<QueryColumn> = crate::query::execute::query_columns(q);

    let out_rows: Vec<Vec<QueryValue>> = kept
        .iter()
        .map(|&idx| {
            q.select
                .iter()
                .enumerate()
                .map(|(col, it)| match (it, entry.carry.scan_value(idx, col)) {
                    (
                        SelectItem::Attr(Attr::Field(_) | Attr::ToString(_) | Attr::ToHex(_))
                        | SelectItem::Expr(_)
                        | SelectItem::ToString(_),
                        Some(v),
                    ) => fix_scan_ref(v, ctx),
                    _ => project_string_row_item(it, idx, ctx, &like_regexes),
                })
                .collect()
        })
        .collect();

    let mut truncated = entry.carry.truncated() || ctx.string_values_truncated;
    let mut out_rows = out_rows;

    let mut columns = columns;
    append_join_keys(
        q,
        entry,
        &mut columns,
        &mut out_rows,
        &kept,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    apply_windows_late(
        q,
        &columns,
        &mut out_rows,
        &kept,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    sort_late_rows(
        q,
        &columns,
        &mut out_rows,
        &kept,
        &entry.carry,
        ctx,
        &like_regexes,
    );

    if let Some(limit) = stage_limit(q) {
        if out_rows.len() as u64 > limit {
            out_rows.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }
    // OFFSET is applied by collapse_union_results after stage_limit over-collects.

    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns,
        row_count: out_rows.len() as u64,
        rows: out_rows,
        truncated,
        error: None,
        note: None,
        viz: None,
        elapsed_ms: None,
    }
}

// ── Late-phase arithmetic helpers ────────────────────────────────────────────

/// Walk an Expr tree and return `true` if ANY `Attr` leaf satisfies `pred`.
/// Used to detect whether a Compare arm involves a specific late attr.
fn expr_has_attr(e: &Expr, pred: &impl Fn(&Attr) -> bool) -> bool {
    match e {
        Expr::Attr(a) => pred(a),
        Expr::Lit(_) => false,
        Expr::Binary { lhs, rhs, .. } => expr_has_attr(lhs, pred) || expr_has_attr(rhs, pred),
        Expr::Unary { arg, .. } => expr_has_attr(arg, pred),
        Expr::Method { receiver, args, .. } =>
        // D2 fills this
        {
            expr_has_attr(receiver, pred) || args.iter().any(|a| expr_has_attr(a, pred))
        }
        Expr::Aggregate { .. } => false,
        Expr::Case { branches, else_ } => {
            let pred: &dyn Fn(&Attr) -> bool = pred;
            branches.iter().any(|(cond, then_e)| {
                pred_has_attr_dyn(cond, pred) || expr_has_attr_dyn(then_e, pred)
            }) || else_.as_ref().is_some_and(|e| expr_has_attr_dyn(e, pred))
        }
        Expr::Coalesce(args) => args.iter().any(|a| expr_has_attr(a, pred)),
        Expr::NullIf { lhs, rhs } => expr_has_attr(lhs, pred) || expr_has_attr(rhs, pred),
        Expr::Cast { expr, .. } => expr_has_attr(expr, pred),
    }
}
fn expr_has_attr_dyn(e: &Expr, pred: &dyn Fn(&Attr) -> bool) -> bool {
    match e {
        Expr::Attr(a) => pred(a),
        Expr::Lit(_) => false,
        Expr::Binary { lhs, rhs, .. } => {
            expr_has_attr_dyn(lhs, pred) || expr_has_attr_dyn(rhs, pred)
        }
        Expr::Unary { arg, .. } => expr_has_attr_dyn(arg, pred),
        Expr::Method { receiver, args, .. } => {
            expr_has_attr_dyn(receiver, pred) || args.iter().any(|a| expr_has_attr_dyn(a, pred))
        }
        Expr::Aggregate { .. } => false,
        Expr::Case { branches, else_ } => {
            branches.iter().any(|(cond, then_e)| {
                pred_has_attr_dyn(cond, pred) || expr_has_attr_dyn(then_e, pred)
            }) || else_.as_ref().is_some_and(|e| expr_has_attr_dyn(e, pred))
        }
        Expr::Coalesce(args) => args.iter().any(|a| expr_has_attr_dyn(a, pred)),
        Expr::NullIf { lhs, rhs } => expr_has_attr_dyn(lhs, pred) || expr_has_attr_dyn(rhs, pred),
        Expr::Cast { expr, .. } => expr_has_attr_dyn(expr, pred),
    }
}
fn pred_has_attr_dyn(p: &Predicate, pred: &dyn Fn(&Attr) -> bool) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_has_attr_dyn(a, pred) || pred_has_attr_dyn(b, pred)
        }
        Predicate::Not(a) => pred_has_attr_dyn(a, pred),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_has_attr_dyn(lhs, pred) || expr_has_attr_dyn(rhs, pred)
        }
        Predicate::InstanceOf(_) | Predicate::InSubquery { .. } | Predicate::Exists { .. } => false,
        Predicate::Bool(b) => *b,
    }
}
/// Evaluate an expression in the late window where multiple late attrs are live:
/// @objectId, @retainedHeapSize, @usedHeapSize, @objectAddress, classof/displayName.
/// Blob-dependent field attrs (instance scalars, ref paths) remain Null.
fn eval_late_expr_multi(
    e: &Expr,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> QueryValue {
    use crate::query::ast::Attr;
    match e {
        Expr::Attr(a) => match a {
            Attr::ObjectId => QueryValue::Int(idx as i64),
            Attr::RetainedHeapSize => QueryValue::Int(ret as i64),
            Attr::UsedHeapSize => {
                QueryValue::Int(ctx.shallow.get(idx as usize).copied().unwrap_or(0) as i64)
            }
            Attr::ObjectAddress => QueryValue::Int(ctx.id_map.to_addr(idx) as i64),
            Attr::ClassOf | Attr::DisplayName => match ctx.class_name_of(idx) {
                Some(name) => QueryValue::Str(name.to_string()),
                None => QueryValue::Null,
            },
            Attr::GcRoots | Attr::GcRootInfo => match ctx.gc_root_tag(idx) {
                Some(tag) => QueryValue::Str(root_tag_name(tag).into_owned()),
                None => QueryValue::Null,
            },
            Attr::IsGcRoot => QueryValue::Bool(ctx.gc_root_tag(idx).is_some()),
            Attr::ToHex(inner) => {
                let inner_expr: &Expr = inner;
                match eval_late_expr_multi(inner_expr, idx, ret, ctx, like_regexes) {
                    QueryValue::Int(n) => QueryValue::Str(format!("0x{:x}", n as u64)),
                    _ => QueryValue::Null,
                }
            }
            // toString(s) is available in the late window via ctx.string_values.
            // This lets eval_late_pred_multi act as a unified WHERE evaluator that
            // correctly handles OR predicates mixing toString, retained, and other
            // late attrs (e.g. `toString(s) LIKE '%foo%' OR @retainedHeapSize > 1000`).
            Attr::ToString(_) => match ctx.string_value(idx) {
                Some(s) => QueryValue::Str(s.to_string()),
                // A non-String object: MAT's `<class> @ 0x<addr>` display, as at scan time.
                None => match ctx.class_name_of(idx) {
                    Some(c) if c != "java.lang.String" => {
                        QueryValue::Str(format!("{c} @ 0x{:x}", ctx.id_map.to_addr(idx)))
                    }
                    _ => QueryValue::Null,
                },
            },
            // RefPath: walk hops from `idx` and project the tail. This lets
            // eval_late_pred_multi correctly handle WHERE predicates that mix
            // multiple distinct RefPath comparisons (each resolved independently).
            Attr::RefPath { hops, tail, .. } => {
                let resolved = walk_refpath(&[idx], hops, ctx);
                match resolved.first() {
                    Some(&d) => {
                        let mut _note: Option<String> = None;
                        project_tail(tail, d, ctx, &mut _note).unwrap_or(QueryValue::Null)
                    }
                    None => QueryValue::Null,
                }
            }
            // @valueArray rewrites to RefPath{hops:["value"], tail:ObjectAddress} at plan time;
            // the original pre-rewrite query has Attr::ValueArray here in the late window.
            Attr::ValueArray => {
                let resolved = walk_refpath(&[idx], &["value".to_string()], ctx);
                match resolved.first() {
                    Some(&d) => {
                        let mut _note: Option<String> = None;
                        project_tail(&Attr::ObjectAddress, d, ctx, &mut _note)
                            .unwrap_or(QueryValue::Null)
                    }
                    None => QueryValue::Null,
                }
            }
            // dominatorof(x): return the immediate dominator as a dense-index Int.
            // Returns Null for GC-root objects (idom == u32::MAX, no dominator).
            // Users can wrap it: classof(dominatorof(x)) uses eval_late_expr_multi
            // recursively through SelectItem::Expr or a method call.
            Attr::DominatorOf(_) => ctx
                .dominator_of(idx)
                .map(|d| QueryValue::Int(d as i64))
                .unwrap_or(QueryValue::Null),
            // @dominatorClass: pretty class name of the immediate dominator.
            // Returns Null for GC-root objects (idom == u32::MAX).
            Attr::DominatorClass => {
                let dom = ctx.idom.get(idx as usize).copied().unwrap_or(u32::MAX);
                if dom == u32::MAX {
                    QueryValue::Null
                } else {
                    let ci = ctx.class_idx.get(dom as usize).copied().unwrap_or(u32::MAX) as usize;
                    ctx.class_names
                        .get(ci)
                        .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                        .unwrap_or(QueryValue::Null)
                }
            }
            // @dominatorDepth: distance in dominator hops from the GC roots; 0
            // for GC-root/directly-rooted objects (consistent with dominatorof).
            Attr::DominatorDepth => ctx.dominator_depth_value(idx),
            // @category: classification category of this object's class.
            Attr::Category => {
                let ci = ctx.class_idx.get(idx as usize).copied().unwrap_or(u32::MAX) as usize;
                ctx.class_categories
                    .get(ci)
                    .map(|s| QueryValue::Str(s.clone()))
                    .unwrap_or(QueryValue::Null)
            }
            // @superclass: pretty class name of this object's class's immediate superclass.
            // Returns Null for java.lang.Object (no superclass).
            Attr::Superclass => {
                let ci = ctx.class_idx.get(idx as usize).copied().unwrap_or(u32::MAX) as usize;
                let super_row = ctx.class_super_idx.get(ci).copied().unwrap_or(u32::MAX);
                if super_row == u32::MAX {
                    QueryValue::Null
                } else {
                    ctx.class_names
                        .get(super_row as usize)
                        .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                        .unwrap_or(QueryValue::Null)
                }
            }
            Attr::CollectionSize => {
                let size = crate::pass2::coll_size_of(ctx.coll_sizes, idx).unwrap_or(u32::MAX);
                if size == u32::MAX {
                    QueryValue::Null
                } else {
                    QueryValue::Int(size as i64)
                }
            }
            Attr::FillRatio => compute_fill_ratio(idx, ctx)
                .map(QueryValue::Float)
                .unwrap_or(QueryValue::Null),
            // @inbounds as a scalar: count of inbound references from the CSR.
            // Returns Null when the inbound index was not built for this query.
            Attr::Inbounds => {
                let i = idx as usize;
                if i + 1 < ctx.in_off.len() {
                    let count = ctx.in_off[i + 1] - ctx.in_off[i];
                    QueryValue::Int(count as i64)
                } else {
                    QueryValue::Null
                }
            }
            // @outbounds as a scalar: count of outgoing references from the retained-edge store.
            Attr::Outbounds => match ctx.retained_edges {
                Some(re) => QueryValue::Int(re.targets_of(idx).len() as i64),
                None => QueryValue::Null,
            },
            // @referenceArray on an object-array: return the array itself as an ObjRef.
            // The plan rejects @referenceArray on non-array instance classes, so here
            // we can unconditionally project the current object as the reference array.
            Attr::ReferenceArray => QueryValue::ObjRef {
                index: idx as u64,
                class: ctx.class_name_of(idx).unwrap_or("unknown[]").to_string(),
                addr: ctx.id_map.to_addr_opt(idx),
            },
            // ArrayIndex/ArraySlice: read one element (or a slice) from the
            // dump file at the object's byte offset. Requires `ctx.dump_path`
            // and `ctx.offsets` to be set (REPL/MCP path via `ReplCache`).
            // Returns Null when offsets are unavailable — consistent with the
            // SELECT projection in `array_index_rows`. This enables WHERE
            // filtering against array-valued attributes in the late phase.
            // OQL-65: also handle @length here so expressions like `@length + 1`
            // work in array_index_rows (which routes SelectItem::Expr through
            // eval_late_expr_multi). Read the element count from the array header.
            #[cfg(feature = "native")]
            Attr::Length => {
                if let (Some(path), Some(&offset)) = (
                    ctx.dump_path.as_deref(),
                    ctx.offsets.get(idx as usize).filter(|&&o| o != 0),
                ) {
                    match read_array_for_ctx(path, offset, ctx.id_size, 0, 0) {
                        Some(arr) => QueryValue::Int(arr.count as i64),
                        None => QueryValue::Null,
                    }
                } else {
                    QueryValue::Null
                }
            }
            #[cfg(feature = "native")]
            Attr::ArrayIndex { base, index } => {
                if ctx.dump_path.is_none() || ctx.offsets.is_empty() {
                    return QueryValue::Null;
                }
                let alias = ""; // alias-stripping in resolve_base_dense uses this
                let ret_val = *ctx.retained.get(idx as usize).unwrap_or(&0);
                let base_dense = resolve_base_dense(base, alias, idx, ret_val, ctx, like_regexes);
                let Some(offset) = ctx
                    .offsets
                    .get(base_dense as usize)
                    .copied()
                    .filter(|&o| o != 0)
                else {
                    return QueryValue::Null;
                };
                let idx_val = eval_late_expr_multi(index, idx, ret_val, ctx, like_regexes);
                let skip = match &idx_val {
                    QueryValue::Int(n) if *n >= 0 => *n as u64,
                    _ => return QueryValue::Null,
                };
                let path = ctx.dump_path.as_deref().unwrap();
                match read_array_for_ctx(path, offset, ctx.id_size, skip, 1) {
                    Some(arr) => arr
                        .values
                        .into_iter()
                        .next()
                        .map(|fv| field_value_to_query_value(fv, ctx))
                        .unwrap_or(QueryValue::Null),
                    None => QueryValue::Null,
                }
            }
            #[cfg(feature = "native")]
            Attr::ArraySlice { base, start, end } => {
                if ctx.dump_path.is_none() || ctx.offsets.is_empty() {
                    return QueryValue::Null;
                }
                let alias = "";
                let ret_val = *ctx.retained.get(idx as usize).unwrap_or(&0);
                let base_dense = resolve_base_dense(base, alias, idx, ret_val, ctx, like_regexes);
                let Some(offset) = ctx
                    .offsets
                    .get(base_dense as usize)
                    .copied()
                    .filter(|&o| o != 0)
                else {
                    return QueryValue::Null;
                };
                let skip = start
                    .as_deref()
                    .map(
                        |e| match eval_late_expr_multi(e, idx, ret_val, ctx, like_regexes) {
                            QueryValue::Int(n) if n >= 0 => n as u64,
                            _ => 0,
                        },
                    )
                    .unwrap_or(0);
                let cap = match (start.as_deref(), end.as_deref()) {
                    (_, Some(e)) => {
                        let end_val = match eval_late_expr_multi(e, idx, ret_val, ctx, like_regexes)
                        {
                            QueryValue::Int(n) if n >= 0 => n as u64,
                            _ => return QueryValue::Null,
                        };
                        (end_val.saturating_sub(skip)) as usize
                    }
                    _ => crate::objread::MAX_ARRAY_ELEMENTS,
                };
                let path = ctx.dump_path.as_deref().unwrap();
                match read_array_for_ctx(path, offset, ctx.id_size, skip, cap) {
                    Some(arr) => {
                        let values: Vec<serde_json::Value> = arr
                            .values
                            .iter()
                            .map(|fv| field_value_to_json(fv, ctx))
                            .collect();
                        QueryValue::Str(serde_json::to_string(&values).unwrap_or_default())
                    }
                    None => QueryValue::Null,
                }
            }
            _ => QueryValue::Null,
        },
        Expr::Lit(v) => value_to_qv(v),
        Expr::Binary { op, lhs, rhs } => arith(
            &eval_late_expr_multi(lhs, idx, ret, ctx, like_regexes),
            *op,
            &eval_late_expr_multi(rhs, idx, ret, ctx, like_regexes),
        ),
        Expr::Unary { op, arg } => {
            unary(*op, &eval_late_expr_multi(arg, idx, ret, ctx, like_regexes))
        }
        Expr::Case { branches, else_ } => {
            for (cond, then_expr) in branches {
                if eval_late_pred_multi(cond, idx, ret, ctx, like_regexes) {
                    return eval_late_expr_multi(then_expr, idx, ret, ctx, like_regexes);
                }
            }
            match else_ {
                Some(e) => eval_late_expr_multi(e, idx, ret, ctx, like_regexes),
                None => QueryValue::Null,
            }
        }
        Expr::Coalesce(args) => {
            for arg in args {
                let v = eval_late_expr_multi(arg, idx, ret, ctx, like_regexes);
                if !matches!(v, QueryValue::Null) {
                    return v;
                }
            }
            QueryValue::Null
        }
        Expr::NullIf { lhs, rhs } => {
            let lv = eval_late_expr_multi(lhs, idx, ret, ctx, like_regexes);
            let rv = eval_late_expr_multi(rhs, idx, ret, ctx, like_regexes);
            if crate::query::execute::qv_value_eq_pub(&lv, &rv) {
                QueryValue::Null
            } else {
                lv
            }
        }
        Expr::Cast { expr, target } => {
            let value = eval_late_expr_multi(expr, idx, ret, ctx, like_regexes);
            crate::query::execute::cast_query_value(value, *target)
        }
        Expr::Aggregate { .. } => QueryValue::Null,
        Expr::Method {
            receiver,
            name,
            args,
        } => {
            // String methods in late expressions (e.g. s.toString(), s.length()).
            // Evaluate the receiver in the late context first.
            let recv_val = eval_late_expr_multi(receiver, idx, ret, ctx, like_regexes);
            eval_late_string_method(&recv_val, name, args, idx, ret, ctx, like_regexes)
        }
    }
}

/// Evaluate a string method call in the late phase.
/// Handles toString(), length(), lower(), upper(), trim(), strlen(), substr(), concat(), replace().
fn eval_late_string_method(
    recv: &QueryValue,
    name: &str,
    args: &[Expr],
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> QueryValue {
    match name {
        // toString() on a String object: return the decoded string value.
        // Attr::ToString dispatches through string_value; Expr::Method routes here.
        "toString" => match recv {
            // S-06: any Str value is already a decoded string — return it directly.
            // The old heuristic `!s.contains('@')` incorrectly re-looked-up strings
            // containing '@' (e.g. Object.toString() output like "Foo@7ef88735").
            QueryValue::Str(_) => recv.clone(),
            // ObjRef or other: look up in the late string table.
            _ => ctx
                .string_value(idx)
                .map(|s| QueryValue::Str(s.to_string()))
                .unwrap_or(QueryValue::Null),
        },
        // length() on a String: character count of the decoded text.
        "length" => match recv {
            QueryValue::Str(s) => QueryValue::Int(s.chars().count() as i64),
            _ => match ctx.string_value(idx) {
                Some(s) => QueryValue::Int(s.chars().count() as i64),
                None => QueryValue::Null,
            },
        },
        "lower" => match recv {
            QueryValue::Str(s) => QueryValue::Str(s.to_lowercase()),
            _ => QueryValue::Null,
        },
        "upper" => match recv {
            QueryValue::Str(s) => QueryValue::Str(s.to_uppercase()),
            _ => QueryValue::Null,
        },
        "trim" => match recv {
            QueryValue::Str(s) => QueryValue::Str(s.trim().to_string()),
            _ => QueryValue::Null,
        },
        "ltrim" => match recv {
            QueryValue::Str(s) => QueryValue::Str(s.trim_start().to_string()),
            _ => QueryValue::Null,
        },
        "rtrim" => match recv {
            QueryValue::Str(s) => QueryValue::Str(s.trim_end().to_string()),
            _ => QueryValue::Null,
        },
        "strlen" => match recv {
            QueryValue::Str(s) => QueryValue::Int(s.chars().count() as i64),
            _ => QueryValue::Null,
        },
        "substr" => {
            if let QueryValue::Str(s) = recv {
                let start_val = args
                    .first()
                    .map(|a| eval_late_expr_multi(a, idx, ret, ctx, like_regexes));
                let len_val = args
                    .get(1)
                    .map(|a| eval_late_expr_multi(a, idx, ret, ctx, like_regexes));
                let start_char = match start_val {
                    // Keep late-phase semantics aligned with scan/runtime paths:
                    // SQL SUBSTR is 1-based, so start<=1 maps to first char.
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
                let result: String = match len_val {
                    Some(QueryValue::Int(n)) if n >= 0 => {
                        let end = (start_char + n as usize).min(chars.len());
                        chars[start_char..end].iter().collect()
                    }
                    None => chars[start_char..].iter().collect(),
                    _ => return QueryValue::Null,
                };
                QueryValue::Str(result)
            } else {
                QueryValue::Null
            }
        }
        "concat" => {
            let mut result = match recv {
                QueryValue::Str(s) => s.clone(),
                QueryValue::Int(i) => i.to_string(),
                QueryValue::Float(f) => f.to_string(),
                QueryValue::Bool(b) => b.to_string(),
                QueryValue::Null => String::new(),
                _ => return QueryValue::Null,
            };
            for a in args {
                match eval_late_expr_multi(a, idx, ret, ctx, like_regexes) {
                    QueryValue::Str(s) => result.push_str(&s),
                    QueryValue::Int(i) => result.push_str(&i.to_string()),
                    QueryValue::Float(f) => result.push_str(&f.to_string()),
                    QueryValue::Bool(b) => result.push_str(&b.to_string()),
                    QueryValue::Null => {}
                    _ => {}
                }
            }
            QueryValue::Str(result)
        }
        // B7: `replace()` was implemented in the HAVING/array evaluators
        // (execute.rs) but missing here, so `SELECT replace(toString(s), ...)`
        // returned Null for every row on the scan path.
        "replace" => {
            if let QueryValue::Str(s) = recv {
                let from_val = args
                    .first()
                    .map(|a| eval_late_expr_multi(a, idx, ret, ctx, like_regexes));
                let to_val = args
                    .get(1)
                    .map(|a| eval_late_expr_multi(a, idx, ret, ctx, like_regexes));
                match (from_val, to_val) {
                    (Some(QueryValue::Str(from)), Some(QueryValue::Str(to))) => {
                        QueryValue::Str(s.replace(from.as_str(), &to))
                    }
                    _ => QueryValue::Null,
                }
            } else {
                QueryValue::Null
            }
        }
        // `i.name.contains("l")`, `startsWith`, `endsWith`, `equals` over a String's text.
        "contains" | "startsWith" | "endsWith" | "startswith" | "endswith" | "equals" => {
            let arg = args
                .first()
                .map(|a| eval_late_expr_multi(a, idx, ret, ctx, like_regexes));
            match (recv, arg) {
                (QueryValue::Str(hay), Some(QueryValue::Str(pat))) => {
                    QueryValue::Bool(match name {
                        "contains" => hay.contains(pat.as_str()),
                        "startsWith" | "startswith" => hay.starts_with(pat.as_str()),
                        "endsWith" | "endswith" => hay.ends_with(pat.as_str()),
                        _ => *hay == pat,
                    })
                }
                _ => QueryValue::Null,
            }
        }
        "get" => {
            // get(n): read the n-th element from the receiver array (--collections mode).
            #[cfg(feature = "native")]
            {
                let n_val = args
                    .first()
                    .map(|a| eval_late_expr_multi(a, idx, ret, ctx, like_regexes));
                let skip = match n_val {
                    Some(QueryValue::Int(n)) if n >= 0 => n as u64,
                    _ => return QueryValue::Null,
                };
                let path = match ctx.dump_path.as_deref() {
                    Some(p) => p,
                    None => return QueryValue::Null,
                };
                let offset = match ctx.offsets.get(idx as usize).copied().filter(|&o| o != 0) {
                    Some(o) => o,
                    None => return QueryValue::Null,
                };
                match read_array_for_ctx(path, offset, ctx.id_size, skip, 1) {
                    Some(arr) => arr
                        .values
                        .into_iter()
                        .next()
                        .map(|fv| field_value_to_query_value(fv, ctx))
                        .unwrap_or(QueryValue::Null),
                    None => QueryValue::Null,
                }
            }
            #[cfg(not(feature = "native"))]
            QueryValue::Null
        }
        _ => QueryValue::Null,
    }
}

fn eval_late_pred_multi(
    p: &Predicate,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> bool {
    eval_late_pred_impl(p, idx, ret, ctx, like_regexes, false)
}

/// Variant for carry-mode late re-filter: treats `@length` predicates as `true`
/// when `ctx.offsets` is empty. Objects in the carry already passed the
/// scan-time WHERE (which correctly evaluated `@length`), so re-evaluating
/// `@length` in the late phase would return Null and drop every row.
fn eval_late_pred_carry(
    p: &Predicate,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> bool {
    eval_late_pred_impl(p, idx, ret, ctx, like_regexes, true)
}

/// A predicate made only of `IN (SELECT ..)` / `EXISTS (..)` terms (and AND / OR / NOT
/// over them): the scan evaluates these, the late window cannot.
fn pred_is_subquery_only(p: &Predicate) -> bool {
    match p {
        Predicate::InSubquery { .. } | Predicate::Exists { .. } => true,
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_is_subquery_only(a) && pred_is_subquery_only(b)
        }
        Predicate::Not(a) => pred_is_subquery_only(a),
        _ => false,
    }
}

/// A predicate made only of comparisons the scan already applied (plain instance
/// fields, `@objectId` ..., see the Compare arm of `eval_late_pred_tri`), constant
/// comparisons next to them, and subquery terms, joined by AND / OR / NOT, with at
/// least one scan-applied leaf (a purely constant term is not "applied by the scan":
/// it is evaluated here, correctly).
fn pred_is_scan_applied_only(p: &Predicate) -> bool {
    // Some(true): all leaves are scan-applied or constant and one is scan-applied;
    // Some(false): all leaves are constant; None: a late leaf is present.
    fn walk(p: &Predicate) -> Option<bool> {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                let (l, r) = (walk(a)?, walk(b)?);
                Some(l || r)
            }
            Predicate::Not(a) => walk(a),
            Predicate::InSubquery { .. } | Predicate::Exists { .. } => Some(true),
            Predicate::Compare { .. } => {
                if pred_has_attr_dyn(p, &|a| {
                    !matches!(
                        a,
                        Attr::Field(_) | Attr::ObjectId | Attr::ObjectAddress | Attr::UsedHeapSize
                    )
                }) {
                    None
                } else {
                    Some(pred_has_attr_dyn(p, &|_| true))
                }
            }
            _ => None,
        }
    }
    walk(p) == Some(true)
}

fn eval_late_pred_impl(
    p: &Predicate,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
    carry: bool,
) -> bool {
    eval_late_pred_tri(p, idx, ret, ctx, like_regexes, carry) == Some(true)
}

/// Three-valued (SQL) evaluation: a comparison with a NULL operand is UNKNOWN
/// (`None`), and `NOT UNKNOWN` stays UNKNOWN, so `NOT (path = x)` does not keep
/// rows whose path is null. A WHERE keeps a row only when the result is TRUE.
fn eval_late_pred_tri(
    p: &Predicate,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
    carry: bool,
) -> Option<bool> {
    match p {
        Predicate::And(a, b) => {
            let l = eval_late_pred_tri(a, idx, ret, ctx, like_regexes, carry);
            if l == Some(false) {
                return Some(false);
            }
            let r = eval_late_pred_tri(b, idx, ret, ctx, like_regexes, carry);
            match (l, r) {
                (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }
        }
        Predicate::Or(a, b) => {
            let l = eval_late_pred_tri(a, idx, ret, ctx, like_regexes, carry);
            if l == Some(true) {
                return Some(true);
            }
            let r = eval_late_pred_tri(b, idx, ret, ctx, like_regexes, carry);
            match (l, r) {
                (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            }
        }
        // `NOT (x IN (SELECT ..))` / `NOT EXISTS (..)`: the scan already applied the
        // subquery term and the late window passes it through as TRUE; negating that
        // pass-through would drop every row.
        Predicate::Not(a) if pred_is_subquery_only(a) => Some(true),
        // `NOT (i.qty < 5)` over plain fields only: the scan applied the whole term and
        // the Compare arm below passes each leaf through as TRUE, so negating it would
        // drop every row (a `toString(..)` in the SELECT list puts the query here).
        Predicate::Not(a) if pred_is_scan_applied_only(a) => Some(true),
        Predicate::Not(a) => eval_late_pred_tri(a, idx, ret, ctx, like_regexes, carry).map(|v| !v),
        Predicate::Compare { lhs, op, rhs } => {
            // In carry mode, `@length` comparisons were already applied at scan
            // time. The late phase has no array offsets for carry paths, so
            // eval_late_expr_multi returns Null for @length, which would
            // incorrectly drop every row. Return true (already-filtered pass).
            if carry
                && ctx.offsets.is_empty()
                && (crate::query::plan::expr_uses_length(lhs)
                    || crate::query::plan::expr_uses_length(rhs))
            {
                return Some(true);
            }
            // A comparison on plain instance fields (`h.route IS NOT NULL`,
            // `s.coder = 1`) was already applied at scan time, where the field
            // blob is available; the late window has no blob and would see Null
            // (dropping every row). Pass such comparisons through.
            if pred_has_attr_dyn(p, &|a| matches!(a, Attr::Field(_)))
                && !pred_has_attr_dyn(p, &|a| {
                    !matches!(
                        a,
                        Attr::Field(_) | Attr::ObjectId | Attr::ObjectAddress | Attr::UsedHeapSize
                    )
                })
            {
                return Some(true);
            }
            let lv = eval_late_expr_multi(lhs, idx, ret, ctx, like_regexes);
            let rv = eval_late_expr_multi(rhs, idx, ret, ctx, like_regexes);
            let null_check = matches!(op, CompareOp::IsNull | CompareOp::IsNotNull);
            if !null_check && (lv == QueryValue::Null || rv == QueryValue::Null) {
                return None;
            }
            Some(cmp_late_qv(&lv, *op, &rv, like_regexes))
        }
        // InstanceOf: honor Java semantics (class and superclasses) using the
        // late context's class table + superclass chain.
        Predicate::InstanceOf(cname) => Some(ctx.is_instance_of_dense(idx, cname)),
        // S-08: InSubquery/Exists cannot be evaluated in the late phase (no
        // subquery re-execution). Separate from `_ => true` for clarity — these
        // are intentional pass-throughs, not missing cases.
        Predicate::InSubquery { .. } | Predicate::Exists { .. } => Some(true),
        Predicate::Bool(b) => Some(*b),
    }
}

/// the RHS is expected to be a `QueryValue::Str` containing the pattern, and
/// `like_regexes` is consulted. Null operands: only `Ne` and `NotLike` are true
/// (type-mismatch behaviour consistent with `cmp_query_value`).
fn cmp_late_qv(
    lv: &QueryValue,
    op: CompareOp,
    rv: &QueryValue,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> bool {
    let like_re: Option<&regex::Regex> = if matches!(op, CompareOp::Like | CompareOp::NotLike) {
        if let QueryValue::Str(pattern) = rv {
            like_regexes.get(pattern.as_str())
        } else {
            None
        }
    } else {
        None
    };
    compare_values(lv, op, rv, like_re)
}

/// True if the predicate tree contains any `Attr::ToString` comparison.
/// Widened: the ToString attr may appear anywhere inside the Compare's lhs or
/// rhs expression (e.g. `toString(s) + 1 = 5` has it buried in a Binary).
fn has_to_string_pred(p: &Predicate) -> bool {
    fn is_tostring(a: &Attr) -> bool {
        matches!(a, Attr::ToString(_))
    }
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            has_to_string_pred(a) || has_to_string_pred(b)
        }
        Predicate::Not(a) => has_to_string_pred(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_has_attr(lhs, &is_tostring) || expr_has_attr(rhs, &is_tostring)
        }
        _ => false,
    }
}

/// Project a single SELECT item for a toString(s) result row.
fn project_string_row_item(
    it: &SelectItem,
    dense: u32,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> QueryValue {
    match it {
        SelectItem::ToString(_) | SelectItem::Attr(Attr::ToString(_)) => ctx
            .string_value(dense)
            .map(|s| QueryValue::Str(s.to_string()))
            .unwrap_or(QueryValue::Null),
        SelectItem::Attr(Attr::ObjectId) => QueryValue::Int(dense as i64),
        SelectItem::Attr(Attr::ObjectAddress) => QueryValue::Int(ctx.id_map.to_addr(dense) as i64),
        SelectItem::Attr(Attr::UsedHeapSize) => {
            QueryValue::Int(ctx.shallow.get(dense as usize).copied().unwrap_or(0) as i64)
        }
        SelectItem::Attr(Attr::RetainedHeapSize) => {
            QueryValue::Int(ctx.retained.get(dense as usize).copied().unwrap_or(0) as i64)
        }
        SelectItem::Attr(Attr::DominatorOf(_)) => ctx
            .dominator_of(dense)
            .map(|d| QueryValue::Int(d as i64))
            .unwrap_or(QueryValue::Null),
        SelectItem::Attr(Attr::DominatorClass) => {
            let dom = ctx.idom.get(dense as usize).copied().unwrap_or(u32::MAX);
            if dom == u32::MAX {
                QueryValue::Null
            } else {
                let ci = ctx.class_idx.get(dom as usize).copied().unwrap_or(u32::MAX) as usize;
                ctx.class_names
                    .get(ci)
                    .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                    .unwrap_or(QueryValue::Null)
            }
        }
        SelectItem::Attr(Attr::DominatorDepth) => ctx.dominator_depth_value(dense),
        SelectItem::Attr(Attr::ClassOf) | SelectItem::Attr(Attr::DisplayName) => {
            match ctx.class_name_of(dense) {
                Some(name) => QueryValue::Str(name.to_string()),
                None => QueryValue::Null,
            }
        }
        SelectItem::Attr(Attr::GcRootInfo) | SelectItem::Attr(Attr::GcRoots) => {
            match ctx.gc_root_tag(dense) {
                Some(tag) => QueryValue::Str(root_tag_name(tag).into_owned()),
                None => QueryValue::Null,
            }
        }
        SelectItem::Attr(Attr::IsGcRoot) => QueryValue::Bool(ctx.gc_root_tag(dense).is_some()),
        SelectItem::Attr(Attr::Category) => {
            let ci = ctx
                .class_idx
                .get(dense as usize)
                .copied()
                .unwrap_or(u32::MAX) as usize;
            ctx.class_categories
                .get(ci)
                .map(|cat| QueryValue::Str(cat.clone()))
                .unwrap_or(QueryValue::Null)
        }
        SelectItem::Attr(Attr::Superclass) => {
            let ci = ctx
                .class_idx
                .get(dense as usize)
                .copied()
                .unwrap_or(u32::MAX) as usize;
            let super_row = ctx.class_super_idx.get(ci).copied().unwrap_or(u32::MAX);
            if super_row == u32::MAX {
                QueryValue::Null
            } else {
                ctx.class_names
                    .get(super_row as usize)
                    .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                    .unwrap_or(QueryValue::Null)
            }
        }
        SelectItem::Attr(Attr::CollectionSize) => {
            let size = crate::pass2::coll_size_of(ctx.coll_sizes, dense).unwrap_or(u32::MAX);
            if size == u32::MAX {
                QueryValue::Null
            } else {
                QueryValue::Int(size as i64)
            }
        }
        SelectItem::Attr(Attr::FillRatio) => compute_fill_ratio(dense, ctx)
            .map(QueryValue::Float)
            .unwrap_or(QueryValue::Null),
        SelectItem::Attr(Attr::ToHex(inner)) => {
            let ret = ctx.retained.get(dense as usize).copied().unwrap_or(0);
            match eval_late_expr_multi(inner, dense, ret, ctx, like_regexes) {
                QueryValue::Int(n) => QueryValue::Str(format!("0x{:x}", n as u64)),
                _ => QueryValue::Null,
            }
        }
        // @valueArray: route through eval_late_expr_multi (same as RefPath)
        SelectItem::Attr(Attr::ValueArray) => {
            let ret = ctx.retained.get(dense as usize).copied().unwrap_or(0);
            eval_late_expr_multi(&Expr::Attr(Attr::ValueArray), dense, ret, ctx, like_regexes)
        }
        // @referenceArray: route through eval_late_expr_multi
        SelectItem::Attr(Attr::ReferenceArray) => {
            let ret = ctx.retained.get(dense as usize).copied().unwrap_or(0);
            eval_late_expr_multi(
                &Expr::Attr(Attr::ReferenceArray),
                dense,
                ret,
                ctx,
                like_regexes,
            )
        }
        SelectItem::Expr(e) => {
            let ret = ctx.retained.get(dense as usize).copied().unwrap_or(0);
            eval_late_expr_multi(e, dense, ret, ctx, like_regexes)
        }
        SelectItem::Star => QueryValue::ObjRef {
            index: dense as u64,
            class: ctx
                .class_name_of(dense)
                .unwrap_or("java.lang.String")
                .to_string(),
            addr: ctx.id_map.to_addr_opt(dense),
        },
        _ => QueryValue::Null,
    }
}

/// Project a single SELECT item for an `array_index_rows` row from a dense object
/// index. `ArrayIndex`/`ArraySlice` items are handled by the caller (they always
/// project `Null` at this stage). All other items are resolved here using the
/// same late-phase data available in `LateCtx`. `class_name` is the query's
/// FROM class name, used to resolve `@displayName`/`@classOf` — every row in an
/// array-index result came from the same FROM class, mirroring how `execute.rs`
/// resolves these attrs for array rows at scan time.
fn project_array_index_item(
    it: &SelectItem,
    dense: u32,
    ctx: &LateCtx,
    class_name: &str,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> QueryValue {
    match it {
        SelectItem::Attr(Attr::ObjectId) => QueryValue::Int(dense as i64),
        SelectItem::Attr(Attr::ObjectAddress) => QueryValue::Int(ctx.id_map.to_addr(dense) as i64),
        SelectItem::Attr(Attr::RetainedHeapSize) => {
            QueryValue::Int(ctx.retained.get(dense as usize).copied().unwrap_or(0) as i64)
        }
        SelectItem::Attr(Attr::UsedHeapSize) => {
            QueryValue::Int(ctx.shallow.get(dense as usize).copied().unwrap_or(0) as i64)
        }
        SelectItem::Attr(Attr::GcRootInfo) | SelectItem::Attr(Attr::GcRoots) => {
            match ctx.gc_root_tag(dense) {
                Some(tag) => QueryValue::Str(root_tag_name(tag).into_owned()),
                None => QueryValue::Null,
            }
        }
        SelectItem::Attr(Attr::IsGcRoot) => QueryValue::Bool(ctx.gc_root_tag(dense).is_some()),
        SelectItem::Attr(Attr::Category) => {
            let ci = ctx
                .class_idx
                .get(dense as usize)
                .copied()
                .unwrap_or(u32::MAX) as usize;
            ctx.class_categories
                .get(ci)
                .map(|cat| QueryValue::Str(cat.clone()))
                .unwrap_or(QueryValue::Null)
        }
        SelectItem::Attr(Attr::Superclass) => {
            let ci = ctx
                .class_idx
                .get(dense as usize)
                .copied()
                .unwrap_or(u32::MAX) as usize;
            let super_row = ctx.class_super_idx.get(ci).copied().unwrap_or(u32::MAX);
            if super_row == u32::MAX {
                QueryValue::Null
            } else {
                ctx.class_names
                    .get(super_row as usize)
                    .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                    .unwrap_or(QueryValue::Null)
            }
        }
        SelectItem::Attr(Attr::CollectionSize) => {
            let size = crate::pass2::coll_size_of(ctx.coll_sizes, dense).unwrap_or(u32::MAX);
            if size == u32::MAX {
                QueryValue::Null
            } else {
                QueryValue::Int(size as i64)
            }
        }
        SelectItem::Attr(Attr::FillRatio) => compute_fill_ratio(dense, ctx)
            .map(QueryValue::Float)
            .unwrap_or(QueryValue::Null),
        // `@displayName` and `@classOf` both return the class name of the matched
        // object. Every row in an array-index result came from the query's FROM
        // class, so the FROM class name is the correct value here — consistent with
        // how `execute.rs` resolves these attrs for array rows during the scan.
        SelectItem::Attr(Attr::DisplayName) | SelectItem::Attr(Attr::ClassOf) => {
            QueryValue::Str(class_name.to_string())
        }
        SelectItem::Attr(Attr::ToHex(inner)) => {
            let ret = ctx.retained.get(dense as usize).copied().unwrap_or(0);
            match eval_late_expr_multi(inner, dense, ret, ctx, like_regexes) {
                QueryValue::Int(n) => QueryValue::Str(format!("0x{:x}", n as u64)),
                _ => QueryValue::Null,
            }
        }
        SelectItem::Attr(Attr::DominatorClass) => {
            let dom = ctx.idom.get(dense as usize).copied().unwrap_or(u32::MAX);
            if dom == u32::MAX {
                QueryValue::Null
            } else {
                let ci = ctx.class_idx.get(dom as usize).copied().unwrap_or(u32::MAX) as usize;
                ctx.class_names
                    .get(ci)
                    .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                    .unwrap_or(QueryValue::Null)
            }
        }
        SelectItem::Attr(Attr::DominatorDepth) => ctx.dominator_depth_value(dense),
        SelectItem::Expr(e) => {
            let ret = ctx.retained.get(dense as usize).copied().unwrap_or(0);
            eval_late_expr_multi(e, dense, ret, ctx, like_regexes)
        }
        SelectItem::Star => QueryValue::ObjRef {
            index: dense as u64,
            class: class_name.to_string(),
            addr: ctx.id_map.to_addr_opt(dense),
        },
        // See the note on the `s`-keyed arm above: the placeholder, not Null.
        SelectItem::Jsonify { .. } => QueryValue::Str(crate::query::jsonify::pending_cell(
            dense as usize,
            class_name,
            ctx.id_map.to_addr_opt(dense),
        )),
        _ => QueryValue::Null,
    }
}

/// Produce result rows for a query with `needs.array_index` (contains at least one
/// `base[index]` or `base[start:end]` expression). Out-of-bounds and non-resolvable
/// bases both yield `Null` without error, matching the AST contract. Limit is applied.
///
/// Requires `ctx.dump_path` and `ctx.offsets` to be populated (set by the
/// REPL/MCP path via `ReplCache`). Without them all ArrayIndex/ArraySlice columns
/// project `Null` with a note suggesting `load_dump` first.
fn array_index_rows(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    let like_regexes = crate::query::execute::compile_like_regexes(q).unwrap_or_default();
    let seeds: Vec<u32> = entry.carry.indices();
    let columns: Vec<QueryColumn> = crate::query::execute::query_columns(q);
    let class_name = q.from.class_name();
    #[cfg(feature = "native")]
    let alias = q.alias.as_deref().unwrap_or("");
    #[cfg(feature = "native")]
    ARRAY_ALIAS.with(|a| *a.borrow_mut() = alias.to_string());
    let has_deferred_pred = q.where_.as_ref().is_some_and(|p| {
        crate::query::plan::pred_uses_retained(p)
            || crate::query::plan::pred_uses_tostring(p)
            || crate::query::plan::pred_uses_refpath(p)
            || crate::query::plan::pred_uses_array_index(p)
    });
    let have_offsets = ctx.dump_path.is_some() && !ctx.offsets.is_empty();
    let mut rows: Vec<Vec<QueryValue>> = Vec::new();
    for &s in &seeds {
        if has_deferred_pred {
            let ret = *ctx.retained.get(s as usize).unwrap_or(&0);
            if !deferred_where_passes(q, s, ret, ctx, &like_regexes) {
                continue;
            }
        }
        #[cfg(feature = "native")]
        let ret = *ctx.retained.get(s as usize).unwrap_or(&0);
        let row: Vec<QueryValue> = q
            .select
            .iter()
            .enumerate()
            .map(|(col, it)| match it {
                #[cfg(feature = "native")]
                SelectItem::Attr(Attr::ArrayIndex { base, index }) => {
                    if !have_offsets {
                        return QueryValue::Null;
                    }
                    let base_dense = resolve_base_dense(base, alias, s, ret, ctx, &like_regexes);
                    let Some(offset) = ctx
                        .offsets
                        .get(base_dense as usize)
                        .copied()
                        .filter(|&o| o != 0)
                    else {
                        return QueryValue::Null;
                    };
                    let idx_val = eval_late_expr_multi(index, s, ret, ctx, &like_regexes);
                    let skip = match &idx_val {
                        QueryValue::Int(n) if *n >= 0 => *n as u64,
                        _ => return QueryValue::Null,
                    };
                    let path = ctx.dump_path.as_deref().unwrap();
                    match read_array_for_ctx(path, offset, ctx.id_size, skip, 1) {
                        Some(arr) => arr
                            .values
                            .into_iter()
                            .next()
                            .map(|fv| field_value_to_query_value(fv, ctx))
                            .unwrap_or(QueryValue::Null),
                        None => QueryValue::Null,
                    }
                }
                #[cfg(feature = "native")]
                SelectItem::Attr(Attr::ArraySlice { base, start, end }) => {
                    if !have_offsets {
                        return QueryValue::Null;
                    }
                    let base_dense = resolve_base_dense(base, alias, s, ret, ctx, &like_regexes);
                    let Some(offset) = ctx
                        .offsets
                        .get(base_dense as usize)
                        .copied()
                        .filter(|&o| o != 0)
                    else {
                        return QueryValue::Null;
                    };
                    let skip = start
                        .as_deref()
                        .map(
                            |e| match eval_late_expr_multi(e, s, ret, ctx, &like_regexes) {
                                QueryValue::Int(n) if n >= 0 => n as u64,
                                _ => 0,
                            },
                        )
                        .unwrap_or(0);
                    let cap = match (start.as_deref(), end.as_deref()) {
                        (_, Some(e)) => {
                            let end_val = match eval_late_expr_multi(e, s, ret, ctx, &like_regexes)
                            {
                                QueryValue::Int(n) if n >= 0 => n as u64,
                                _ => return QueryValue::Null,
                            };
                            (end_val.saturating_sub(skip)) as usize
                        }
                        _ => crate::objread::MAX_ARRAY_ELEMENTS,
                    };
                    let path = ctx.dump_path.as_deref().unwrap();
                    match read_array_for_ctx(path, offset, ctx.id_size, skip, cap) {
                        Some(arr) => {
                            let values: Vec<serde_json::Value> = arr
                                .values
                                .iter()
                                .map(|fv| field_value_to_json(fv, ctx))
                                .collect();
                            QueryValue::Str(serde_json::to_string(&values).unwrap_or_default())
                        }
                        None => QueryValue::Null,
                    }
                }
                // All other columns: resolve normally from the dense index.
                // @length needs a special case: read it from the array header when
                // offsets are available (the scan-time length is not in LateCtx).
                #[cfg(feature = "native")]
                SelectItem::Attr(Attr::Length) if have_offsets => {
                    let base_dense = s; // @length of the FROM array, not a sub-expr
                    if let Some(offset) = ctx
                        .offsets
                        .get(base_dense as usize)
                        .copied()
                        .filter(|&o| o != 0)
                    {
                        let path = ctx.dump_path.as_deref().unwrap();
                        match read_array_for_ctx(path, offset, ctx.id_size, 0, 0) {
                            Some(arr) => QueryValue::Int(arr.count as i64),
                            None => QueryValue::Null,
                        }
                    } else {
                        QueryValue::Null
                    }
                }
                // Plain instance fields (and expressions over them) next to a subscript:
                // the late window has no instance blob, the scan captured the value.
                SelectItem::Attr(Attr::Field(_) | Attr::ToString(_) | Attr::ToHex(_))
                | SelectItem::Expr(_)
                    if entry.carry.scan_value(s, col).is_some() =>
                {
                    entry
                        .carry
                        .scan_value(s, col)
                        .map(|v| fix_scan_ref(v, ctx))
                        .unwrap_or(QueryValue::Null)
                }
                _ => project_array_index_item(it, s, ctx, class_name, &like_regexes),
            })
            .collect();
        rows.push(row);
    }
    if let Some(ob) = &q.order_by {
        let resolved = crate::query::execute::resolve_order_by_keys(q, &columns, ob);
        if !resolved.is_empty() {
            crate::query::execute::sort_rows_by_columns(&mut rows, &resolved);
        }
    }
    apply_windows_after_sort(q, &columns, &mut rows);
    let mut truncated = entry.carry.truncated();
    if let Some(limit) = stage_limit(q) {
        if rows.len() as u64 > limit {
            rows.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }
    // OFFSET is applied by collapse_union_results after stage_limit over-collects.
    let note = if !have_offsets {
        Some(
            "array element data requires offset index; run `load_dump` or `heap load` \
             to build offsets.bin, then retry the query."
                .to_string(),
        )
    } else {
        None
    };
    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns,
        row_count: rows.len() as u64,
        rows,
        truncated,
        error: None,
        note,
        viz: None,
        elapsed_ms: None,
    }
}

#[cfg(feature = "native")]
thread_local! {
    /// FROM alias of the array-subscript query being answered (see `resolve_base_dense`).
    static ARRAY_ALIAS: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Resolve the base `Attr` of an `ArrayIndex`/`ArraySlice` to a dense index.
///
#[cfg(feature = "native")]
/// When `base` is the bare FROM alias (a `Field` whose name equals `alias`), the
/// base IS the current loop object `s` — return it directly.  For any other attr
/// evaluate it and extract the `ObjRef.index` (the base is a reference to another
/// heap object).  Returns `u32::MAX` (sentinel for "unresolvable") on failure.
fn resolve_base_dense(
    base: &Attr,
    alias: &str,
    s: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> u32 {
    // Bare alias: `s[0]` where s is the loop variable → s itself. The late window
    // evaluates WHERE/aggregate terms without the query alias in scope, so the
    // alias of the running array query is kept in a thread-local.
    let alias_tl = ARRAY_ALIAS.with(|a| a.borrow().clone());
    if let Attr::Field(name) = base {
        if name == alias || (!alias_tl.is_empty() && *name == alias_tl) {
            return s;
        }
        // `h.data[1]`: the base is a field of the loop object holding the array.
        if let Some(&d) = walk_refpath(&[s], std::slice::from_ref(name), ctx).first() {
            return d;
        }
        // No such reference field on the object: the name is the FROM alias of the
        // array itself (the late WHERE evaluator has no alias in scope).
        return s;
    }
    if let Attr::RefPath { hops, tail, .. } = base {
        let mut hs = hops.clone();
        if let Attr::Field(t) = tail.as_ref() {
            hs.push(t.clone());
        }
        if let Some(&d) = walk_refpath(&[s], &hs, ctx).first() {
            return d;
        }
    }
    // Any other attr: evaluate and extract the ObjRef index.
    let v = eval_late_expr_multi(&Expr::Attr(base.clone()), s, ret, ctx, like_regexes);
    match v {
        QueryValue::ObjRef { index, .. } => index as u32,
        QueryValue::Int(n) if n >= 0 => n as u32,
        _ => u32::MAX,
    }
}

/// Convert a `FieldValue` from `objread` to a `QueryValue`.
#[cfg(feature = "native")]
fn field_value_to_query_value(fv: crate::objread::FieldValue, ctx: &LateCtx) -> QueryValue {
    use crate::objread::FieldValue;
    match fv {
        FieldValue::Null => QueryValue::Null,
        FieldValue::Ref(addr) => {
            if addr == 0 {
                QueryValue::Null
            } else {
                // The element's real identity: its dense index and class.
                match ctx.id_map.to_dense(addr) {
                    Some(d) => QueryValue::ObjRef {
                        index: d as u64,
                        class: ctx.class_name_of(d).unwrap_or("?").to_string(),
                        addr: Some(addr),
                    },
                    // No address table in this context (compressed away): the element is
                    // still a non-null reference.
                    None if !ctx.id_map.has_addresses() => QueryValue::ObjRef {
                        index: addr,
                        class: String::new(),
                        addr: Some(addr),
                    },
                    None => QueryValue::Null,
                }
            }
        }
        FieldValue::Prim(v) => match v {
            serde_json::Value::Bool(b) => QueryValue::Bool(b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    QueryValue::Int(i)
                } else if let Some(f) = n.as_f64() {
                    QueryValue::Float(f)
                } else {
                    QueryValue::Null
                }
            }
            serde_json::Value::String(s) => QueryValue::Str(s),
            _ => QueryValue::Null,
        },
    }
}

/// Convert a `FieldValue` to a `serde_json::Value` (for array-slice JSON output).
#[cfg(feature = "native")]
fn field_value_to_json(fv: &crate::objread::FieldValue, ctx: &LateCtx) -> serde_json::Value {
    use crate::objread::FieldValue;
    match fv {
        FieldValue::Null => serde_json::Value::Null,
        // A reference element is shown by its dense object index (`@objectId`).
        FieldValue::Ref(addr) => match ctx.id_map.to_dense(*addr) {
            Some(d) => serde_json::json!(d),
            None if !ctx.id_map.has_addresses() => serde_json::json!(addr),
            None => serde_json::Value::Null,
        },
        FieldValue::Prim(v) => v.clone(),
    }
}

/// Read an array record using `ctx.dump_path`. For native builds with a gz file
/// and a pre-built gz index, seeks via `open_for_offset`; falls back to
/// `read_array_at` (plain file seek) otherwise.
#[cfg(feature = "native")]
fn read_array_for_ctx(
    path: &std::path::Path,
    offset: u64,
    id_size: usize,
    skip: u64,
    cap: usize,
) -> Option<crate::objread::ArrayRead> {
    #[cfg(feature = "native")]
    {
        use crate::objread;
        if objread::is_gz_path(path) {
            if let Ok(cd) = crate::cache::CacheDir::for_dump(path) {
                if cd.has_gz_index() {
                    if let Ok(mut reader) = objread::open_for_offset(path, &cd, offset) {
                        return objread::read_array_via(
                            reader.as_mut(),
                            offset,
                            id_size,
                            skip,
                            cap,
                        )
                        .ok()
                        .flatten();
                    }
                }
            }
            return None; // gz without index: cannot seek
        }
    }
    crate::objread::read_array_at(path, offset, id_size, skip, cap)
        .ok()
        .flatten()
}

/// Project a RefPath tail on a resolved-target dense index. Identity attrs answer
/// directly from the dense index; a scalar field tail is looked up in the
/// scan-captured tail table. Returns `None` (→ caller projects `Null` + note)
/// when a field tail has no captured value (object-ref tail or not decoded).
fn project_tail(
    tail: &Attr,
    dense: u32,
    ctx: &LateCtx,
    note: &mut Option<String>,
) -> Option<QueryValue> {
    match tail {
        Attr::ObjectId => Some(QueryValue::Int(dense as i64)),
        // `@objectAddress` tail (e.g. `e.getKey()` → `RefPath{tail:ObjectAddress}`).
        // Prefer the scan-time tail capture (keyed by dense index); fall back to
        // id_map for callers that populate it (query late window after our fix).
        Attr::ObjectAddress => {
            match ctx.refwalk_tail(dense, crate::query::refwalk::TAIL_KIND_ADDRESS) {
                Some(v) => Some(v.clone()),
                None => Some(QueryValue::Int(ctx.id_map.to_addr(dense) as i64)),
            }
        }
        Attr::Field(name) => match ctx.refwalk_tail(dense, crate::query::refwalk::field_kind(name))
        {
            Some(v) => Some(v.clone()),
            // An object-reference field: the walked-to object's edge for `name` is in
            // the forward CSR (the tail name is interned with the hops). Non-null
            // reference -> a real object, so `a.b.c IS NOT NULL` works and `a.b.c`
            // selects the referenced object; a null reference stays Null.
            None if fwd_edge_by_name(dense, name, ctx).is_some() => {
                let t = fwd_edge_by_name(dense, name, ctx).unwrap_or(0);
                Some(QueryValue::ObjRef {
                    index: t as u64,
                    class: ctx.class_name_of(t).unwrap_or_default().to_string(),
                    addr: None,
                })
            }
            None => {
                note.get_or_insert_with(|| {
                    "a reference-path tail resolved to an object reference (or a \
                     field not captured during the scan); such tails project Null \
                     in this release."
                        .to_string()
                });
                None
            }
        },
        // `@length` tail (e.g. `s.value.@length`): the resolved target is the
        // backing array, whose element count was captured at scan time keyed by
        // its dense index (the late window has no per-object length array). A
        // miss means the walk landed on a non-array or an uncaptured object.
        Attr::Length => match ctx.refwalk_tail(dense, crate::query::refwalk::TAIL_KIND_LENGTH) {
            Some(v) => Some(v.clone()),
            None => {
                note.get_or_insert_with(|| {
                    "a reference-path @length tail resolved to an object whose \
                     length was not captured during the scan (the walked-to \
                     object is not an array); such tails project Null."
                        .to_string()
                });
                None
            }
        },
        // `@name` tail: the walked-to object is a String — look up its decoded text
        // in the string-values table (populated when needs.string_values is true).
        Attr::ToString(_) => match ctx.string_value(dense) {
            Some(s) => Some(QueryValue::Str(s.to_string())),
            // Not a decodable String: a String whose backing array is not in the
            // dump stays null; any other object keeps MAT's `<class> @ 0x<addr>`.
            None => match ctx.class_name_of(dense) {
                Some(c) if c != "java.lang.String" => Some(QueryValue::Str(format!(
                    "{c} @ 0x{:x}",
                    ctx.id_map.to_addr_opt(dense).unwrap_or(0)
                ))),
                _ => None,
            },
        },
        // `.@retainedHeapSize` tail (e.g. `n.val.cache.store.@retainedHeapSize`): the
        // late window carries the retained size of every object.
        Attr::RetainedHeapSize => ctx
            .retained
            .get(dense as usize)
            .map(|&b| QueryValue::Int(b as i64)),
        // `.@usedHeapSize` tail (e.g. `s.value.@usedHeapSize`, the String's
        // backing-array bytes): the late window carries per-object shallow sizes.
        Attr::UsedHeapSize => ctx
            .shallow
            .get(dense as usize)
            .map(|&b| QueryValue::Int(b as i64)),
        // `.@displayName` / `classof(...)` of the walked-to object.
        Attr::DisplayName | Attr::ClassOf => ctx
            .class_name_of(dense)
            .map(|n| QueryValue::Str(n.to_string())),
        // Nested RefPath tails are folded into `hops` by the parser; any other
        // tail attr is not projectable on a walked-to object here.
        _ => None,
    }
}
// cmp_query_value / cmp_i64 / cmp_f64 removed: callers now use cmp_late_qv.

/// Total ordering for two `QueryValue`s, used in GROUP BY late aggregation for
/// MIN/MAX and ORDER BY. Null sorts last. Mixed types fall back to Equal.
fn qv_ord(a: &QueryValue, b: &QueryValue) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (QueryValue::Null, QueryValue::Null) => Ordering::Equal,
        (QueryValue::Null, _) => Ordering::Greater,
        (_, QueryValue::Null) => Ordering::Less,
        (QueryValue::Int(x), QueryValue::Int(y)) => x.cmp(y),
        (QueryValue::Float(x), QueryValue::Float(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (QueryValue::Int(x), QueryValue::Float(y)) => {
            (*x as f64).partial_cmp(y).unwrap_or(Ordering::Equal)
        }
        (QueryValue::Float(x), QueryValue::Int(y)) => {
            x.partial_cmp(&(*y as f64)).unwrap_or(Ordering::Equal)
        }
        (QueryValue::Str(x), QueryValue::Str(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

/// Value of a slot expression captured at scan time, if `e` has a slot.
/// `Some(Null)` when the slot exists but the object had no value.
fn slot_val(
    carry: &crate::query::carry::Carry,
    slots: &[crate::query::plan::LateSlot],
    idx: u32,
    e: &Expr,
) -> Option<QueryValue> {
    use crate::query::plan::{LATE_SLOT_BASE, LateSlot};
    let si = slots
        .iter()
        .position(|s| matches!(s, LateSlot::Val(x) if x == e))?;
    Some(
        carry
            .scan_value(idx, LATE_SLOT_BASE + si)
            .cloned()
            .unwrap_or(QueryValue::Null),
    )
}

/// Evaluate `e` for one carried object: the scan-captured slot when the
/// expression reads plain instance fields, the late evaluator otherwise.
fn late_val(
    e: &Expr,
    idx: u32,
    ret: u64,
    carry: &crate::query::carry::Carry,
    slots: &[crate::query::plan::LateSlot],
    ctx: &LateCtx,
    like: &std::collections::HashMap<String, regex::Regex>,
) -> QueryValue {
    match slot_val(carry, slots, idx, e) {
        Some(v) => v,
        None => eval_late_expr_multi(e, idx, ret, ctx, like),
    }
}

fn late_group_key(
    e: &Expr,
    idx: u32,
    ret: u64,
    carry: &crate::query::carry::Carry,
    slots: &[crate::query::plan::LateSlot],
    ctx: &LateCtx,
) -> QueryValue {
    static EMPTY_LIKE: std::sync::LazyLock<std::collections::HashMap<String, regex::Regex>> =
        std::sync::LazyLock::new(std::collections::HashMap::new);
    late_val(e, idx, ret, carry, slots, ctx, &EMPTY_LIKE)
}

/// Aggregate FILTER (WHERE ..) for one carried object.
fn late_filter(
    pred: &Predicate,
    idx: u32,
    ret: u64,
    carry: &crate::query::carry::Carry,
    slots: &[crate::query::plan::LateSlot],
    ctx: &LateCtx,
    like: &std::collections::HashMap<String, regex::Regex>,
) -> bool {
    use crate::query::plan::{LATE_SLOT_BASE, LateSlot};
    if let Some(si) = slots
        .iter()
        .position(|s| matches!(s, LateSlot::Cond(x) if x == pred))
    {
        return matches!(
            carry.scan_value(idx, LATE_SLOT_BASE + si),
            Some(QueryValue::Bool(true))
        );
    }
    eval_late_pred_multi(pred, idx, ret, ctx, like)
}

/// The value an aggregate folds for one carried object.
fn late_agg_arg(
    arg: &SelectItem,
    idx: u32,
    ret: u64,
    carry: &crate::query::carry::Carry,
    slots: &[crate::query::plan::LateSlot],
    ctx: &LateCtx,
    like: &std::collections::HashMap<String, regex::Regex>,
) -> QueryValue {
    match arg {
        SelectItem::Attr(Attr::RetainedHeapSize) => QueryValue::Int(ret as i64),
        SelectItem::Attr(Attr::UsedHeapSize) => {
            QueryValue::Int(ctx.shallow.get(idx as usize).copied().unwrap_or(0) as i64)
        }
        SelectItem::Attr(Attr::ObjectId) => QueryValue::Int(idx as i64),
        SelectItem::Attr(Attr::ObjectAddress) => QueryValue::Int(ctx.id_map.to_addr(idx) as i64),
        // Route all other attrs through the late evaluator so class-metadata
        // attrs (@collectionSize, @category, @superclass) work in aggregates;
        // plain fields come from the scan-captured slot.
        SelectItem::Attr(a) => late_val(&Expr::Attr(a.clone()), idx, ret, carry, slots, ctx, like),
        SelectItem::Expr(e) => late_val(e, idx, ret, carry, slots, ctx, like),
        SelectItem::Star => QueryValue::Int(1),
        SelectItem::ToString(_) => ctx
            .string_value(idx)
            .map(|s| QueryValue::Str(s.to_string()))
            .unwrap_or(QueryValue::Null),
        _ => QueryValue::Null,
    }
}

/// GROUP BY + @retainedHeapSize: re-aggregate in the late phase using real
/// retained sizes and class names now available via `ctx`. The carry holds
/// individual dense indices (IndexOnly). We iterate them, compute the GROUP BY
/// key, and accumulate per-group SUM/COUNT/MIN/MAX.
fn join_retained_group_by(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    use crate::query::ast::AggFunc;
    use crate::query::execute::query_columns;
    use std::collections::HashMap;

    let like_regexes = crate::query::execute::compile_like_regexes(q).unwrap_or_default();
    let slots = crate::query::plan::late_slots(q);

    // Per-group state: key_str -> (key_values, per-select-item accumulators).
    // Accumulator is (running: QueryValue, count: u64) for each SELECT aggregate.
    type GroupState = (Vec<QueryValue>, Vec<(QueryValue, u64)>);
    let mut groups: HashMap<String, GroupState> = HashMap::new();
    // Parallel distinct-value sets for COUNT(DISTINCT) per group per select item.
    // Key = group key_str, value = per-select-item HashSet (None for non-distinct items).
    let mut distinct_sets: HashMap<String, Vec<Option<std::collections::HashSet<String>>>> =
        HashMap::new();
    let has_count_distinct = q.select.iter().any(|it| {
        matches!(
            it,
            SelectItem::Aggregate {
                func: AggFunc::CountDistinct,
                ..
            }
        )
    });
    // Parallel value lists for MEDIAN/PERCENTILE/STDDEV per group per select item.
    let mut percentile_vals: HashMap<String, Vec<Vec<f64>>> = HashMap::new();
    let has_percentile = q.select.iter().any(|it| {
        matches!(
            it,
            SelectItem::Aggregate {
                func: AggFunc::Percentile(_) | AggFunc::Median | AggFunc::Stddev,
                ..
            }
        )
    });

    for idx in entry.carry.indices() {
        let ret = *ctx.retained.get(idx as usize).unwrap_or(&0);
        if !deferred_where_passes_carry(q, idx, ret, ctx, &like_regexes) {
            continue;
        }
        // Compute the GROUP BY key vector.
        let key: Vec<QueryValue> = entry
            .plan
            .group_by_exprs
            .iter()
            .map(|ge| late_group_key(ge, idx, ret, &entry.carry, &slots, ctx))
            .collect();
        // Stable string representation for grouping with canonical numeric equality (OQL-33).
        let key_str: String = key
            .iter()
            .map(crate::query::execute::canonical_distinct_key_pub)
            .collect::<Vec<_>>()
            .join("\x00");
        let accs = groups.entry(key_str.clone()).or_insert_with(|| {
            let init: Vec<(QueryValue, u64)> = q
                .select
                .iter()
                .map(|it| match it {
                    SelectItem::Aggregate { func, .. } => {
                        let start = match func {
                            AggFunc::Count | AggFunc::CountDistinct => QueryValue::Int(0),
                            AggFunc::Sum => QueryValue::Int(0),
                            AggFunc::Min => QueryValue::Null,
                            AggFunc::Max => QueryValue::Null,
                            AggFunc::Avg
                            | AggFunc::Percentile(_)
                            | AggFunc::Median
                            | AggFunc::Stddev => QueryValue::Int(0),
                        };
                        (start, 0u64)
                    }
                    _ => (QueryValue::Null, 0),
                })
                .collect();
            (key.clone(), init)
        });
        // Initialize distinct sets for this group when first seen.
        if has_count_distinct {
            distinct_sets.entry(key_str.clone()).or_insert_with(|| {
                q.select
                    .iter()
                    .map(|it| {
                        if matches!(
                            it,
                            SelectItem::Aggregate {
                                func: AggFunc::CountDistinct,
                                ..
                            }
                        ) {
                            Some(std::collections::HashSet::new())
                        } else {
                            None
                        }
                    })
                    .collect()
            });
        }
        // Initialize percentile value lists for this group when first seen (OQL-54).
        if has_percentile {
            percentile_vals
                .entry(key_str.clone())
                .or_insert_with(|| vec![Vec::new(); q.select.len()]);
        }
        // Accumulate each SELECT item's aggregate.
        for (i, it) in q.select.iter().enumerate() {
            let SelectItem::Aggregate { func, arg, filter } = it else {
                continue;
            };
            // OQL-24: evaluate FILTER predicate before accumulating.
            if let Some(pred) = filter {
                if !late_filter(pred, idx, ret, &entry.carry, &slots, ctx, &like_regexes) {
                    continue;
                }
            }
            let val = late_agg_arg(arg, idx, ret, &entry.carry, &slots, ctx, &like_regexes);
            let (acc, count) = &mut accs.1[i];
            match func {
                AggFunc::Count => {
                    // COUNT(*) always increments; COUNT(expr) skips NULL (MAT semantics).
                    let count_this =
                        matches!(arg.as_ref(), SelectItem::Star) || val != QueryValue::Null;
                    if count_this {
                        if let QueryValue::Int(n) = acc {
                            *n += 1;
                        }
                    }
                }
                AggFunc::Sum => {
                    if matches!(val, QueryValue::Int(_) | QueryValue::Float(_)) {
                        // `count` = number of numeric inputs: SUM of none is NULL.
                        *count += 1;
                    }
                    if val != QueryValue::Null {
                        *acc = match (&*acc, &val) {
                            // Use wrapping_add to match execute.rs behaviour and avoid
                            // overflow panics in debug builds on large retained-size sums.
                            (QueryValue::Int(a), QueryValue::Int(b)) => {
                                QueryValue::Int(a.wrapping_add(*b))
                            }
                            (QueryValue::Float(a), QueryValue::Float(b)) => {
                                QueryValue::Float(*a + *b)
                            }
                            (QueryValue::Int(a), QueryValue::Float(b)) => {
                                QueryValue::Float(*a as f64 + *b)
                            }
                            (QueryValue::Float(a), QueryValue::Int(b)) => {
                                QueryValue::Float(*a + *b as f64)
                            }
                            _ => acc.clone(),
                        };
                    }
                }
                AggFunc::Min => {
                    if val != QueryValue::Null {
                        *acc = if *acc == QueryValue::Null {
                            val.clone()
                        } else {
                            match qv_ord(&val, acc) {
                                std::cmp::Ordering::Less => val.clone(),
                                _ => acc.clone(),
                            }
                        };
                    }
                }
                AggFunc::Max => {
                    if val != QueryValue::Null {
                        *acc = if *acc == QueryValue::Null {
                            val.clone()
                        } else {
                            match qv_ord(&val, acc) {
                                std::cmp::Ordering::Greater => val.clone(),
                                _ => acc.clone(),
                            }
                        };
                    }
                }
                AggFunc::Avg => {
                    if matches!(val, QueryValue::Int(_) | QueryValue::Float(_)) {
                        *count += 1;
                        *acc = match (&*acc, &val) {
                            (QueryValue::Int(a), QueryValue::Int(b)) => {
                                QueryValue::Int(a.wrapping_add(*b))
                            }
                            (QueryValue::Float(a), QueryValue::Float(b)) => {
                                QueryValue::Float(*a + *b)
                            }
                            (QueryValue::Int(a), QueryValue::Float(b)) => {
                                QueryValue::Float(*a as f64 + *b)
                            }
                            (QueryValue::Float(a), QueryValue::Int(b)) => {
                                QueryValue::Float(*a + *b as f64)
                            }
                            _ => acc.clone(),
                        };
                    }
                }
                AggFunc::CountDistinct => {
                    // COUNT(DISTINCT) in the late phase: track distinct values via distinct_sets.
                    // The `acc` Int is updated to the set size after each insertion (OQL-23).
                    if val != QueryValue::Null {
                        let key_str_ref = &key_str;
                        if let Some(sets) = distinct_sets.get_mut(key_str_ref) {
                            if let Some(Some(set)) = sets.get_mut(i) {
                                set.insert(crate::query::execute::canonical_distinct_key_pub(&val));
                                *acc = QueryValue::Int(set.len() as i64);
                            }
                        }
                    }
                }
                AggFunc::Percentile(_) | AggFunc::Median | AggFunc::Stddev => {
                    // Collect numeric values for percentile/median/stddev finalization.
                    let numeric = match &val {
                        QueryValue::Int(v) => Some(*v as f64),
                        QueryValue::Float(v) => Some(*v),
                        _ => None,
                    };
                    if let Some(v) = numeric {
                        if let Some(slot) = percentile_vals.get_mut(&key_str) {
                            if let Some(col_vals) = slot.get_mut(i) {
                                col_vals.push(v);
                            }
                        }
                    }
                }
            }
        }
    }

    // Finalize: build output rows from group accumulators.
    // Keep the key alongside each row so HAVING can reference unselected GROUP BY keys.
    let group_by_exprs = &entry.plan.group_by_exprs;
    let empty_pct_cols: Vec<Vec<f64>> = vec![Vec::new(); q.select.len()];
    // Key order, not HashMap order: an un-ORDERed GROUP BY must be reproducible.
    let mut sorted_groups: Vec<_> = groups.into_iter().collect();
    sorted_groups.sort_by(|a, b| a.0.cmp(&b.0));
    let mut keyed_rows: Vec<(Vec<QueryValue>, Vec<QueryValue>)> = sorted_groups
        .into_iter()
        .map(|(key_str, (key, accs))| {
            let pct_cols = percentile_vals.get(&key_str).unwrap_or(&empty_pct_cols);
            let row: Vec<QueryValue> = q
                .select
                .iter()
                .enumerate()
                .map(|(i, it)| match it {
                    SelectItem::Aggregate { func, .. } => {
                        let (acc, count) = &accs[i];
                        match func {
                            // SUM / AVG of zero numeric inputs (no rows, or only NULLs) is NULL.
                            AggFunc::Sum | AggFunc::Avg if *count == 0 => QueryValue::Null,
                            AggFunc::Avg => match acc {
                                QueryValue::Int(s) => QueryValue::Float(*s as f64 / *count as f64),
                                QueryValue::Float(s) => QueryValue::Float(*s / *count as f64),
                                _ => QueryValue::Null,
                            },
                            AggFunc::Percentile(_) | AggFunc::Median => {
                                // OQL-54: compute percentile from accumulated values.
                                let p_val: u8 = match func {
                                    AggFunc::Percentile(p) => *p,
                                    _ => 50,
                                };
                                let mut vals: Vec<f64> =
                                    pct_cols.get(i).cloned().unwrap_or_default();
                                if vals.is_empty() {
                                    QueryValue::Null
                                } else {
                                    vals.sort_by(|a, b| a.total_cmp(b));
                                    let n = vals.len();
                                    if p_val == 50 && n % 2 == 0 {
                                        let mid = n / 2;
                                        QueryValue::Float((vals[mid - 1] + vals[mid]) / 2.0)
                                    } else {
                                        let rank =
                                            ((p_val as f64 / 100.0) * n as f64).ceil() as usize;
                                        let idx = rank.saturating_sub(1).min(n - 1);
                                        QueryValue::Float(vals[idx])
                                    }
                                }
                            }
                            AggFunc::Stddev => {
                                let vals: Vec<f64> = pct_cols.get(i).cloned().unwrap_or_default();
                                if vals.is_empty() {
                                    QueryValue::Null
                                } else {
                                    let n = vals.len() as f64;
                                    let mean = vals.iter().sum::<f64>() / n;
                                    let variance = vals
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
                            _ => acc.clone(),
                        }
                    }
                    _ => {
                        // Non-aggregate: find this item's position in the GROUP BY keys.
                        let col_name = crate::query::execute::column_name(it);
                        // An exact structural match wins over a name match (two keys
                        // such as `COALESCE(x, -2)` and `COALESCE(3, 14)` must not
                        // be confused with each other).
                        let exact = group_by_exprs.iter().position(|ge| match (ge, it) {
                            (Expr::Attr(ga), SelectItem::Attr(a)) => ga == a,
                            (ge, SelectItem::Expr(e)) => ge == e.as_ref(),
                            _ => false,
                        });
                        let gb_match = exact.map(|j| (j, &group_by_exprs[j])).or_else(|| {
                            group_by_exprs
                                .iter()
                                .enumerate()
                                .find(|(_, ge)| crate::query::execute::expr_name(ge) == col_name)
                        });
                        match gb_match {
                            Some((j, _)) => key.get(j).cloned().unwrap_or(QueryValue::Null),
                            None => QueryValue::Null,
                        }
                    }
                })
                .collect();
            (key, row)
        })
        .collect();

    // Apply HAVING filter post-aggregation (mirrors the scan-time GROUP BY path).
    // Pass the actual GROUP BY key so unselected keys are accessible (OQL-46).
    if !entry.plan.having_terms.is_empty() {
        let columns = query_columns(q);
        keyed_rows.retain(|(key, row)| {
            entry.plan.having_terms.iter().all(|term| {
                crate::query::execute::eval_having_term(
                    &term.pred,
                    row,
                    key,
                    q,
                    &columns,
                    &like_regexes,
                )
            })
        });
    }

    let mut rows: Vec<Vec<QueryValue>> = keyed_rows.into_iter().map(|(_, row)| row).collect();

    // ORDER BY: use the standard resolver (handles alias-stripped names).
    let cols = query_columns(q);
    let mut order_by_note: Option<String> = None;
    if let Some(ob) = &q.order_by {
        let resolved = crate::query::execute::resolve_order_by_keys(q, &cols, ob);
        if !resolved.is_empty() {
            crate::query::execute::sort_rows_by_columns(&mut rows, &resolved);
        } else {
            order_by_note = Some(
                "ORDER BY was not applied: the sort key(s) must be \
                 selected columns on this query path; rows are in scan order"
                    .to_string(),
            );
        }
    }
    apply_windows_after_sort(q, &cols, &mut rows);

    let mut truncated = entry.carry.truncated();
    if let Some(limit) = stage_limit(q) {
        if rows.len() as u64 > limit {
            rows.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }

    let row_count = rows.len() as u64;
    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns: query_columns(q),
        row_count,
        rows,
        truncated,
        error: None,
        note: order_by_note,
        viz: None,
        elapsed_ms: None,
    }
}

// ── FROM ENTRIES helpers ──────────────────────────────────────────────────────

/// Walk the forward CSR from `obj` and return the target dense index of the
/// first edge whose interned field name equals `field_name`. Returns `None`
/// when the field is absent or the node is out of range.
fn fwd_edge_by_name(obj: u32, field_name: &str, ctx: &LateCtx) -> Option<u32> {
    let si = obj as usize;
    if si + 1 >= ctx.fwd_off.len() {
        return None;
    }
    let fid = ctx.field_id(field_name)?;
    let (start, end) = (ctx.fwd_off[si] as usize, ctx.fwd_off[si + 1] as usize);
    for k in start..end {
        if ctx.fwd_field[k] == fid {
            let tgt = ctx.fwd_tgt[k];
            if tgt != u32::MAX {
                return Some(tgt);
            }
        }
    }
    None
}

/// Iterate all outgoing edges from the backing array node and emit one row per
/// non-null element: `(idx: Int, element: ObjRef)`. Array-element edges have
/// field id 0 (the empty-string sentinel), so we include all edges.
fn expand_list_array(arr: u32, ctx: &LateCtx, rows: &mut Vec<Vec<QueryValue>>, limit: usize) {
    let si = arr as usize;
    if si + 1 >= ctx.fwd_off.len() {
        return;
    }
    let (start, end) = (ctx.fwd_off[si] as usize, ctx.fwd_off[si + 1] as usize);
    for (logical_idx, k) in (start..end).enumerate() {
        if rows.len() >= limit {
            break;
        }
        let elem = ctx.fwd_tgt[k];
        if elem != u32::MAX {
            rows.push(vec![
                QueryValue::Int(logical_idx as i64),
                QueryValue::ObjRef {
                    index: elem as u64,
                    class: ctx.class_name_of(elem).unwrap_or("?").to_string(),
                    addr: ctx.id_map.to_addr_opt(elem),
                },
            ]);
        }
    }
}

/// Expand a HashMap-style table[]: for each non-null Node slot, follow next-chains
/// and emit `(key: ObjRef, value: ObjRef)` pairs.
fn expand_map_table(table: u32, ctx: &LateCtx, rows: &mut Vec<Vec<QueryValue>>, limit: usize) {
    let si = table as usize;
    if si + 1 >= ctx.fwd_off.len() {
        return;
    }
    let (start, end) = (ctx.fwd_off[si] as usize, ctx.fwd_off[si + 1] as usize);
    for k in start..end {
        if rows.len() >= limit {
            break;
        }
        let mut node = ctx.fwd_tgt[k];
        let mut depth = 0usize;
        while node != u32::MAX && depth < 1000 && rows.len() < limit {
            let key = fwd_edge_by_name(node, "key", ctx).unwrap_or(u32::MAX);
            let value = fwd_edge_by_name(node, "value", ctx).unwrap_or(u32::MAX);
            let next = fwd_edge_by_name(node, "next", ctx).unwrap_or(u32::MAX);
            if key != u32::MAX || value != u32::MAX {
                rows.push(vec![
                    if key == u32::MAX {
                        QueryValue::Null
                    } else {
                        QueryValue::ObjRef {
                            index: key as u64,
                            class: ctx.class_name_of(key).unwrap_or("?").to_string(),
                            addr: ctx.id_map.to_addr_opt(key),
                        }
                    },
                    if value == u32::MAX {
                        QueryValue::Null
                    } else {
                        QueryValue::ObjRef {
                            index: value as u64,
                            class: ctx.class_name_of(value).unwrap_or("?").to_string(),
                            addr: ctx.id_map.to_addr_opt(value),
                        }
                    },
                ]);
            }
            node = next;
            depth += 1;
        }
    }
}

/// Expand collection instances carried from scan to their logical entries.
/// Returns one row per element (List/Set/Deque: `(index, element)`) or
/// per entry (Map: `(key, value)`). Unsupported collection types return
/// zero rows with an explanatory note.
fn entries_expand_rows(entry: &CrossPhaseEntry, class: &str, ctx: &LateCtx) -> QueryResult {
    use crate::collections::{CollKind, builtin_coll_descs, find_desc_by_name};

    let coll_descs = builtin_coll_descs();
    let slash = class.replace('.', "/");
    let mut rows: Vec<Vec<QueryValue>> = Vec::new();
    let mut note: Option<String> = None;
    const ROW_CAP: usize = 500_000;

    let desc_idx = find_desc_by_name(&slash, &coll_descs);
    if let Some(di) = desc_idx {
        let desc = &coll_descs[di];
        let is_map = matches!(desc.kind, CollKind::Map);

        if desc.array_field.is_none() && desc.nested_map_field.is_none() {
            // e.g. TreeMap, LinkedList: no backing array in v1
            note = Some(format!(
                "FROM ENTRIES: {} has no backing array; entry iteration is not supported in v1.",
                class
            ));
        } else {
            let seeds = entry.carry.indices();
            for obj in seeds {
                if rows.len() >= ROW_CAP {
                    break;
                }
                // Find the backing array
                let arr_idx = if let Some((ref field, _)) = desc.array_field {
                    fwd_edge_by_name(obj, field, ctx)
                } else if let Some((ref field, _)) = desc.nested_map_field {
                    // e.g. HashSet.map → inner HashMap; then find inner's table
                    let inner = fwd_edge_by_name(obj, field, ctx);
                    inner.and_then(|inner_obj| {
                        // Look up the inner map's descriptor by class name
                        // The inner map is typically java.util.HashMap — find its table
                        if let Some(inner_name) = ctx.class_name_of(inner_obj) {
                            let inner_slash = inner_name.replace('.', "/");
                            if let Some(di2) = find_desc_by_name(&inner_slash, &coll_descs) {
                                if let Some((ref f2, _)) = coll_descs[di2].array_field {
                                    return fwd_edge_by_name(inner_obj, f2, ctx);
                                }
                            }
                        }
                        // Fallback: try "table" directly
                        fwd_edge_by_name(inner_obj, "table", ctx)
                    })
                } else {
                    None
                };

                let Some(arr) = arr_idx else {
                    continue;
                };

                if is_map {
                    expand_map_table(arr, ctx, &mut rows, ROW_CAP);
                } else {
                    expand_list_array(arr, ctx, &mut rows, ROW_CAP);
                }
            }
        }
    } else {
        note = Some(format!(
            "FROM ENTRIES: {} is not a known collection type. \
             Supported types include ArrayList, HashMap, LinkedHashMap, HashSet, ArrayDeque.",
            class
        ));
    }

    let is_map = desc_idx
        .map(|di| matches!(coll_descs[di].kind, CollKind::Map))
        .unwrap_or(false);
    let columns = if is_map {
        vec![
            QueryColumn {
                name: "key".to_string(),
            },
            QueryColumn {
                name: "value".to_string(),
            },
        ]
    } else {
        vec![
            QueryColumn {
                name: "index".to_string(),
            },
            QueryColumn {
                name: "element".to_string(),
            },
        ]
    };
    let row_count = rows.len() as u64;
    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns,
        rows,
        row_count,
        // S-07: propagate carry truncation OR row cap hit.
        truncated: entry.carry.truncated() || row_count >= ROW_CAP as u64,
        error: None,
        note,
        viz: None,
        elapsed_ms: None,
    }
}

fn join_retained(entry: &CrossPhaseEntry, q: &Query, ctx: &LateCtx) -> QueryResult {
    if entry.plan.kind == crate::query::plan::StageKind::GroupBy {
        return join_retained_group_by(entry, q, ctx);
    }
    let like_regexes = crate::query::execute::compile_like_regexes(q).unwrap_or_default();
    let slots = crate::query::plan::late_slots(q);

    // Ungrouped aggregate path: SELECT COUNT/SUM/MIN/MAX/AVG over retained attrs
    // without a GROUP BY clause. Fold all matched objects into a single row.
    // The scan-time plan correctly carries all indices (StageKind::SingleScan),
    // but join_retained normally projects 1:1 — aggregation must happen here.
    let is_aggregate = q
        .select
        .iter()
        .any(|it| matches!(it, SelectItem::Aggregate { .. }));
    if is_aggregate && q.group_by.is_empty() {
        use crate::query::ast::AggFunc;
        let columns = crate::query::execute::query_columns(q);
        let mut accs: Vec<(QueryValue, u64)> = q
            .select
            .iter()
            .map(|it| match it {
                SelectItem::Aggregate { func, .. } => {
                    let start = match func {
                        AggFunc::Count | AggFunc::CountDistinct => QueryValue::Int(0),
                        AggFunc::Sum => QueryValue::Int(0),
                        AggFunc::Min | AggFunc::Max => QueryValue::Null,
                        AggFunc::Avg => QueryValue::Int(0),
                        AggFunc::Percentile(_) | AggFunc::Median | AggFunc::Stddev => {
                            QueryValue::Null
                        }
                    };
                    (start, 0u64)
                }
                _ => (QueryValue::Null, 0),
            })
            .collect();
        // Parallel distinct sets for COUNT(DISTINCT) (OQL-23).
        let mut distinct_sets: Vec<Option<std::collections::HashSet<String>>> = q
            .select
            .iter()
            .map(|it| {
                if matches!(
                    it,
                    SelectItem::Aggregate {
                        func: AggFunc::CountDistinct,
                        ..
                    }
                ) {
                    Some(std::collections::HashSet::new())
                } else {
                    None
                }
            })
            .collect();
        // Per-select-item numeric values for percentile/median/stddev finalization.
        let mut spread_vals: Vec<Vec<f64>> = vec![Vec::new(); q.select.len()];

        for idx in entry.carry.indices() {
            let ret = *ctx.retained.get(idx as usize).unwrap_or(&0);
            if !deferred_where_passes_carry(q, idx, ret, ctx, &like_regexes) {
                continue;
            }
            for (i, it) in q.select.iter().enumerate() {
                let SelectItem::Aggregate { func, arg, filter } = it else {
                    continue;
                };
                // OQL-24: evaluate FILTER predicate before accumulating.
                if let Some(pred) = filter {
                    if !late_filter(pred, idx, ret, &entry.carry, &slots, ctx, &like_regexes) {
                        continue;
                    }
                }
                let val = late_agg_arg(arg, idx, ret, &entry.carry, &slots, ctx, &like_regexes);
                let (acc, count) = &mut accs[i];
                match func {
                    AggFunc::Count => {
                        // COUNT(*) always increments; COUNT(expr) skips NULL (MAT semantics).
                        let count_this =
                            matches!(arg.as_ref(), SelectItem::Star) || val != QueryValue::Null;
                        if count_this {
                            if let QueryValue::Int(n) = acc {
                                *n += 1;
                            }
                        }
                    }
                    AggFunc::Sum => {
                        if matches!(val, QueryValue::Int(_) | QueryValue::Float(_)) {
                            *count += 1;
                        }
                        if val != QueryValue::Null {
                            *acc = match (&*acc, &val) {
                                // Use wrapping_add to avoid overflow panics in debug builds.
                                (QueryValue::Int(a), QueryValue::Int(b)) => {
                                    QueryValue::Int(a.wrapping_add(*b))
                                }
                                (QueryValue::Float(a), QueryValue::Float(b)) => {
                                    QueryValue::Float(*a + *b)
                                }
                                (QueryValue::Int(a), QueryValue::Float(b)) => {
                                    QueryValue::Float(*a as f64 + *b)
                                }
                                (QueryValue::Float(a), QueryValue::Int(b)) => {
                                    QueryValue::Float(*a + *b as f64)
                                }
                                _ => acc.clone(),
                            };
                        }
                    }
                    AggFunc::Min => {
                        if val != QueryValue::Null {
                            *acc = if *acc == QueryValue::Null {
                                val.clone()
                            } else {
                                match qv_ord(&val, acc) {
                                    std::cmp::Ordering::Less => val.clone(),
                                    _ => acc.clone(),
                                }
                            };
                        }
                    }
                    AggFunc::Max => {
                        if val != QueryValue::Null {
                            *acc = if *acc == QueryValue::Null {
                                val.clone()
                            } else {
                                match qv_ord(&val, acc) {
                                    std::cmp::Ordering::Greater => val.clone(),
                                    _ => acc.clone(),
                                }
                            };
                        }
                    }
                    AggFunc::Avg => {
                        if matches!(val, QueryValue::Int(_) | QueryValue::Float(_)) {
                            *count += 1;
                            *acc = match (&*acc, &val) {
                                // Use wrapping_add to avoid overflow panics in debug builds.
                                (QueryValue::Int(a), QueryValue::Int(b)) => {
                                    QueryValue::Int(a.wrapping_add(*b))
                                }
                                (QueryValue::Float(a), QueryValue::Float(b)) => {
                                    QueryValue::Float(*a + *b)
                                }
                                (QueryValue::Int(a), QueryValue::Float(b)) => {
                                    QueryValue::Float(*a as f64 + *b)
                                }
                                (QueryValue::Float(a), QueryValue::Int(b)) => {
                                    QueryValue::Float(*a + *b as f64)
                                }
                                _ => acc.clone(),
                            };
                        }
                    }
                    AggFunc::CountDistinct => {
                        // COUNT(DISTINCT) in the late phase: track distinct values (OQL-23).
                        if val != QueryValue::Null {
                            if let Some(Some(set)) = distinct_sets.get_mut(i) {
                                set.insert(crate::query::execute::canonical_distinct_key_pub(&val));
                                *acc = QueryValue::Int(set.len() as i64);
                            }
                        }
                    }
                    AggFunc::Percentile(_) | AggFunc::Median | AggFunc::Stddev => {
                        let numeric = match &val {
                            QueryValue::Int(v) => Some(*v as f64),
                            QueryValue::Float(v) => Some(*v),
                            _ => None,
                        };
                        if let Some(v) = numeric {
                            spread_vals[i].push(v);
                        }
                    }
                }
            }
        }

        // Finalize: Count/Sum/Min/Max return acc directly; Avg divides by count.
        let row: Vec<QueryValue> = q
            .select
            .iter()
            .enumerate()
            .map(|(i, it)| match it {
                SelectItem::Aggregate { func, .. } => {
                    let (acc, count) = &accs[i];
                    match func {
                        // SUM / AVG of zero numeric inputs (no rows, or only NULLs) is NULL.
                        AggFunc::Sum | AggFunc::Avg if *count == 0 => QueryValue::Null,
                        AggFunc::Avg => match acc {
                            QueryValue::Int(s) => QueryValue::Float(*s as f64 / *count as f64),
                            QueryValue::Float(s) => QueryValue::Float(*s / *count as f64),
                            _ => QueryValue::Null,
                        },
                        AggFunc::Percentile(_) | AggFunc::Median => {
                            let p_val: u8 = match func {
                                AggFunc::Percentile(p) => *p,
                                _ => 50,
                            };
                            let mut vals = spread_vals[i].clone();
                            if vals.is_empty() {
                                QueryValue::Null
                            } else {
                                vals.sort_by(|a, b| a.total_cmp(b));
                                let n = vals.len();
                                if p_val == 50 && n % 2 == 0 {
                                    let mid = n / 2;
                                    QueryValue::Float((vals[mid - 1] + vals[mid]) / 2.0)
                                } else {
                                    let rank = ((p_val as f64 / 100.0) * n as f64).ceil() as usize;
                                    let idx = rank.saturating_sub(1).min(n - 1);
                                    QueryValue::Float(vals[idx])
                                }
                            }
                        }
                        AggFunc::Stddev => {
                            let vals = &spread_vals[i];
                            if vals.is_empty() {
                                QueryValue::Null
                            } else {
                                let n = vals.len() as f64;
                                let mean = vals.iter().sum::<f64>() / n;
                                let variance = vals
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
                        _ => acc.clone(),
                    }
                }
                _ => QueryValue::Null,
            })
            .collect();

        // Apply HAVING filter on the single aggregate row.
        let passes = if entry.plan.having_terms.is_empty() {
            true
        } else {
            entry.plan.having_terms.iter().all(|term| {
                crate::query::execute::eval_having_term(
                    &term.pred,
                    &row,
                    &[],
                    q,
                    &columns,
                    &like_regexes,
                )
            })
        };
        let (rows, row_count) = if passes {
            (vec![row], 1u64)
        } else {
            (vec![], 0u64)
        };
        return QueryResult {
            name: entry.name.clone(),
            oql: String::new(),
            columns,
            row_count,
            rows,
            truncated: entry.carry.truncated(),
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
    }

    let mut rows: Vec<(u32, u64)> = Vec::new();
    for idx in entry.carry.indices() {
        let ret = *ctx.retained.get(idx as usize).unwrap_or(&0);
        if deferred_where_passes_carry(q, idx, ret, ctx, &like_regexes) {
            rows.push((idx, ret));
        }
    }

    let order_by_retained = q
        .order_by
        .as_ref()
        .is_some_and(|ob| ob.keys.len() == 1 && ob.keys[0].0 == Expr::Attr(Attr::RetainedHeapSize));

    if order_by_retained {
        // Fast path: sort (idx,ret) pairs before projection, then cap.
        let dir = q.order_by.as_ref().unwrap().keys[0].1;
        rows.sort_by_key(|(_, r)| *r);
        if dir == SortDir::Desc {
            rows.reverse();
        }
        let mut truncated = entry.carry.truncated();
        let columns: Vec<QueryColumn> = crate::query::execute::query_columns(q);
        let mut out_rows: Vec<Vec<QueryValue>> = rows
            .iter()
            .map(|(idx, ret)| project_late_row(q, *idx, *ret, ctx, &like_regexes))
            .collect();
        let fast_idxs: Vec<u32> = rows.iter().map(|(i, _)| *i).collect();
        patch_length_cols(q, &mut out_rows, &fast_idxs, &entry.carry, ctx);
        apply_windows_after_sort(q, &columns, &mut out_rows);
        if let Some(limit) = stage_limit(q) {
            if out_rows.len() as u64 > limit {
                out_rows.truncate(limit as usize);
                if limit > 0 {
                    truncated = true;
                }
            }
        }
        return QueryResult {
            name: entry.name.clone(),
            oql: String::new(),
            columns,
            row_count: out_rows.len() as u64,
            rows: out_rows,
            truncated,
            error: None,
            note: None,
            viz: None,
            elapsed_ms: None,
        };
    }

    // Generic path: project all rows, sort by any column alias or attr, then cap.
    let columns: Vec<QueryColumn> = crate::query::execute::query_columns(q);
    let mut out_rows: Vec<Vec<QueryValue>> = rows
        .iter()
        .map(|(idx, ret)| project_late_row(q, *idx, *ret, ctx, &like_regexes))
        .collect();
    let idxs: Vec<u32> = rows.iter().map(|(i, _)| *i).collect();
    patch_length_cols(q, &mut out_rows, &idxs, &entry.carry, ctx);
    let mut truncated = entry.carry.truncated();
    let order_by_note: Option<String> = None;
    let mut columns = columns;
    append_join_keys(
        q,
        entry,
        &mut columns,
        &mut out_rows,
        &idxs,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    apply_windows_late(
        q,
        &columns,
        &mut out_rows,
        &idxs,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    sort_late_rows(
        q,
        &columns,
        &mut out_rows,
        &idxs,
        &entry.carry,
        ctx,
        &like_regexes,
    );
    if let Some(limit) = stage_limit(q) {
        if out_rows.len() as u64 > limit {
            out_rows.truncate(limit as usize);
            if limit > 0 {
                truncated = true;
            }
        }
    }
    // OFFSET is applied by collapse_union_results after stage_limit over-collects.
    QueryResult {
        name: entry.name.clone(),
        oql: String::new(),
        columns,
        row_count: out_rows.len() as u64,
        rows: out_rows,
        truncated,
        error: None,
        note: order_by_note,
        viz: None,
        elapsed_ms: None,
    }
}

/// Re-evaluate all deferred WHERE terms in the late window. The scan skips any
/// WHERE conjunct that contains `@retainedHeapSize`, `toString(s)`, or a RefPath
/// attr (those are unknowable during the pass2 scan). In the late window we have
/// the full `LateCtx`, so we can evaluate the COMPLETE predicate via
/// `eval_late_pred_multi`. This correctly handles OR predicates that mix
/// cross-phase attrs with scan-time attrs
/// (e.g. `@retainedHeapSize > 1000 OR @usedHeapSize > 200`): the previous
/// narrow `eval_retained_pred` would pass `@usedHeapSize > 200` as `true`
/// (non-retained Compare), causing the OR to always return true and silently
/// drop the filter. `eval_late_pred_multi` evaluates all late attrs correctly.
fn deferred_where_passes(
    q: &Query,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> bool {
    match &q.where_ {
        None => true,
        Some(p) => eval_late_pred_multi(p, idx, ret, ctx, like_regexes),
    }
}

/// Carry-mode variant of `deferred_where_passes`. Objects in the carry already
/// passed the scan-time WHERE, so scan-time-only predicates (like `@length`)
/// must not be re-evaluated — the late phase has no array offsets for carry
/// paths and would return Null, incorrectly dropping every row.
fn deferred_where_passes_carry(
    q: &Query,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> bool {
    match &q.where_ {
        None => true,
        Some(p) => eval_late_pred_carry(p, idx, ret, ctx, like_regexes),
    }
}

/// A reference value captured at scan time carries class `?` (the scan has no
/// class-of-index table); fill the real class name in from the late context.
fn fix_scan_ref(v: &QueryValue, ctx: &LateCtx) -> QueryValue {
    match v {
        QueryValue::ObjRef { index, class, addr } if class == "?" => QueryValue::ObjRef {
            index: *index,
            class: ctx.class_name_of(*index as u32).unwrap_or("?").to_string(),
            addr: *addr,
        },
        _ => v.clone(),
    }
}

/// `SELECT x.@length` / `SELECT x.qty` next to a late attribute: neither the array
/// header nor the instance fields are in the late window, so the value the scan
/// captured per object fills the column.
fn patch_length_cols(
    q: &Query,
    rows: &mut [Vec<QueryValue>],
    idxs: &[u32],
    carry: &crate::query::carry::Carry,
    ctx: &LateCtx,
) {
    if rows.len() != idxs.len() {
        return;
    }
    for (col, it) in q.select.iter().enumerate() {
        // `@length`, plain primitive fields (`i.qty`) and arithmetic over them:
        // none is readable in the late window (no instance blob), so the value
        // the scan captured for the carried object fills the column.
        if !matches!(
            it,
            SelectItem::Attr(Attr::Length)
                | SelectItem::Attr(Attr::Field(_))
                | SelectItem::Attr(Attr::ToString(_))
                | SelectItem::Attr(Attr::ToHex(_))
                | SelectItem::ToString(_)
                | SelectItem::Expr(_)
        ) {
            continue;
        }
        for (row, &i) in rows.iter_mut().zip(idxs) {
            if let (Some(v), Some(cell)) = (carry.scan_value(i, col), row.get_mut(col)) {
                *cell = fix_scan_ref(v, ctx);
            }
        }
    }
}

/// Project a late row from a dense index + retained size. Handles attrs that are
/// available in the late window: @objectId, @retainedHeapSize, @usedHeapSize (from
/// ctx.shallow), @objectAddress (from ctx.id_map; returns 0 when the id_map was
/// compressed away on the analyze path), @classOf/@displayName (from ctx.class_idx /
/// ctx.class_names), @GCRoots/@GCRootInfo/@info (from ctx.gc_root_tags), and SELECT *.
/// Arithmetic and CASE expressions over late attrs are evaluated via eval_late_expr_multi.
/// Blob-dependent field attrs need an IndexPlusScalars carry (later step) and are Null.
fn project_late_row(
    q: &Query,
    idx: u32,
    ret: u64,
    ctx: &LateCtx,
    like_regexes: &std::collections::HashMap<String, regex::Regex>,
) -> Vec<QueryValue> {
    q.select
        .iter()
        .map(|it| match it {
            SelectItem::Attr(Attr::ObjectId) => QueryValue::Int(idx as i64),
            SelectItem::Attr(Attr::RetainedHeapSize) => QueryValue::Int(ret as i64),
            SelectItem::Attr(Attr::DominatorOf(_)) => ctx
                .dominator_of(idx)
                .map(|d| QueryValue::Int(d as i64))
                .unwrap_or(QueryValue::Null),
            SelectItem::Attr(Attr::DominatorClass) => {
                let dom = ctx.idom.get(idx as usize).copied().unwrap_or(u32::MAX);
                if dom == u32::MAX {
                    QueryValue::Null
                } else {
                    let ci = ctx.class_idx.get(dom as usize).copied().unwrap_or(u32::MAX) as usize;
                    ctx.class_names
                        .get(ci)
                        .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                        .unwrap_or(QueryValue::Null)
                }
            }
            SelectItem::Attr(Attr::DominatorDepth) => ctx.dominator_depth_value(idx),
            SelectItem::Attr(Attr::UsedHeapSize) => {
                QueryValue::Int(ctx.shallow.get(idx as usize).copied().unwrap_or(0) as i64)
            }
            SelectItem::Attr(Attr::ObjectAddress) => {
                QueryValue::Int(ctx.id_map.to_addr(idx) as i64)
            }
            SelectItem::Attr(Attr::GcRootInfo) | SelectItem::Attr(Attr::GcRoots) => {
                match ctx.gc_root_tag(idx) {
                    Some(tag) => QueryValue::Str(root_tag_name(tag).into_owned()),
                    None => QueryValue::Null,
                }
            }
            SelectItem::Attr(Attr::IsGcRoot) => QueryValue::Bool(ctx.gc_root_tag(idx).is_some()),
            SelectItem::Attr(Attr::Category) => {
                let ci = ctx.class_idx.get(idx as usize).copied().unwrap_or(u32::MAX) as usize;
                ctx.class_categories
                    .get(ci)
                    .map(|cat| QueryValue::Str(cat.clone()))
                    .unwrap_or(QueryValue::Null)
            }
            SelectItem::Attr(Attr::Superclass) => {
                let ci = ctx.class_idx.get(idx as usize).copied().unwrap_or(u32::MAX) as usize;
                let super_row = ctx.class_super_idx.get(ci).copied().unwrap_or(u32::MAX);
                if super_row == u32::MAX {
                    QueryValue::Null
                } else {
                    ctx.class_names
                        .get(super_row as usize)
                        .map(|n| QueryValue::Str(crate::report::format::pretty_class_name(n)))
                        .unwrap_or(QueryValue::Null)
                }
            }
            SelectItem::Attr(Attr::CollectionSize) => {
                let size = crate::pass2::coll_size_of(ctx.coll_sizes, idx).unwrap_or(u32::MAX);
                if size == u32::MAX {
                    QueryValue::Null
                } else {
                    QueryValue::Int(size as i64)
                }
            }
            SelectItem::Attr(Attr::FillRatio) => compute_fill_ratio(idx, ctx)
                .map(QueryValue::Float)
                .unwrap_or(QueryValue::Null),
            SelectItem::Attr(Attr::ClassOf) | SelectItem::Attr(Attr::DisplayName) => {
                match ctx.class_name_of(idx) {
                    Some(name) => QueryValue::Str(name.to_string()),
                    None => QueryValue::Null,
                }
            }
            SelectItem::Attr(Attr::ToHex(inner)) => {
                match eval_late_expr_multi(inner, idx, ret, ctx, like_regexes) {
                    QueryValue::Int(n) => QueryValue::Str(format!("0x{:x}", n as u64)),
                    _ => QueryValue::Null,
                }
            }
            // @valueArray: route through eval_late_expr_multi (same path as RefPath)
            SelectItem::Attr(Attr::ValueArray) => {
                eval_late_expr_multi(&Expr::Attr(Attr::ValueArray), idx, ret, ctx, like_regexes)
            }
            SelectItem::Star => QueryValue::ObjRef {
                index: idx as u64,
                class: ctx.class_name_of(idx).unwrap_or("?").to_string(),
                addr: ctx.id_map.to_addr_opt(idx),
            },
            // See the note on the `s`-keyed arm above: the placeholder, not Null.
            SelectItem::Jsonify { .. } => QueryValue::Str(crate::query::jsonify::pending_cell(
                idx as usize,
                ctx.class_name_of(idx).unwrap_or("?"),
                ctx.id_map.to_addr_opt(idx),
            )),
            SelectItem::Expr(e) => eval_late_expr_multi(e, idx, ret, ctx, like_regexes),
            _ => QueryValue::Null,
        })
        .collect()
}

/// Dominator-tree children of each matched dense index, in match order, bounded
/// by `cap`. The dominator tree gives each node one parent, so child lists are
/// disjoint (no dedup needed).
pub(crate) fn run_dominator_children(matches: &[u32], cap: usize, ctx: &LateCtx) -> Vec<u32> {
    let mut out = Vec::new();
    for &i in matches {
        let i = i as usize;
        if i + 1 >= ctx.dc_off.len() {
            continue;
        }
        let (start, end) = (ctx.dc_off[i] as usize, ctx.dc_off[i + 1] as usize);
        for &child in &ctx.dc_tgt[start..end] {
            if out.len() >= cap {
                return out;
            }
            out.push(child);
        }
    }
    out
}

/// Immediate dominator (idom) of each matched dense index, in match order. Tree
/// roots (GC roots whose idom is the virtual super-root, and `idom == u32::MAX`)
/// have no dominator and emit nothing.
pub(crate) fn run_dominator_of(matches: &[u32], ctx: &LateCtx) -> Vec<u32> {
    let mut out = Vec::new();
    for &i in matches {
        if let Some(d) = ctx.dominator_of(i) {
            out.push(d);
        }
    }
    out
}

/// Walk `idom[]` upward from each seed to the GC root, emitting one row per hop
/// (including the seed and the root). Backs `pathToRoot(x)`.
pub(crate) fn run_path_to_root(seeds: &[u32], ctx: &LateCtx) -> Vec<u32> {
    let undef = u32::MAX;
    let mut out = Vec::new();
    for &seed in seeds {
        let mut cur = seed;
        let mut hops: u32 = 0;
        loop {
            let dom = ctx.idom.get(cur as usize).copied().unwrap_or(undef);
            if dom == undef || dom == cur {
                out.push(cur); // include the GC-root step
                break;
            }
            out.push(cur);
            cur = dom;
            hops += 1;
            if hops > 10_000 {
                break;
            } // safety cap
        }
    }
    out
}

/// Bounded DFS over the dominator-children CSR from each seed. Returns
/// (closure, truncated); `truncated` iff `cap` was hit before full exploration.
pub(crate) fn run_retained_set(seeds: &[u32], cap: usize, ctx: &LateCtx) -> (Vec<u32>, bool) {
    let n = ctx.dc_off.len().saturating_sub(1);
    let mut visited = vec![false; n];
    let mut out = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    for &s in seeds {
        if (s as usize) < n && !visited[s as usize] {
            stack.push(s);
            while let Some(node) = stack.pop() {
                let ni = node as usize;
                if visited[ni] {
                    continue;
                }
                if out.len() >= cap {
                    return (out, true);
                }
                visited[ni] = true;
                out.push(node);
                let (start, end) = (ctx.dc_off[ni] as usize, ctx.dc_off[ni + 1] as usize);
                for &child in &ctx.dc_tgt[start..end] {
                    let ci = child as usize;
                    // S-01: skip corrupt CSR entries that exceed the object count.
                    if ci < n && !visited[ci] {
                        stack.push(child);
                    }
                }
            }
        }
    }
    (out, false)
}

/// Compute the retained closure of EACH seed separately, returning `(seed,
/// member)` pairs so retained objects stay associated with their source. Backs
/// `AS RETAINED SET` so it does not merge every seed's retained set into one
/// flat, source-less table. The per-seed closure reuses [`run_retained_set`];
/// a member that appears in multiple seeds' retained sets is emitted once per
/// source (that is the point — attribution, not dedup across sources).
pub(crate) fn run_retained_set_per_seed(
    seeds: &[u32],
    cap: usize,
    ctx: &LateCtx,
) -> (Vec<(u32, u32)>, bool) {
    let mut out: Vec<(u32, u32)> = Vec::new();
    let mut truncated = false;
    for &s in seeds {
        let remaining = cap.saturating_sub(out.len());
        if remaining == 0 {
            // OQL-4: LIMIT 0 is an explicit empty request, not truncation.
            if cap > 0 {
                truncated = true;
            }
            break;
        }
        let (members, trunc) = run_retained_set(&[s], remaining, ctx);
        for m in members {
            out.push((s, m));
        }
        truncated |= trunc;
    }
    (out, truncated)
}

/// Compute the fill ratio for a collection object: non-null backing-array slots
/// divided by total backing-array slots. Returns `None` when:
/// - the forward CSR is empty (ref-walk not armed),
/// - the object's class has no CollDesc, or
/// - the CollDesc has no `array_field`.
fn compute_fill_ratio(obj: u32, ctx: &LateCtx) -> Option<f64> {
    use crate::collections::find_desc_by_name;
    if ctx.fwd_off.is_empty() || ctx.coll_descs.is_empty() {
        return None;
    }
    let ci = ctx.class_idx.get(obj as usize).copied().unwrap_or(u32::MAX) as usize;
    let class_name = ctx.class_names.get(ci)?;
    // `class_names` is dotted (`java.util.ArrayList`) while `find_desc_by_name`
    // matches slash-form (`java/util/ArrayList`); convert before lookup.
    let slash = class_name.replace('.', "/");
    let di = find_desc_by_name(&slash, ctx.coll_descs)?;
    let desc = &ctx.coll_descs[di];
    let (array_field, _) = desc.array_field.as_ref()?;

    // Follow the backing array edge from obj.
    if obj as usize + 1 >= ctx.fwd_off.len() {
        return None;
    }
    let (start, end) = (
        ctx.fwd_off[obj as usize] as usize,
        ctx.fwd_off[obj as usize + 1] as usize,
    );
    let arr_field_id = ctx.field_id(array_field)?;
    let arr_idx = (start..end)
        .find(|&k| ctx.fwd_field[k] == arr_field_id)
        .map(|k| ctx.fwd_tgt[k])?;
    if arr_idx == u32::MAX || arr_idx as usize + 1 >= ctx.fwd_off.len() {
        return None;
    }
    let (as_, ae) = (
        ctx.fwd_off[arr_idx as usize] as usize,
        ctx.fwd_off[arr_idx as usize + 1] as usize,
    );
    let capacity = ae - as_;
    if capacity == 0 {
        return None;
    }
    let non_null = (as_..ae).filter(|&k| ctx.fwd_tgt[k] != u32::MAX).count();
    Some(non_null as f64 / capacity as f64)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::execute::QueryExecState;
    use crate::query::model::{QueryResult, QueryValue};

    fn pq(q: &crate::query::ast::Query) -> crate::query::plan::QueryPlan {
        crate::query::plan::plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap()
    }
    fn ctx(retained: &[u64]) -> LateCtx<'_> {
        // Dominator/shallow/id_map fields are unread by the retained-join tests;
        // populate with empty slices and an identity IdMap.
        LateCtx {
            retained,
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    static EMPTY_ID_MAP: IdMap<'static> = IdMap { addr_of: &[] };

    fn q_slice(q: &crate::query::ast::Query) -> Vec<crate::query::ast::Query> {
        vec![q.clone(), q.clone()]
    }

    #[test]
    fn root_tag_name_table() {
        use crate::types::heap;
        assert_eq!(root_tag_name(heap::ROOT_SYSTEM_CLASS), "System Class");
        assert_eq!(root_tag_name(heap::ROOT_JNI_GLOBAL), "JNI Global");
        assert_eq!(root_tag_name(heap::ROOT_JNI_LOCAL), "JNI Local");
        assert_eq!(root_tag_name(heap::ROOT_JAVA_FRAME), "Java Frame");
        assert_eq!(root_tag_name(heap::ROOT_NATIVE_STACK), "Native Stack");
        assert_eq!(root_tag_name(heap::ROOT_STICKY_CLASS), "Sticky Class");
        assert_eq!(root_tag_name(heap::ROOT_THREAD_BLOCK), "Thread Block");
        assert_eq!(root_tag_name(heap::ROOT_MONITOR_USED), "Busy Monitor");
        assert_eq!(root_tag_name(heap::ROOT_THREAD_OBJ), "Thread");
        assert_eq!(root_tag_name(heap::ROOT_UNKNOWN), "Unknown");
        // An out-of-range code surfaces the numeric tag, never a silent empty.
        assert_eq!(root_tag_name(0x42), "root tag 66");
    }

    /// A `@GCRootInfo` SELECT projects the root-tag label for a dense index that
    /// is in the gc-root-tags map, and `Null` for a non-root index. `@GCRoots`
    /// returns the same descriptor. Exercises `project_late_row` in analyze mode.
    #[test]
    fn gcroot_attrs_project_from_tag_map() {
        use crate::types::heap;
        let q = crate::query::parse::parse("SELECT @GCRootInfo, @GCRoots FROM C").unwrap();
        let plan = pq(&q);
        assert!(plan.needs.gc_roots, "query must arm needs.gc_roots");
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(3); // a root (Thread)
        carry.push_index(5); // a non-root
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".to_string(), plan, carry);
        let retained = vec![0u64; 10];
        let tags: std::collections::HashMap<u32, u8> =
            [(3u32, heap::ROOT_THREAD_OBJ)].into_iter().collect();
        let base = ctx(&retained);
        let ctx = LateCtx {
            gc_root_tags: &tags,
            ..base
        };
        let out = resume(st, &q_slice(&q), &ctx);
        let r = &out[0];
        // Row order follows carry order (no ORDER BY on a late gc-root attr).
        assert_eq!(r.rows[0][0], QueryValue::Str("Thread".to_string()));
        assert_eq!(r.rows[0][1], QueryValue::Str("Thread".to_string()));
        assert_eq!(r.rows[1][0], QueryValue::Null);
        assert_eq!(r.rows[1][1], QueryValue::Null);
    }

    #[test]
    fn where_root_filters_to_gc_roots_only() {
        // Regression: `WHERE @root` desugared to IS NOT NULL (always true for Bool).
        // The fix desugars to `@root = true`, so only objects in gc_root_tags pass.
        use crate::types::heap;
        let q = crate::query::parse::parse(
            "SELECT @objectId AS id, @root AS is_root FROM C WHERE @root",
        )
        .unwrap();
        let plan = pq(&q);
        assert!(plan.needs.gc_roots, "WHERE @root must set needs.gc_roots");
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(3); // a GC root
        carry.push_index(5); // not a GC root
        carry.push_index(7); // another GC root
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".to_string(), plan, carry);
        let retained = vec![0u64; 10];
        let tags: std::collections::HashMap<u32, u8> =
            [(3u32, heap::ROOT_THREAD_OBJ), (7u32, heap::ROOT_THREAD_OBJ)]
                .into_iter()
                .collect();
        let base = ctx(&retained);
        let ctx = LateCtx {
            gc_root_tags: &tags,
            ..base
        };
        let out = resume(st, &q_slice(&q), &ctx);
        let r = &out[0];
        // Only indices 3 and 7 should appear; index 5 (non-root) must be filtered.
        assert_eq!(
            r.rows.len(),
            2,
            "expected 2 GC-root rows, got {}",
            r.rows.len()
        );
        // Both rows must have is_root = true.
        for row in &r.rows {
            assert_eq!(
                row[1],
                QueryValue::Bool(true),
                "is_root must be true for retained GC roots"
            );
        }
    }

    #[test]
    fn join_retained_projects_and_orders_desc() {
        let q = crate::query::parse::parse(
            "SELECT @objectId, @retainedHeapSize FROM C ORDER BY @retainedHeapSize DESC",
        )
        .unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(42);
        carry.push_index(7);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 100];
            v[42] = 1000;
            v[7] = 5000;
            v
        };
        let out = resume(st, &q_slice(&q), &ctx(&retained));
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.rows[0][0], QueryValue::Int(7));
        assert_eq!(r.rows[0][1], QueryValue::Int(5000));
        assert_eq!(r.rows[1][0], QueryValue::Int(42));
        assert_eq!(r.rows[1][1], QueryValue::Int(1000));
    }

    #[test]
    fn join_retained_filters_where_and_limit() {
        let q = crate::query::parse::parse(
            "SELECT @objectId FROM C WHERE @retainedHeapSize > 1500 ORDER BY @retainedHeapSize DESC LIMIT 1").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        for i in [1u32, 2, 3] {
            carry.push_index(i);
        }
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 10];
            v[1] = 1000;
            v[2] = 2000;
            v[3] = 3000;
            v
        };
        let out = resume(st, &q_slice(&q), &ctx(&retained));
        let r = &out[0];
        assert_eq!(r.row_count, 1);
        assert_eq!(r.rows[0][0], QueryValue::Int(3));
        assert!(r.truncated, "LIMIT cap must set truncated");
    }

    #[test]
    fn finished_and_pending_reassemble_in_slot_order() {
        let q = crate::query::parse::parse("SELECT @retainedHeapSize FROM C").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(5);
        let mut st = QueryExecState::new();
        st.push_finished(
            1,
            QueryResult {
                name: "q_hist".into(),
                oql: String::new(),
                columns: vec![],
                rows: vec![vec![QueryValue::Int(99)]],
                row_count: 1,
                truncated: false,
                error: None,
                note: None,
                viz: None,
                elapsed_ms: None,
            },
        );
        st.push_cross_phase(0, "q_ret".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 10];
            v[5] = 777;
            v
        };
        let out = resume(st, &q_slice(&q), &ctx(&retained));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "q_ret");
        assert_eq!(out[1].name, "q_hist");
    }

    // --- Extra tests (exceed the plan's list) ---

    #[test]
    fn no_where_passes_all() {
        // No WHERE, no ORDER BY, no LIMIT: every carried index is projected.
        let q = crate::query::parse::parse("SELECT @objectId, @retainedHeapSize FROM C").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        for i in [3u32, 8, 1] {
            carry.push_index(i);
        }
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 10];
            v[3] = 30;
            v[8] = 80;
            v[1] = 10;
            v
        };
        let out = resume(st, &q_slice(&q), &ctx(&retained));
        let r = &out[0];
        assert_eq!(r.row_count, 3);
        // Order preserved (push order) since no ORDER BY.
        assert_eq!(r.rows[0][0], QueryValue::Int(3));
        assert_eq!(r.rows[0][1], QueryValue::Int(30));
        assert_eq!(r.rows[1][0], QueryValue::Int(8));
        assert_eq!(r.rows[1][1], QueryValue::Int(80));
        assert_eq!(r.rows[2][0], QueryValue::Int(1));
        assert_eq!(r.rows[2][1], QueryValue::Int(10));
        assert!(!r.truncated);
    }

    #[test]
    fn where_only_filters_on_retained() {
        // WHERE @retainedHeapSize > 100, no ORDER BY: keep only indices above the
        // threshold, preserving push order.
        let q = crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 100")
            .unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        for i in [1u32, 2, 3, 4] {
            carry.push_index(i);
        }
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 10];
            v[1] = 50;
            v[2] = 150;
            v[3] = 100;
            v[4] = 200;
            v
        };
        let out = resume(st, &q_slice(&q), &ctx(&retained));
        let r = &out[0];
        assert_eq!(
            r.row_count, 2,
            "only idx 2 (150) and idx 4 (200) exceed 100"
        );
        assert_eq!(r.rows[0][0], QueryValue::Int(2));
        assert_eq!(r.rows[1][0], QueryValue::Int(4));
        assert!(!r.truncated);
    }

    #[test]
    fn empty_carry_yields_empty_result() {
        let q = crate::query::parse::parse("SELECT @objectId, @retainedHeapSize FROM C").unwrap();
        let plan = pq(&q);
        let carry = crate::query::carry::Carry::index_only(100);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q_empty".to_string(), plan, carry);
        let retained = vec![0u64; 10];
        let out = resume(st, &q_slice(&q), &ctx(&retained));
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.row_count, 0);
        assert!(r.rows.is_empty());
        assert!(!r.truncated);
        assert!(r.error.is_none());
        // Columns are still projected even with no rows.
        assert_eq!(r.columns.len(), 2);
    }
}

#[cfg(test)]
mod classof_late_tests {
    use super::*;
    use crate::query::execute::QueryExecState;
    use crate::query::model::QueryValue;

    static EMPTY_ID_MAP: IdMap<'static> = IdMap { addr_of: &[] };

    fn classof_ctx<'a>(
        retained: &'a [u64],
        class_idx: &'a [u32],
        class_names: &'a [String],
    ) -> LateCtx<'a> {
        LateCtx {
            retained,
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx,
            class_names,
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    #[test]
    fn classof_projects_class_name_in_retained_join() {
        let class_names: Vec<String> = vec!["java.lang.String".into(), "java.lang.Object".into()];
        // Object at dense 0 is a String (row 0), object at dense 1 is an Object (row 1).
        let class_idx = vec![0u32, 1];
        let retained = vec![100u64, 200];
        let ctx = classof_ctx(&retained, &class_idx, &class_names);
        let q = crate::query::parse::parse("SELECT classof(x), @retainedHeapSize FROM C").unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        carry.push_index(1);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".into(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.rows[0][0], QueryValue::Str("java.lang.String".into()));
        assert_eq!(r.rows[0][1], QueryValue::Int(100));
        assert_eq!(r.rows[1][0], QueryValue::Str("java.lang.Object".into()));
        assert_eq!(r.rows[1][1], QueryValue::Int(200));
    }

    #[test]
    fn classof_returns_null_when_class_data_absent() {
        // Empty class_idx: simulates a context without class data threaded in.
        let ctx = classof_ctx(&[500u64], &[], &[]);
        let q = crate::query::parse::parse("SELECT classof(x) FROM C").unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".into(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out[0].rows[0][0], QueryValue::Null);
    }

    #[test]
    fn group_by_classof_sum_retained_aggregates_in_late_phase() {
        // Two classes; three objects (2 String at 100 each, 1 Object at 200).
        // GROUP BY classof(x) should yield two groups with correct SUM values.
        let class_names: Vec<String> = vec!["java.lang.String".into(), "java.lang.Object".into()];
        let class_idx = vec![0u32, 0, 1]; // dense 0,1 = String; dense 2 = Object
        let retained = vec![100u64, 100, 200];
        let ctx = classof_ctx(&retained, &class_idx, &class_names);
        let q = crate::query::parse::parse(
            "SELECT classof(x) AS class, SUM(@retainedHeapSize) AS total \
             FROM C GROUP BY classof(x) ORDER BY total DESC",
        )
        .unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert_eq!(plan.kind, crate::query::plan::StageKind::GroupBy);
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        carry.push_index(1);
        carry.push_index(2);
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q1".into(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.rows.len(), 2, "should have 2 groups");
        // First row (DESC) = String with SUM=200; second = Object with SUM=200.
        // Both SUMs are non-null integers.
        for row in &r.rows {
            assert!(
                matches!(row[1], QueryValue::Int(_)),
                "SUM should be Int, got {:?}",
                row[1]
            );
            assert!(
                matches!(row[0], QueryValue::Str(_)),
                "classof should be Str, got {:?}",
                row[0]
            );
        }
        // DESC order: total[0] >= total[1]
        let s0 = if let QueryValue::Int(n) = r.rows[0][1] {
            n
        } else {
            panic!()
        };
        let s1 = if let QueryValue::Int(n) = r.rows[1][1] {
            n
        } else {
            panic!()
        };
        assert!(s0 >= s1, "should be sorted DESC: {s0} >= {s1}");
        // Verify the SUM values: String total=200, Object total=200 (equal).
        assert_eq!(s0 + s1, 400, "total retained should be 400");
    }
    #[test]
    fn used_heap_size_projects_shallow_in_retained_join() {
        // Three objects: shallow sizes 40, 80, 120.
        let shallow = vec![40u32, 80, 120];
        let retained = vec![40u64, 80, 120];
        let ctx = LateCtx {
            retained: &retained,
            shallow: &shallow,
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let q =
            crate::query::parse::parse("SELECT @usedHeapSize, @retainedHeapSize FROM C").unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        carry.push_index(1);
        carry.push_index(2);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".into(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.rows[0][0], QueryValue::Int(40));
        assert_eq!(r.rows[1][0], QueryValue::Int(80));
        assert_eq!(r.rows[2][0], QueryValue::Int(120));
    }

    #[test]
    fn group_by_sum_used_heap_size_aggregates_in_late_phase() {
        // Two objects with shallow 40 and 80; GROUP BY @retainedHeapSize bucket,
        // SUM(@usedHeapSize) should be non-null.
        let shallow = vec![40u32, 80];
        let retained = vec![40u64, 80];
        let class_names: Vec<String> = vec!["Foo".into()];
        let class_idx = vec![0u32, 0];
        let ctx = LateCtx {
            retained: &retained,
            shallow: &shallow,
            class_idx: &class_idx,
            class_names: &class_names,
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let q = crate::query::parse::parse(
            "SELECT classof(x) AS c, SUM(@usedHeapSize) AS sh FROM C GROUP BY classof(x) ORDER BY sh DESC",
        ).unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert_eq!(plan.kind, crate::query::plan::StageKind::GroupBy);
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        carry.push_index(1);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".into(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.rows.len(), 1, "one group (all Foo)");
        assert_eq!(
            r.rows[0][1],
            QueryValue::Int(120),
            "SUM(@usedHeapSize) = 40+80 = 120"
        );
    }

    #[test]
    fn group_by_having_filters_groups_in_late_phase() {
        // Two objects: String (retained=100, shallow=40) and Object (retained=200, shallow=80).
        // HAVING SUM(@retainedHeapSize) > 150 should keep only the Object group.
        let class_names: Vec<String> = vec!["java.lang.String".into(), "java.lang.Object".into()];
        let class_idx = vec![0u32, 1]; // dense 0=String, dense 1=Object
        let retained = vec![100u64, 200];
        let ctx = classof_ctx(&retained, &class_idx, &class_names);
        let q = crate::query::parse::parse(
            "SELECT classof(x) AS c, SUM(@retainedHeapSize) AS ret \
             FROM C GROUP BY classof(x) HAVING ret > 150",
        )
        .unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert_eq!(plan.kind, crate::query::plan::StageKind::GroupBy);
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        carry.push_index(1);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q1".into(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(
            r.rows.len(),
            1,
            "HAVING should keep only Object group (ret=200 > 150)"
        );
        assert_eq!(r.rows[0][0], QueryValue::Str("java.lang.Object".into()));
        assert_eq!(r.rows[0][1], QueryValue::Int(200));
    }
}

#[cfg(test)]
mod dom_ctx_tests {
    use super::*;
    /// Dominator tree: 0->{1,2}, 1->{3}. CSR dc_off=[0,2,3,3,3], dc_tgt=[1,2,3].
    #[allow(clippy::type_complexity)]
    pub(super) fn tiny_ctx_parts() -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u64>, Vec<u32>) {
        (
            vec![u32::MAX, 0, 0, 1],
            vec![0u32, 2, 3, 3, 3],
            vec![1u32, 2, 3],
            vec![100u64, 40, 10, 20],
            vec![10u32, 10, 10, 20],
        )
    }
    #[test]
    fn late_ctx_exposes_dominator_fields() {
        let (idom, dc_off, dc_tgt, retained, shallow) = tiny_ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        assert_eq!(ctx.dc_off.len(), 5);
        assert_eq!(ctx.id_map.to_addr(0), id_map.to_addr(0));
    }
}

#[cfg(test)]
mod dom_run_tests {
    use super::*;

    #[allow(clippy::type_complexity)]
    fn ctx_parts() -> (Vec<u32>, Vec<u32>, Vec<u32>, Vec<u64>, Vec<u32>) {
        super::dom_ctx_tests::tiny_ctx_parts()
    }

    fn pq(q: &crate::query::ast::Query) -> crate::query::plan::QueryPlan {
        crate::query::plan::plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap()
    }

    #[test]
    fn dominator_children_emits_direct_children() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        assert_eq!(
            run_dominator_children(&[0u32], usize::MAX, &ctx),
            vec![1u32, 2]
        );
        assert_eq!(
            run_dominator_children(&[1u32], usize::MAX, &ctx),
            vec![3u32]
        );
        assert!(run_dominator_children(&[2u32], usize::MAX, &ctx).is_empty());
    }
    #[test]
    fn dominator_children_respects_cap() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        assert_eq!(run_dominator_children(&[0u32], 1, &ctx).len(), 1);
    }
    #[test]
    fn dominator_of_emits_idom() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        // idom = [MAX,0,0,1]: node 3's idom is 1, node 1's idom is 0, root 0 yields nothing.
        assert_eq!(run_dominator_of(&[3u32], &ctx), vec![1u32]);
        assert_eq!(run_dominator_of(&[1u32, 2u32], &ctx), vec![0u32, 0u32]);
        assert!(run_dominator_of(&[0u32], &ctx).is_empty());
    }
    #[test]
    fn retained_set_emits_bounded_closure() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let (mut set, truncated) = run_retained_set(&[0u32], usize::MAX, &ctx);
        set.sort_unstable();
        assert_eq!(set, vec![0u32, 1, 2, 3]);
        assert!(!truncated);
    }
    #[test]
    fn retained_set_overflow_marks_truncated() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let (set, truncated) = run_retained_set(&[0u32], 2, &ctx);
        assert_eq!(set.len(), 2);
        assert!(truncated);
    }
    #[test]
    fn retained_set_dedups_shared_roots() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let (mut set, _t) = run_retained_set(&[1u32, 0u32], usize::MAX, &ctx);
        set.sort_unstable();
        assert_eq!(set, vec![0u32, 1, 2, 3]);
    }

    #[test]
    fn retained_set_per_seed_limit_zero_not_truncated() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };

        let (pairs, truncated) = run_retained_set_per_seed(&[0u32], 0, &ctx);
        assert!(pairs.is_empty(), "LIMIT 0 should produce no retained pairs");
        assert!(!truncated, "LIMIT 0 must not set truncated (OQL-4)");
    }

    #[test]
    fn resume_dominator_children_builds_rows() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let q = crate::query::parse::parse("SELECT dominators(s) FROM C s").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(0);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q_dom".to_string(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert_eq!(r.row_count, 2, "node 0 has children {{1,2}}");
        assert_eq!(r.columns.len(), 1);
        assert!(r.error.is_none());
    }

    #[test]
    fn resume_dominator_of_builds_single_row() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let q = crate::query::parse::parse("SELECT dominatorof(s) FROM C s").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(3);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q_domof".to_string(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert_eq!(r.row_count, 1, "node 3's idom is node 1");
    }

    #[test]
    fn resume_retained_set_builds_closure_rows() {
        let (idom, dc_off, dc_tgt, retained, shallow) = ctx_parts();
        let id_map = IdMap::identity(4);
        let ctx = LateCtx {
            retained: &retained,
            idom: &idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &shallow,
            id_map: &id_map,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };
        let q = crate::query::parse::parse("SELECT s AS RETAINED SET FROM C s").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(0);
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q_rset".to_string(), plan, carry);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert_eq!(r.row_count, 4, "closure of node 0 is {{0,1,2,3}}");
    }
}

#[cfg(test)]
mod refwalk_tests {
    use super::*;

    /// Build a LateCtx over a tiny forward-ref graph. Field names are interned
    /// by position: `field_names[id]` is the name of edge-field id `id`.
    fn fwd_ctx<'a>(
        fwd_off: &'a [u32],
        fwd_tgt: &'a [u32],
        fwd_field: &'a [u32],
        field_names: &'a [String],
        id_map: &'a IdMap<'a>,
    ) -> LateCtx<'a> {
        LateCtx {
            retained: &[],
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map,
            fwd_off,
            fwd_tgt,
            fwd_field,
            field_names,
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    /// Like `fwd_ctx`, but with a caller-supplied tail-scalar table so the
    /// RefWalkResolve projection tests can join the walked-to dense index against
    /// a captured tail value.
    #[allow(clippy::too_many_arguments)]
    fn fwd_ctx_tails<'a>(
        fwd_off: &'a [u32],
        fwd_tgt: &'a [u32],
        fwd_field: &'a [u32],
        field_names: &'a [String],
        id_map: &'a IdMap<'a>,
        tails: &'a std::collections::HashMap<u64, QueryValue>,
    ) -> LateCtx<'a> {
        LateCtx {
            retained: &[],
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map,
            fwd_off,
            fwd_tgt,
            fwd_field,
            field_names,
            refwalk_tails: tails,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    #[test]
    fn field_id_interns_by_position() {
        let names = vec!["parent".to_string(), "next".to_string()];
        let id_map = IdMap::identity(0);
        let ctx = fwd_ctx(&[], &[], &[], &names, &id_map);
        assert_eq!(ctx.field_id("parent"), Some(0));
        assert_eq!(ctx.field_id("next"), Some(1));
        assert_eq!(ctx.field_id("missing"), None);
    }

    #[test]
    fn resolve_hop_follows_named_field() {
        // node 0 --"parent"--> 2 ; node 1 --"parent"--> 2. CSR: each of 0,1 has
        // one out-edge; nodes 2,3 have none. fwd_off len = n+1 = 5.
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(4);
        let ctx = fwd_ctx(
            &[0, 1, 2, 2, 2], // out-edge ranges for nodes 0..3
            &[2, 2],          // targets
            &[0, 0],          // both edges are field "parent" (id 0)
            &names,
            &id_map,
        );
        assert_eq!(resolve_hop(&[0, 1], "parent", &ctx), vec![2, 2]);
    }

    #[test]
    fn resolve_hop_filters_by_field_name() {
        // node 0 has two out-edges: --"parent"--> 5, --"next"--> 9.
        let names = vec!["parent".to_string(), "next".to_string()];
        let id_map = IdMap::identity(10);
        let ctx = fwd_ctx(
            &[0, 2, 2], // node 0 -> edges [0,2); node 1 -> none
            &[5, 9],
            &[0, 1], // parent, next
            &names,
            &id_map,
        );
        assert_eq!(resolve_hop(&[0], "parent", &ctx), vec![5]);
        assert_eq!(resolve_hop(&[0], "next", &ctx), vec![9]);
        // Unknown field name yields nothing (no crash).
        assert!(resolve_hop(&[0], "bogus", &ctx).is_empty());
    }

    #[test]
    fn resolve_hop_empty_csr_is_noop() {
        // The production default: RefWalk not threaded, all slices empty.
        let names: Vec<String> = Vec::new();
        let id_map = IdMap::identity(0);
        let ctx = fwd_ctx(&[], &[], &[], &names, &id_map);
        assert!(resolve_hop(&[0, 1, 2], "parent", &ctx).is_empty());
    }

    #[test]
    fn walk_refpath_folds_two_hops() {
        // 0 --"parent"--> 1 --"parent"--> 2 (chain). Two-hop walk from 0 -> [2].
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(3);
        let ctx = fwd_ctx(
            &[0, 1, 2, 2], // node0->[0,1) node1->[1,2) node2->none
            &[1, 2],
            &[0, 0],
            &names,
            &id_map,
        );
        let hops = vec!["parent".to_string(), "parent".to_string()];
        assert_eq!(walk_refpath(&[0], &hops, &ctx), vec![2]);
    }

    #[test]
    fn walk_refpath_empty_hops_returns_seeds() {
        let names: Vec<String> = Vec::new();
        let id_map = IdMap::identity(0);
        let ctx = fwd_ctx(&[], &[], &[], &names, &id_map);
        assert_eq!(walk_refpath(&[3, 4], &[], &ctx), vec![3, 4]);
    }

    #[test]
    fn walk_refpath_dead_end_yields_empty() {
        // 0 --"parent"--> 1, but 1 has no "parent" edge: second hop is empty.
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(2);
        let ctx = fwd_ctx(&[0, 1, 1], &[1], &[0], &names, &id_map);
        let hops = vec!["parent".to_string(), "parent".to_string()];
        assert!(walk_refpath(&[0], &hops, &ctx).is_empty());
    }

    // --- RefWalkResolve end-to-end projection (Task 4) ---

    use crate::query::execute::QueryExecState;

    fn pq(q: &crate::query::ast::Query) -> crate::query::plan::QueryPlan {
        crate::query::plan::plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap()
    }

    /// Build a QueryExecState with one carried seed frontier for `oql`, seeded
    /// with the given dense indices.
    fn refwalk_state(oql: &str, seeds: &[u32]) -> (QueryExecState, crate::query::ast::Query) {
        let q = crate::query::parse::parse(oql).unwrap();
        let plan = pq(&q);
        assert!(plan.needs.ref_walk, "query must arm ref_walk: {oql}");
        let mut carry = crate::query::carry::Carry::index_only(1000);
        for &s in seeds {
            carry.push_index(s);
        }
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q_rw".to_string(), plan, carry);
        (st, q)
    }

    #[test]
    fn refwalk_resolve_projects_primitive_tail() {
        // SELECT x.parent.name FROM C x — one hop "parent", tail field "name".
        // seed 0 --parent--> 3; tail table maps 3 -> Int(42).
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(4);
        let mut tails = std::collections::HashMap::new();
        tails.insert(
            crate::query::refwalk::tail_key(3, crate::query::refwalk::field_kind("name")),
            QueryValue::Int(42),
        );
        let ctx = fwd_ctx_tails(
            &[0, 1, 1, 1, 1], // node 0 -> edge [0,1); nodes 1..3 none
            &[3],
            &[0],
            &names,
            &id_map,
            &tails,
        );
        let (st, q) = refwalk_state("SELECT x.parent.name FROM C x", &[0]);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 1, "one seed → one resolved row");
        assert_eq!(r.rows[0][0], QueryValue::Int(42), "tail scalar projected");
    }

    #[test]
    fn refwalk_resolve_dead_end_yields_null() {
        // seed 0 has NO "parent" edge → the walk resolves to nothing. Per spec a
        // dead-end projects Null (the row is kept, cell is Null).
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(2);
        let tails = std::collections::HashMap::new();
        let ctx = fwd_ctx_tails(&[0, 0, 0], &[], &[], &names, &id_map, &tails);
        let (st, q) = refwalk_state("SELECT x.parent.name FROM C x", &[0]);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        assert_eq!(r.rows[0][0], QueryValue::Null, "dead-end tail is Null");
    }

    #[test]
    fn refwalk_resolve_empty_carry_is_empty() {
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(1);
        let tails = std::collections::HashMap::new();
        let ctx = fwd_ctx_tails(&[0, 0], &[], &[], &names, &id_map, &tails);
        let (st, q) = refwalk_state("SELECT x.parent.name FROM C x", &[]);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        assert_eq!(r.row_count, 0);
    }

    #[test]
    fn refwalk_resolve_object_ref_tail_is_null_with_note() {
        // Resolved target 3 has NO captured tail (object-ref tail, not decoded):
        // the cell is Null and the result carries an advisory note.
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(4);
        let tails = std::collections::HashMap::new(); // no tail captured for 3
        let ctx = fwd_ctx_tails(&[0, 1, 1, 1, 1], &[3], &[0], &names, &id_map, &tails);
        let (st, q) = refwalk_state("SELECT x.parent.name FROM C x", &[0]);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        assert_eq!(r.rows[0][0], QueryValue::Null);
        assert!(
            r.note.is_some(),
            "object-ref/absent tail should attach a note"
        );
    }

    #[test]
    fn refwalk_resolve_predicate_critical_filters_by_tail() {
        // SELECT x.parent.hash FROM C x WHERE x.parent.hash > 100.
        // seed 0 --parent--> 3 (hash 150, passes); seed 1 --parent--> 4 (hash 50,
        // filtered out). Only the passing seed's row is emitted.
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(5);
        let mut tails = std::collections::HashMap::new();
        tails.insert(
            crate::query::refwalk::tail_key(3, crate::query::refwalk::field_kind("hash")),
            QueryValue::Int(150),
        );
        tails.insert(
            crate::query::refwalk::tail_key(4, crate::query::refwalk::field_kind("hash")),
            QueryValue::Int(50),
        );
        let ctx = fwd_ctx_tails(
            // node0->[0,1)=3, node1->[1,2)=4; nodes 2..4 none
            &[0, 1, 2, 2, 2, 2],
            &[3, 4],
            &[0, 0],
            &names,
            &id_map,
            &tails,
        );
        let (st, q) = refwalk_state(
            "SELECT x.parent.hash FROM C x WHERE x.parent.hash > 100",
            &[0, 1],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 1, "only the seed whose tail > 100 survives");
        assert_eq!(r.rows[0][0], QueryValue::Int(150));
    }

    #[test]
    fn refwalk_resolve_identity_tail_projects_object_id() {
        // A `@objectId` tail is answered directly from the resolved dense index —
        // no scan-captured value needed. (The parser can't emit @-tails via
        // RefPath today, but project_tail supports it for forward-compat.)
        let names = vec!["parent".to_string()];
        let id_map = IdMap::identity(4);
        let tails = std::collections::HashMap::new();
        let ctx = fwd_ctx_tails(&[0, 1, 1, 1, 1], &[3], &[0], &names, &id_map, &tails);
        // Drive project_tail directly (no OQL surface for @-tails yet).
        let mut note = None;
        assert_eq!(
            project_tail(&Attr::ObjectId, 3, &ctx, &mut note),
            Some(QueryValue::Int(3))
        );
        assert!(note.is_none(), "identity tail needs no note");
    }

    // --- LIKE / NOT LIKE on RefPath string tail ---

    #[test]
    fn refwalk_like_on_string_tail_matches_correctly() {
        // SELECT x.parent.name FROM C x WHERE x.parent.name LIKE "foo.*"
        // seed 0 --parent--> 3 (name "foobar", matches); seed 1 --parent--> 4
        // (name "bar", doesn't match). Only seed 0's row survives the filter.
        // 0 --parent--> 3 --name--> 5 ("foobar"); 1 --parent--> 4 --name--> 6 ("bar").
        let names = vec!["parent".to_string(), "name".to_string()];
        let id_map = IdMap::identity(7);
        let sv: std::collections::HashMap<u32, String> =
            [(5, "foobar".to_string()), (6, "bar".to_string())].into();
        let mut tails = std::collections::HashMap::new();
        tails.insert(
            crate::query::refwalk::tail_key(3, crate::query::refwalk::field_kind("name")),
            QueryValue::Str("foobar".to_string()),
        );
        tails.insert(
            crate::query::refwalk::tail_key(4, crate::query::refwalk::field_kind("name")),
            QueryValue::Str("bar".to_string()),
        );
        let mut ctx = fwd_ctx_tails(
            &[0, 1, 2, 2, 3, 4, 4, 4],
            &[3, 4, 5, 6],
            &[0, 0, 1, 1],
            &names,
            &id_map,
            &tails,
        );
        ctx.string_values = &sv;
        let (st, q) = refwalk_state(
            "SELECT x.parent.name FROM C x WHERE x.parent.name LIKE \"foo.*\"",
            &[0, 1],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(
            r.row_count, 1,
            "only seed 0 (name 'foobar') matches LIKE 'foo.*'"
        );
        assert_eq!(r.rows[0][0], QueryValue::Str("foobar".to_string()));
    }

    #[test]
    fn refwalk_not_like_on_string_tail_negates_correctly() {
        // SELECT x.parent.name FROM C x WHERE x.parent.name NOT LIKE "foo.*"
        // seed 0 -> name "foobar" (filtered out); seed 1 -> name "bar" (survives).
        // 0 --parent--> 3 --name--> 5 ("foobar"); 1 --parent--> 4 --name--> 6 ("bar").
        let names = vec!["parent".to_string(), "name".to_string()];
        let id_map = IdMap::identity(7);
        let sv: std::collections::HashMap<u32, String> =
            [(5, "foobar".to_string()), (6, "bar".to_string())].into();
        let mut tails = std::collections::HashMap::new();
        tails.insert(
            crate::query::refwalk::tail_key(3, crate::query::refwalk::field_kind("name")),
            QueryValue::Str("foobar".to_string()),
        );
        tails.insert(
            crate::query::refwalk::tail_key(4, crate::query::refwalk::field_kind("name")),
            QueryValue::Str("bar".to_string()),
        );
        let mut ctx = fwd_ctx_tails(
            &[0, 1, 2, 2, 3, 4, 4, 4],
            &[3, 4, 5, 6],
            &[0, 0, 1, 1],
            &names,
            &id_map,
            &tails,
        );
        ctx.string_values = &sv;
        let (st, q) = refwalk_state(
            "SELECT x.parent.name FROM C x WHERE x.parent.name NOT LIKE \"foo.*\"",
            &[0, 1],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(
            r.row_count, 1,
            "only seed 1 (name 'bar') passes NOT LIKE 'foo.*'"
        );
        assert_eq!(r.rows[0][0], QueryValue::Str("bar".to_string()));
    }
}

#[cfg(test)]
mod edge_tests {
    use super::*;
    use crate::query::retained_edges::{RetainedEdges, RetainedEdgesBuilder};

    static EMPTY_ID_MAP: IdMap<'static> = IdMap { addr_of: &[] };

    /// Build a LateCtx wired for edge lookups: an inbound CSR (`in_off`/`in_tgt`)
    /// and an optional retained forward-edge store. All other fields are empty.
    fn edge_ctx<'a>(
        in_off: &'a [u32],
        in_tgt: &'a [u32],
        retained_edges: Option<&'a RetainedEdges>,
    ) -> LateCtx<'a> {
        LateCtx {
            retained: &[],
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off,
            in_tgt,
            retained_edges,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    // ---------- edge_lookup ----------

    #[test]
    fn edge_lookup_inbound_returns_sources() {
        // Inbound CSR sized for nodes 0..=5. Node 5's referrers are [2,3].
        // in_off has len n+1 = 7; in_off[5]..in_off[6] = [0,2) into in_tgt.
        let in_off = [0u32, 0, 0, 0, 0, 0, 2];
        let in_tgt = [2u32, 3];
        let ctx = edge_ctx(&in_off, &in_tgt, None);
        assert_eq!(edge_lookup(&[5], EdgeDir::Inbound, &ctx), vec![2, 3]);
    }

    #[test]
    fn edge_lookup_inbound_empty_for_leaf() {
        // Node 0 has no referrers: in_off[0]..in_off[1] is empty.
        let in_off = [0u32, 0, 2];
        let in_tgt = [7u32, 9];
        let ctx = edge_ctx(&in_off, &in_tgt, None);
        assert!(edge_lookup(&[0], EdgeDir::Inbound, &ctx).is_empty());
        // Node 1 does have referrers [7,9].
        assert_eq!(edge_lookup(&[1], EdgeDir::Inbound, &ctx), vec![7, 9]);
    }

    #[test]
    fn edge_lookup_inbound_out_of_range_is_empty() {
        // A row beyond the CSR length must not panic — it yields nothing.
        let in_off = [0u32, 1, 1];
        let in_tgt = [4u32];
        let ctx = edge_ctx(&in_off, &in_tgt, None);
        assert!(edge_lookup(&[99], EdgeDir::Inbound, &ctx).is_empty());
        // Empty inbound CSR is also a no-op.
        let empty = edge_ctx(&[], &[], None);
        assert!(edge_lookup(&[0, 1], EdgeDir::Inbound, &empty).is_empty());
    }

    #[test]
    fn edge_lookup_outbound_uses_retained_edges() {
        let mut b = RetainedEdgesBuilder::new();
        b.push_row(0, &[3, 7]);
        let re = b.finish();
        let ctx = edge_ctx(&[], &[], Some(&re));
        assert_eq!(edge_lookup(&[0], EdgeDir::Outbound, &ctx), vec![3, 7]);
    }

    #[test]
    fn edge_lookup_outbound_none_store_is_empty() {
        let ctx = edge_ctx(&[], &[], None);
        assert!(edge_lookup(&[0, 1, 2], EdgeDir::Outbound, &ctx).is_empty());
    }

    #[test]
    fn edge_lookup_multi_row_concatenates() {
        // Node 1 referrers [4]; node 2 referrers [5,6]. Two rows concatenate.
        let in_off = [0u32, 0, 1, 3];
        let in_tgt = [4u32, 5, 6];
        let ctx = edge_ctx(&in_off, &in_tgt, None);
        assert_eq!(edge_lookup(&[1, 2], EdgeDir::Inbound, &ctx), vec![4, 5, 6]);
    }

    #[test]
    fn edge_lookup_outbound_multi_row_concatenates() {
        let mut b = RetainedEdgesBuilder::new();
        b.push_row(0, &[1, 2]);
        b.push_row(1, &[3]);
        let re = b.finish();
        let ctx = edge_ctx(&[], &[], Some(&re));
        assert_eq!(edge_lookup(&[0, 1], EdgeDir::Outbound, &ctx), vec![1, 2, 3]);
    }

    // ---------- bounded_path ----------

    /// Line graph 0->1->2->...->n (each node points to its successor).
    fn line_graph(n: u32) -> RetainedEdges {
        let mut b = RetainedEdgesBuilder::new();
        for i in 0..n {
            b.push_row(i, &[i + 1]);
        }
        b.finish()
    }

    #[test]
    fn bounded_path_respects_depth_cap() {
        let re = line_graph(60);
        let ctx = edge_ctx(&[], &[], Some(&re));
        let (reached, capped) = bounded_path(0, &[], 3, &ctx);
        assert!(!capped);
        // At most seed + 3 hops = {0,1,2,3}.
        assert!(reached.len() <= 4, "reached too far: {reached:?}");
        let mut sorted = reached.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
        assert!(
            !reached.contains(&50),
            "must not reach a far node at depth 3"
        );
    }

    #[test]
    fn bounded_path_frontier_capped() {
        // One node fans out to > PATH_FRONTIER_CAP targets.
        let mut b = RetainedEdgesBuilder::new();
        let targets: Vec<u32> = (1..=(PATH_FRONTIER_CAP as u32 + 100)).collect();
        b.push_row(0, &targets);
        let re = b.finish();
        let ctx = edge_ctx(&[], &[], Some(&re));
        let (_reached, capped) = bounded_path(0, &[], 5, &ctx);
        assert!(capped, "fan-out beyond PATH_FRONTIER_CAP must set capped");
    }

    #[test]
    fn bounded_path_none_store_returns_seed_only() {
        let ctx = edge_ctx(&[], &[], None);
        let (reached, capped) = bounded_path(0, &[], 10, &ctx);
        assert_eq!(reached, vec![0]);
        assert!(!capped);
    }

    #[test]
    fn bounded_path_early_stop_on_target() {
        let re = line_graph(10);
        let ctx = edge_ctx(&[], &[], Some(&re));
        let (reached, capped) = bounded_path(0, &[2], 10, &ctx);
        assert!(!capped);
        assert!(reached.contains(&2), "must reach the target node 2");
        // Early exit: expansion stops once 2 is reached, so 3 is not visited.
        assert!(
            !reached.contains(&3),
            "must not expand past the target: {reached:?}"
        );
    }

    #[test]
    fn bounded_path_seed_is_target_returns_seed_only() {
        let re = line_graph(10);
        let ctx = edge_ctx(&[], &[], Some(&re));
        let (reached, capped) = bounded_path(0, &[0], 10, &ctx);
        assert_eq!(reached, vec![0], "seed already a target: no expansion");
        assert!(!capped);
    }

    #[test]
    fn bounded_path_dedups_reached() {
        // Diamond: 0->{1,2}, 1->{3}, 2->{3}. Node 3 is reachable via two paths
        // but must appear once in reached.
        let mut b = RetainedEdgesBuilder::new();
        b.push_row(0, &[1, 2]);
        b.push_row(1, &[3]);
        b.push_row(2, &[3]);
        let re = b.finish();
        let ctx = edge_ctx(&[], &[], Some(&re));
        let (reached, _capped) = bounded_path(0, &[], 5, &ctx);
        let threes = reached.iter().filter(|&&r| r == 3).count();
        assert_eq!(threes, 1, "node 3 deduped: {reached:?}");
        let mut sorted = reached.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
    }

    #[test]
    fn bounded_path_zero_depth_returns_seed_only() {
        let re = line_graph(10);
        let ctx = edge_ctx(&[], &[], Some(&re));
        let (reached, capped) = bounded_path(0, &[], 0, &ctx);
        assert_eq!(reached, vec![0], "depth_cap 0 walks no edges");
        assert!(!capped);
    }

    // ---------- run_entry wiring ----------

    #[test]
    fn resume_bounded_path_builds_rows() {
        // path(s, ...) plans a BoundedPath op; wire it through resume() end to end.
        let re = line_graph(5);
        let ctx = edge_ctx(&[], &[], Some(&re));
        let plan = crate::query::plan::QueryPlan {
            late_ops: vec![StageOp::BoundedPath { depth_cap: 2 }],
            ..Default::default()
        };
        let q = crate::query::parse::parse("SELECT * FROM C s").unwrap();
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_path".to_string(), plan, {
            let mut c = crate::query::carry::Carry::index_only(100);
            c.push_index(0);
            c
        });
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        // Seed 0 with depth 2 reaches {0,1,2} in a line graph.
        assert_eq!(r.row_count, 3, "bounded walk of depth 2 from 0 → {{0,1,2}}");
    }

    #[test]
    fn resume_edge_lookup_inbound_builds_rows() {
        // @inbounds plans an EdgeLookup{Inbound}; wire through resume().
        let in_off = [0u32, 0, 0, 0, 0, 0, 2];
        let in_tgt = [2u32, 3];
        let ctx = edge_ctx(&in_off, &in_tgt, None);
        let plan = crate::query::plan::QueryPlan {
            late_ops: vec![StageOp::EdgeLookup {
                dir: EdgeDir::Inbound,
            }],
            ..Default::default()
        };
        let q = crate::query::parse::parse("SELECT * FROM C s").unwrap();
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_in".to_string(), plan, {
            let mut c = crate::query::carry::Carry::index_only(100);
            c.push_index(5);
            c
        });
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 2, "node 5's referrers are {{2,3}}");
    }
}

#[cfg(test)]
mod tostring_tests {
    use super::*;
    use crate::query::execute::QueryExecState;

    static EMPTY_ID_MAP: IdMap<'static> = IdMap { addr_of: &[] };

    /// Build a LateCtx with a caller-supplied string-values map.
    fn string_ctx<'a>(sv: &'a std::collections::HashMap<u32, String>) -> LateCtx<'a> {
        LateCtx {
            retained: &[],
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: sv,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    fn pq(q: &crate::query::ast::Query) -> crate::query::plan::QueryPlan {
        crate::query::plan::plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap()
    }

    /// Helper: build a QueryExecState with one `ResolveStringValues` pending entry
    /// carrying the given dense indices.
    fn string_state(oql: &str, seeds: &[u32]) -> (QueryExecState, crate::query::ast::Query) {
        let q = crate::query::parse::parse(oql).unwrap();
        let plan = pq(&q);
        assert!(
            plan.needs.string_values,
            "query must arm string_values for this test: {oql}"
        );
        let mut carry = crate::query::carry::Carry::index_only(1000);
        for &s in seeds {
            carry.push_index(s);
        }
        let mut st = QueryExecState::new();
        st.push_cross_phase(0, "q_sv".to_string(), plan, carry);
        (st, q)
    }

    #[test]
    fn string_values_rows_projects_decoded_text() {
        // dense 0 → "hello", dense 1 → "world". SELECT toString(s).
        let mut sv = std::collections::HashMap::new();
        sv.insert(0u32, "hello".to_string());
        sv.insert(1u32, "world".to_string());
        let ctx = string_ctx(&sv);

        let (st, q) = string_state("SELECT toString(s) FROM java.lang.String s", &[0, 1]);
        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 2);
        assert_eq!(
            r.rows[0][0],
            crate::query::model::QueryValue::Str("hello".to_string())
        );
        assert_eq!(
            r.rows[1][0],
            crate::query::model::QueryValue::Str("world".to_string())
        );
    }

    #[test]
    fn string_values_rows_uncaptured_is_null() {
        // dense 0 is NOT in the string-values map (cap overflow or absent).
        let sv: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let ctx = string_ctx(&sv);

        let (st, q) = string_state("SELECT toString(s) FROM java.lang.String s", &[0]);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        // An uncaptured String still produces a row with a Null cell (not an error).
        assert_eq!(r.row_count, 1, "uncaptured String must still produce a row");
        assert_eq!(r.rows[0][0], crate::query::model::QueryValue::Null);
    }

    #[test]
    fn string_values_rows_empty_carry_is_empty() {
        let sv: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let ctx = string_ctx(&sv);

        let (st, q) = string_state("SELECT toString(s) FROM java.lang.String s", &[]);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        assert_eq!(r.row_count, 0);
    }

    #[test]
    fn string_values_where_like_filters() {
        // dense 0 → "java.lang.String", dense 1 → "hello". Filter: LIKE "java\..*".
        // Only dense 0 should survive.
        let mut sv = std::collections::HashMap::new();
        sv.insert(0u32, "java.lang.String".to_string());
        sv.insert(1u32, "hello".to_string());
        let ctx = string_ctx(&sv);

        let (st, q) = string_state(
            r#"SELECT toString(s) FROM java.lang.String s WHERE toString(s) LIKE "java\..*""#,
            &[0, 1],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(
            r.row_count, 1,
            "only the java.lang.String value should pass"
        );
        assert_eq!(
            r.rows[0][0],
            crate::query::model::QueryValue::Str("java.lang.String".to_string())
        );
    }

    #[test]
    fn string_values_where_not_like_inverts() {
        // dense 0 → "java.lang.Object", dense 1 → "hello".
        // NOT LIKE "java\..*" passes only "hello".
        let mut sv = std::collections::HashMap::new();
        sv.insert(0u32, "java.lang.Object".to_string());
        sv.insert(1u32, "hello".to_string());
        let ctx = string_ctx(&sv);

        let (st, q) = string_state(
            r#"SELECT toString(s) FROM java.lang.String s WHERE toString(s) NOT LIKE "java\..*""#,
            &[0, 1],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 1, "only 'hello' passes NOT LIKE 'java\\..*'");
        assert_eq!(
            r.rows[0][0],
            crate::query::model::QueryValue::Str("hello".to_string())
        );
    }

    #[test]
    fn string_values_limit_is_applied() {
        let mut sv = std::collections::HashMap::new();
        for i in 0u32..10 {
            sv.insert(i, format!("s{i}"));
        }
        let ctx = string_ctx(&sv);

        let (st, q) = string_state(
            "SELECT toString(s) FROM java.lang.String s LIMIT 3",
            &(0u32..10).collect::<Vec<_>>(),
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        assert_eq!(r.row_count, 3, "LIMIT 3 must cap at 3 rows");
        assert!(r.truncated, "exceeding LIMIT must mark truncated");
    }

    #[test]
    fn string_values_substring_start_zero_is_clamped() {
        let mut sv = std::collections::HashMap::new();
        sv.insert(0u32, "hello".to_string());
        let ctx = string_ctx(&sv);

        let (st, q) = string_state(
            "SELECT SUBSTRING(toString(s), 0, 3) FROM java.lang.String s",
            &[0],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 1);
        assert_eq!(
            r.rows[0][0],
            crate::query::model::QueryValue::Str("hel".to_string())
        );
    }

    #[test]
    fn string_values_substring_negative_start_is_clamped() {
        let mut sv = std::collections::HashMap::new();
        sv.insert(0u32, "hello".to_string());
        let ctx = string_ctx(&sv);

        let (st, q) = string_state(
            "SELECT SUBSTRING(toString(s), -1, 3) FROM java.lang.String s",
            &[0],
        );
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 1);
        assert_eq!(
            r.rows[0][0],
            crate::query::model::QueryValue::Str("hel".to_string())
        );
    }

    #[test]
    fn string_values_capture_truncated_sets_result_truncated() {
        // When the string-capture table overflowed during the scan,
        // ctx.string_values_truncated is true. The result must surface this
        // as QueryResult.truncated even when LIMIT is not hit, so the caller
        // knows the results are partial.
        let mut sv = std::collections::HashMap::new();
        sv.insert(0u32, "hello".to_string());
        // Build ctx with string_values_truncated = true to simulate cap overflow.
        let ctx = LateCtx {
            retained: &[],
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &sv,
            string_values_truncated: true,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };

        let (st, q) = string_state("SELECT toString(s) FROM java.lang.String s", &[0]);
        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none());
        assert_eq!(r.row_count, 1, "one seed still produces one row");
        assert!(
            r.truncated,
            "cap-overflow during scan must set QueryResult.truncated"
        );
    }
}

#[cfg(test)]
mod arith_late_tests {
    //! Unit tests for the late-phase arithmetic-expression evaluator introduced in
    //! Task 6. These tests cover:
    //!   - Case A: arithmetic on the RHS only (literal-only RHS folds at late time)
    //!   - Case B: arithmetic on the LHS (the late attr is buried inside a Binary)
    //!   - RHS containing a non-late Attr (yields Null → comparison false, no panic)
    //!   - Non-arithmetic queries still work exactly as before (regression guard)
    //!   - Detector widening: `has_to_string_pred` finds the late attr when buried
    //!     inside a Binary/Unary expression.

    use super::*;
    use crate::query::ast::{ArithOp, Attr, CompareOp, Expr, Predicate, Value};
    use crate::query::model::QueryValue;

    // ── cmp_late_qv (QueryValue vs QueryValue comparator) ────────────────────

    /// Int vs Int ordered compare.
    #[test]
    fn cmp_late_qv_int_gt() {
        assert!(cmp_late_qv(
            &QueryValue::Int(101),
            CompareOp::Gt,
            &QueryValue::Int(100),
            &std::collections::HashMap::new()
        ));
        assert!(!cmp_late_qv(
            &QueryValue::Int(99),
            CompareOp::Gt,
            &QueryValue::Int(100),
            &std::collections::HashMap::new()
        ));
    }

    /// Int vs Float cross-type compare.
    #[test]
    fn cmp_late_qv_int_vs_float() {
        assert!(cmp_late_qv(
            &QueryValue::Int(3),
            CompareOp::Lt,
            &QueryValue::Float(3.5),
            &std::collections::HashMap::new()
        ));
        assert!(!cmp_late_qv(
            &QueryValue::Int(4),
            CompareOp::Lt,
            &QueryValue::Float(3.5),
            &std::collections::HashMap::new()
        ));
    }

    /// Null on either side → only Ne is true (mismatch behavior).
    #[test]
    fn cmp_late_qv_null_is_not_equal() {
        let no_re = std::collections::HashMap::new();
        assert!(!cmp_late_qv(
            &QueryValue::Null,
            CompareOp::Eq,
            &QueryValue::Int(1),
            &no_re
        ));
        assert!(!cmp_late_qv(
            &QueryValue::Null,
            CompareOp::Ne,
            &QueryValue::Int(1),
            &no_re
        ));
        assert!(!cmp_late_qv(
            &QueryValue::Null,
            CompareOp::Gt,
            &QueryValue::Int(1),
            &no_re
        ));
    }

    // ── Case A: arithmetic RHS — deferred_where_passes ───────────────────────

    /// `@retainedHeapSize > 40 * 2` with ret=100 → passes (RHS folds to 80).
    #[test]
    fn retained_where_case_a_rhs_arith_passes() {
        let q =
            crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 40 * 2")
                .unwrap();
        let no_re = std::collections::HashMap::new();
        assert!(deferred_where_passes(&q, 0, 100, &ctx_for(&[100]), &no_re));
    }

    /// `@retainedHeapSize > 40 * 2` with ret=50 → fails (50 ≤ 80).
    #[test]
    fn retained_where_case_a_rhs_arith_fails() {
        let q =
            crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 40 * 2")
                .unwrap();
        let no_re = std::collections::HashMap::new();
        assert!(!deferred_where_passes(&q, 0, 50, &ctx_for(&[50]), &no_re));
    }

    // ── Case B: arithmetic LHS — deferred_where_passes ───────────────────────

    /// `@retainedHeapSize * 2 > 100` with ret=60 → 120 > 100 → passes.
    #[test]
    fn retained_where_case_b_lhs_arith_passes() {
        let q =
            crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize * 2 > 100")
                .unwrap();
        let no_re = std::collections::HashMap::new();
        assert!(deferred_where_passes(&q, 0, 60, &ctx_for(&[60]), &no_re));
    }

    /// `@retainedHeapSize * 2 > 100` with ret=40 → 80 > 100 → fails.
    #[test]
    fn retained_where_case_b_lhs_arith_fails() {
        let q =
            crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize * 2 > 100")
                .unwrap();
        let no_re = std::collections::HashMap::new();
        assert!(!deferred_where_passes(&q, 0, 40, &ctx_for(&[40]), &no_re));
    }

    // ── @usedHeapSize on RHS is now a known late attr ─────────────────────────

    /// `@retainedHeapSize > @usedHeapSize` — `eval_late_pred_multi` knows both
    /// attrs. With shallow=[0] (usedHeap=0), ret=999 > 0 → true.
    #[test]
    fn deferred_where_retained_gt_used_heap_both_known() {
        let q = crate::query::parse::parse(
            "SELECT @objectId FROM C WHERE @retainedHeapSize > @usedHeapSize",
        )
        .unwrap();
        let no_re = std::collections::HashMap::new();
        let shallow_val = [0u32];
        let test_ctx = LateCtx {
            retained: &[999],
            shallow: &shallow_val,
            ..ctx_for(&[999])
        };
        // usedHeapSize(0)=0; ret=999 > 0 → passes
        assert!(deferred_where_passes(&q, 0, 999, &test_ctx, &no_re));
    }

    // ── Non-arithmetic regression guard ──────────────────────────────────────

    /// A plain `@retainedHeapSize > 100` (no arithmetic) still works exactly as
    /// before. This is the folded-literal fast path that must be byte-identical.
    #[test]
    fn retained_where_plain_literal_still_works() {
        let q = crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 100")
            .unwrap();
        let no_re = std::collections::HashMap::new();
        assert!(deferred_where_passes(&q, 0, 200, &ctx_for(&[200]), &no_re));
        assert!(!deferred_where_passes(&q, 0, 50, &ctx_for(&[50]), &no_re));
        assert!(!deferred_where_passes(&q, 0, 100, &ctx_for(&[100]), &no_re)); // strict >
    }

    // ── has_to_string_pred — detector widening ────────────────────────────────

    /// A normal `toString(s) = "foo"` is detected.
    #[test]
    fn has_to_string_pred_detects_plain_compare() {
        let p = Predicate::Compare {
            lhs: Expr::Attr(Attr::ToString("s".to_string())),
            op: CompareOp::Eq,
            rhs: Expr::Lit(Value::Str("foo".to_string())),
        };
        assert!(has_to_string_pred(&p));
    }

    /// `toString(s) + 1 = 5` — toString buried in Binary on LHS. Must be detected
    /// so the late phase runs (even though arith on a String→Null, the phase still
    /// needs to evaluate to avoid silently passing all rows).
    #[test]
    fn has_to_string_pred_detects_buried_in_binary_lhs() {
        let p = Predicate::Compare {
            lhs: Expr::Binary {
                op: ArithOp::Add,
                lhs: Box::new(Expr::Attr(Attr::ToString("s".to_string()))),
                rhs: Box::new(Expr::Lit(Value::Int(1))),
            },
            op: CompareOp::Eq,
            rhs: Expr::Lit(Value::Int(5)),
        };
        assert!(has_to_string_pred(&p));
    }

    /// A plain non-toString compare is not detected.
    #[test]
    fn has_to_string_pred_does_not_detect_plain_attr() {
        let p = Predicate::Compare {
            lhs: Expr::Attr(Attr::RetainedHeapSize),
            op: CompareOp::Gt,
            rhs: Expr::Lit(Value::Int(100)),
        };
        assert!(!has_to_string_pred(&p));
    }

    // ── End-to-end via resume(): retained arithmetic ──────────────────────────

    static EMPTY_ID_MAP: IdMap<'static> = IdMap { addr_of: &[] };

    fn ctx_for(retained: &[u64]) -> LateCtx<'_> {
        LateCtx {
            retained,
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &EMPTY_ID_MAP,
            fwd_off: &[],
            fwd_tgt: &[],
            fwd_field: &[],
            field_names: &[],
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        }
    }

    fn pq(q: &crate::query::ast::Query) -> crate::query::plan::QueryPlan {
        crate::query::plan::plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap()
    }

    /// End-to-end: `@retainedHeapSize * 2 > 100` applied through resume().
    /// Idx 1 (retained=60, 60*2=120>100 passes), idx 2 (retained=40, 40*2=80 fails).
    #[test]
    fn e2e_retained_lhs_arith_filters_correctly() {
        let q =
            crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize * 2 > 100")
                .unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(1);
        carry.push_index(2);
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_arith".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 10];
            v[1] = 60;
            v[2] = 40;
            v
        };
        let out = resume(st, &[q.clone(), q], &ctx_for(&retained));
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(
            r.row_count, 1,
            "only idx 1 (retained=60, 60*2=120>100) passes"
        );
        assert_eq!(r.rows[0][0], QueryValue::Int(1));
    }

    /// End-to-end: `@retainedHeapSize > 40 * 2` (RHS arithmetic). Same expectation.
    #[test]
    fn e2e_retained_rhs_arith_filters_correctly() {
        let q =
            crate::query::parse::parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 40 * 2")
                .unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(1);
        carry.push_index(2);
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_rhs".to_string(), plan, carry);
        let retained = {
            let mut v = vec![0u64; 10];
            v[1] = 100; // 100 > 80 → passes
            v[2] = 50; // 50 > 80 → fails
            v
        };
        let out = resume(st, &[q.clone(), q], &ctx_for(&retained));
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.row_count, 1, "only idx 1 (retained=100 > 80) passes");
        assert_eq!(r.rows[0][0], QueryValue::Int(1));
    }

    /// `eval_late_pred_multi` handles `InstanceOf` in the late window with
    /// hierarchy-aware matching. An OR mixing InstanceOf with
    /// @retainedHeapSize must correctly reject objects whose class doesn't match
    /// rather than passing everything via the old `_ => true` catch-all.
    #[test]
    fn eval_late_pred_multi_instanceof_or_retained_rejects_nonmatching_class() {
        let p = Predicate::Or(
            Box::new(Predicate::InstanceOf("java.util.HashMap".to_string())),
            Box::new(Predicate::Compare {
                lhs: Expr::Attr(Attr::RetainedHeapSize),
                op: CompareOp::Gt,
                rhs: Expr::Lit(Value::Int(10000)),
            }),
        );
        let class_names = vec!["java.lang.String".to_string()];
        let class_idx = vec![0u32]; // object 0 is a String
        let no_re = std::collections::HashMap::new();
        let retained = [500u64]; // retained < 10000
        let ctx = LateCtx {
            retained: &retained,
            class_idx: &class_idx,
            class_names: &class_names,
            ..ctx_for(&retained)
        };
        // String INSTANCEOF HashMap → false; retained(500) > 10000 → false; OR → false
        assert!(
            !eval_late_pred_multi(&p, 0, 500, &ctx, &no_re),
            "String object should NOT pass HashMap instanceof OR retained>10000 with low retained"
        );

        // Flip: now retained > 10000 so OR passes via retained arm
        assert!(
            eval_late_pred_multi(&p, 0, 20000, &ctx, &no_re),
            "High retained should pass OR even though instanceof is false"
        );

        // Object is a HashMap: instanceof arm is true → OR passes regardless of retained
        let hm_names = vec!["java.util.HashMap".to_string()];
        let ctx2 = LateCtx {
            retained: &retained,
            class_idx: &class_idx,
            class_names: &hm_names,
            ..ctx_for(&retained)
        };
        assert!(
            eval_late_pred_multi(&p, 0, 500, &ctx2, &no_re),
            "HashMap object should pass instanceof arm even with low retained"
        );
    }

    #[test]
    fn eval_late_pred_multi_instanceof_matches_superclass_chain() {
        let p = Predicate::InstanceOf("java.lang.Object".to_string());
        // class row 0: Object (root), row 1: String (super=Object)
        let class_names = vec![
            "java.lang.Object".to_string(),
            "java.lang.String".to_string(),
        ];
        let class_super_idx = vec![u32::MAX, 0u32];
        let class_idx = vec![1u32]; // object 0 is String
        let retained = [0u64];
        let no_re = std::collections::HashMap::new();
        let ctx = LateCtx {
            retained: &retained,
            class_idx: &class_idx,
            class_names: &class_names,
            class_super_idx: &class_super_idx,
            ..ctx_for(&retained)
        };

        assert!(
            eval_late_pred_multi(&p, 0, 0, &ctx, &no_re),
            "String must satisfy INSTANCEOF java.lang.Object via superclass chain"
        );
    }

    #[test]
    fn string_values_limit_zero_is_not_truncated() {
        let q = crate::query::parse::parse("SELECT toString(s) FROM C s LIMIT 0").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(1);
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_lim0".to_string(), plan, carry);

        let retained = vec![0u64; 4];
        let mut sv = std::collections::HashMap::new();
        sv.insert(1u32, "hello".to_string());
        let ctx = LateCtx {
            retained: &retained,
            string_values: &sv,
            ..ctx_for(&retained)
        };

        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert_eq!(r.row_count, 0, "LIMIT 0 must return zero rows");
        assert!(r.rows.is_empty(), "LIMIT 0 must produce an empty row set");
        assert!(!r.truncated, "LIMIT 0 must not set truncated (OQL-4)");
    }

    /// When `dump_path` is None (no context), ArrayIndex/ArraySlice project Null
    /// and the result note mentions `load_dump`.
    #[test]
    fn array_index_without_ctx_projects_null_with_note() {
        let q = crate::query::parse::parse("SELECT s[0] FROM int[] s").unwrap();
        let plan = pq(&q);
        let mut carry = crate::query::carry::Carry::index_only(10);
        carry.push_index(0);
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q".to_string(), plan, carry);
        let retained = vec![0u64; 4];
        let out = resume(st, &[q.clone(), q], &ctx_for(&retained));
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.rows[0][0], QueryValue::Null, "no offsets → Null");
        assert!(
            r.note.as_deref().unwrap_or("").contains("load_dump"),
            "note should mention load_dump, got: {:?}",
            r.note
        );
    }

    /// `resolve_base_dense` returns the seed dense index when base is the FROM alias.
    #[cfg(feature = "native")]
    #[test]
    fn resolve_base_dense_bare_alias_returns_s() {
        let retained = vec![0u64; 4];
        let ctx = ctx_for(&retained);
        let base = crate::query::ast::Attr::Field("s".to_string());
        let result =
            resolve_base_dense(&base, "s", 3u32, 0, &ctx, &std::collections::HashMap::new());
        assert_eq!(
            result, 3u32,
            "bare alias 's' should resolve to the loop variable"
        );
    }

    #[test]
    fn group_by_refpath_resolves_in_late_phase() {
        // Two String objects (dense 0,1) both pointing to the same char[] (dense 2).
        // One more String (dense 3) pointing to a different char[] (dense 4).
        // GROUP BY s.value.@objectId should yield 2 groups:
        //   id(2) → COUNT=2, id(4) → COUNT=1
        //
        // Forward CSR layout (one "value" field):
        //   node0 → [2], node1 → [2], node2 → [], node3 → [4], node4 → []
        let fwd_off: Vec<u32> = vec![0, 1, 2, 2, 3, 3]; // n=5 nodes, n+1 entries
        let fwd_tgt: Vec<u32> = vec![2, 2, 4]; // targets
        let fwd_field: Vec<u32> = vec![0, 0, 0]; // all "value" field (id=0)
        let field_names = vec!["value".to_string()];
        let id_map = IdMap::identity(5);
        let retained = vec![0u64; 5];
        let ctx = LateCtx {
            retained: &retained,
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &id_map,
            fwd_off: &fwd_off,
            fwd_tgt: &fwd_tgt,
            fwd_field: &fwd_field,
            field_names: &field_names,
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };

        // Use @objectId (dense index) rather than @objectAddress since the test
        // id_map is identity (empty addr_of) and to_addr always returns 0.
        let q = crate::query::parse::parse(
            "SELECT s.value.@objectId, COUNT(*) AS n FROM java.lang.String s \
             GROUP BY s.value.@objectId ORDER BY n DESC",
        )
        .unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert_eq!(plan.kind, crate::query::plan::StageKind::GroupBy);
        assert!(plan.needs.ref_walk, "plan must arm ref_walk");
        assert_ne!(
            plan.finalize_at,
            crate::query::plan::Phase::P1,
            "must use carry mode"
        );

        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(0); // String → char[] at dense 2
        carry.push_index(1); // String → char[] at dense 2
        carry.push_index(3); // String → char[] at dense 4
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_grp".to_string(), plan, carry);

        let out = resume(st, &[q.clone(), q], &ctx);
        assert_eq!(out.len(), 1);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.rows.len(), 2, "expected 2 groups, got: {:?}", r.rows);

        // First row (DESC by COUNT): the group with COUNT=2 (char[] at dense 2)
        let count0 = if let QueryValue::Int(n) = r.rows[0][1] {
            n
        } else {
            panic!("expected Int count, got {:?}", r.rows[0][1])
        };
        let count1 = if let QueryValue::Int(n) = r.rows[1][1] {
            n
        } else {
            panic!("expected Int count, got {:?}", r.rows[1][1])
        };
        assert_eq!(count0, 2, "first group (larger) should have COUNT=2");
        assert_eq!(count1, 1, "second group should have COUNT=1");
        // Group keys should be dense indices 2 and 4.
        assert_ne!(r.rows[0][0], QueryValue::Null, "group key must not be Null");
        assert_ne!(r.rows[1][0], QueryValue::Null, "group key must not be Null");
        let key0 = if let QueryValue::Int(k) = r.rows[0][0] {
            k
        } else {
            -1
        };
        let key1 = if let QueryValue::Int(k) = r.rows[1][0] {
            k
        } else {
            -1
        };
        // COUNT=2 group keys on char[] at dense 2, COUNT=1 on char[] at dense 4
        assert!(
            (key0 == 2 && key1 == 4) || (key0 == 4 && key1 == 2),
            "expected group keys (2,4) in some order, got ({key0},{key1})"
        );
    }

    #[test]
    fn entries_expand_arraylist_yields_element_rows() {
        // ArrayList (dense 0) → elementData Object[] (dense 1) → [elem2, elem3, elem4]
        // Field name pool: index 0="" (array slots), index 1="elementData"
        // fwd_off: [0, 1, 4, 4, 4, 4]
        // fwd_tgt: [1, 2, 3, 4]
        // fwd_field: [1, 0, 0, 0]
        let fwd_off: Vec<u32> = vec![0, 1, 4, 4, 4, 4];
        let fwd_tgt: Vec<u32> = vec![1, 2, 3, 4];
        let fwd_field: Vec<u32> = vec![1, 0, 0, 0];
        let field_names = vec!["".to_string(), "elementData".to_string()];
        let id_map = IdMap::identity(5);
        let retained = vec![0u64; 5];
        let ctx = LateCtx {
            retained: &retained,
            idom: &[],
            dc_off: &[],
            dc_tgt: &[],
            shallow: &[],
            id_map: &id_map,
            fwd_off: &fwd_off,
            fwd_tgt: &fwd_tgt,
            fwd_field: &fwd_field,
            field_names: &field_names,
            refwalk_tails: &EMPTY_REFWALK_TAILS,
            refwalk_truncated: false,
            in_off: &[],
            in_tgt: &[],
            retained_edges: None,
            string_values: &EMPTY_STRING_VALUES,
            string_values_truncated: false,
            gc_root_tags: &EMPTY_GC_ROOT_TAGS,
            class_idx: &[],
            class_names: &[],
            class_categories: &[],
            class_super_idx: &[],
            coll_sizes: &[],
            coll_descs: &[],
            dump_path: None,
            offsets: &[],
            id_size: 8,
        };

        let q =
            crate::query::parse::parse("SELECT index, element FROM ENTRIES java.util.ArrayList")
                .unwrap();
        let plan =
            crate::query::plan::plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();

        let mut carry = crate::query::carry::Carry::index_only(100);
        carry.push_index(0);
        let mut st = crate::query::execute::QueryExecState::new();
        st.push_cross_phase(0, "q_entries".to_string(), plan, carry);

        let out = resume(st, &[q.clone(), q], &ctx);
        let r = &out[0];
        assert!(r.error.is_none(), "unexpected error: {:?}", r.error);
        assert_eq!(r.rows.len(), 3, "expected 3 elements, got: {:?}", r.rows);
        assert_eq!(r.rows[0][0], QueryValue::Int(0));
        assert_eq!(r.rows[1][0], QueryValue::Int(1));
        assert_eq!(r.rows[2][0], QueryValue::Int(2));
        let elem_dense = |row: &[QueryValue]| match &row[1] {
            QueryValue::ObjRef { index, .. } => *index,
            other => panic!("expected ObjRef, got {other:?}"),
        };
        assert_eq!(elem_dense(&r.rows[0]), 2);
        assert_eq!(elem_dense(&r.rows[1]), 3);
        assert_eq!(elem_dense(&r.rows[2]), 4);
        assert_eq!(r.columns[0].name, "index");
        assert_eq!(r.columns[1].name, "element");
    }
}
