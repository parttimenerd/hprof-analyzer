//! Model builders: read the `Graph` and compute bounded aggregates into a
//! `Report` (and its sub-models). No per-object Vec is retained.

use super::*;
use crate::pass2::Graph;
use crate::pass2::{ATTRIBUTION_TOP_N, AttributionRaw};

// Fast non-cryptographic hasher for integer keys (package tree children, pair_map).
// Uses a multiplicative Fibonacci hash — ~3× faster than SipHash for integer keys,
// safe because keys are internal sequential IDs, never user-controlled input.
#[derive(Default)]
struct IntHasher(u64);
impl std::hash::Hasher for IntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut v = 0u64;
        for &b in bytes {
            v = v.wrapping_shl(8) | b as u64;
        }
        self.0 = v.wrapping_mul(0x9e3779b97f4a7c15);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (i as u64).wrapping_mul(0x9e3779b97f4a7c15);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x9e3779b97f4a7c15);
    }
}
type U32HashMap<V> = std::collections::HashMap<u32, V, std::hash::BuildHasherDefault<IntHasher>>;
type U64HashMap<V> = std::collections::HashMap<u64, V, std::hash::BuildHasherDefault<IntHasher>>;

const THRESHOLD_PCT: f64 = 10.0;
/// Default per-suspect cap on the "accumulated objects" lists (immediately
/// dominated children + by-class histogram), used as the `leak_children_cap`
/// value in unit tests. In production this is supplied by the `--detail` preset.
#[cfg(test)]
pub const DOMINATED_CAP: usize = 50;
/// MAT `FindLeaksQuery.big_drop_ratio`: descend the dominator tree while the
/// largest child retains at least this fraction of its parent; stop (parent is
/// the accumulation point) on the first drop below it.
const BIG_DROP_RATIO: f64 = 0.7;
/// MAT `FindLeaksQuery.MAX_DEPTH`: give up the accumulation-point descent after
/// this many steps without a big drop (no accumulation point reported).
const MAX_ACCUM_DEPTH: usize = 1000;
/// MAT 1%-of-total pruning threshold for the package tree, in basis points.
const PACKAGE_THRESHOLD_BP: u32 = 100;
/// Cap on the number of rows in the per-class unreachable-objects histogram
/// (top classes by shallow). Additive section; not parity-gated.
pub(crate) const UNREACHABLE_HISTOGRAM_CAP: usize = 30;
/// Minimum reachable-instance count before a class is even considered for
/// `self_referential_classes` — avoids noise from classes with only a
/// handful of instances, where "90% of 3 instances are nested" is not a
/// meaningful signal.
const SELF_REF_MIN_INSTANCES: u64 = 10;
/// Minimum share (0-100) of a class's instances that must have a
/// same-class dominator-tree ancestor to flag it as self-referential —
/// high on purpose: this isn't "does this class ever nest itself" (a
/// `Node.parent` back-pointer field alone wouldn't cause this; only actual
/// dominator-tree nesting does), it's "is this class's shape FUNDAMENTALLY
/// a tree/chain of itself".
const SELF_REF_MIN_NESTED_PCT: f64 = 50.0;
/// Minimum RETAINED bytes (the same histogram/`biggest_classes` metric,
/// which already excludes nested same-class-ancestor instances — see
/// `has_same_class_ancestor` docs in retained.rs) before a self-referential
/// class is worth surfacing. Deliberately RETAINED, not shallow: a `Node`
/// class typically has a tiny per-instance shallow size (a couple of
/// reference fields) but the recursive structure's real cost is in what
/// those instances collectively retain — shallow-byte floors would miss
/// exactly the pattern this rule exists to catch.
const SELF_REF_MIN_RETAINED: u64 = 64 * 1024;
/// Cap on the number of rows in `self_referential_classes`.
const SELF_REF_CAP: usize = 10;
/// Cap on the number of rows in the "Big Drops" dominator view.
const BIG_DROPS_CAP: usize = 25;
/// Cap on the number of rows in the "Immediate Dominators" class rollup.
const IMMEDIATE_DOMINATORS_CAP: usize = 30;
/// Cap on the number of (dominator_class, dominated_class) pairs emitted for
/// the V5 two-sided sankey. 20k covers ~10 dominator pairs per class for heaps
/// with up to ~2000 significant classes, enabling the full pivot navigation.
const IMDOM_PAIRS_CAP: usize = 20_000;
/// Pairs always kept (largest first) before the significance filter applies.
const IMDOM_PAIRS_ALWAYS: usize = 2_000;
/// Later pairs need at least `total_heap / this` bytes (0.001% of the heap).
const IMDOM_PAIRS_MIN_HEAP_FRACTION: u64 = 100_000;
/// Cap on the TOTAL number of nodes emitted across a group suspect's merged
/// shortest-paths-to-GC-roots prefix tree. Once reached, existing matching
/// nodes keep accumulating counts/retained (so totals stay meaningful) but no
/// new branches are created — deterministic, RSS-bounded.
const MERGED_PATH_MAX_NODES: usize = 60;

// ── Model construction ───────────────────────────────────────────────────────

/// Build the flat object graph lookup table for V3/V4 (Reference Graph Explorer
/// and Dominator Tree Explorer). Walks the dominator tree from vroot BFS,
/// collecting nodes with retained >= sig_floor, and populates edges from the
/// `ObjGraphCapture` snapshot taken earlier.
fn build_obj_graph_flat(
    g: &Graph,
    dc: &crate::retained::DomChildren,
    edge_cap: usize,
    size_tier: &str,
    total_shallow: u64,
) -> ObjGraphFlat {
    use std::collections::{HashMap, HashSet, VecDeque};
    let n = g.n;
    let vroot = n as u32;
    // Show objects retaining >= 0.1% of total heap, but at least 64 KB so tiny
    // heaps (test fixtures) still produce visible nodes.
    let sig_floor: u64 = (total_shallow / 1000).max(65_536);
    let root_floor: u64 = (total_shallow / 100).max(1_048_576);

    let dom_children_of = |node: u32| -> &[u32] {
        let idx = node as usize;
        dc.children(idx)
    };

    // BFS from vroot children to collect significant nodes
    let mut nodes: HashMap<u32, ObjGraphFlatNode> = HashMap::new();
    let mut dom_children_map: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut roots: Vec<u32> = Vec::new();

    // Find direct children of vroot with retained >= root_floor
    let vroot_usize = vroot as usize;
    let vroot_children: Vec<u32> = dc.children(vroot_usize).to_vec();

    let mut queue: VecDeque<u32> = VecDeque::new();
    for &root in &vroot_children {
        if (root as usize) < g.retained.len() && g.retained[root as usize] >= root_floor {
            roots.push(root);
            queue.push_back(root);
        }
    }
    roots.sort_unstable_by(|&a, &b| {
        g.retained[b as usize]
            .cmp(&g.retained[a as usize])
            .then(a.cmp(&b))
    });

    let mut visited: HashSet<u32> = HashSet::new();
    while let Some(node) = queue.pop_front() {
        if !visited.insert(node) {
            continue;
        }
        let idx = node as usize;
        if idx >= g.retained.len() {
            continue;
        }
        let ret = g.retained[idx];
        if ret < sig_floor {
            continue;
        }

        let ci = g.class_idx[idx] as usize;
        let class_name = if ci < g.class_names.len() {
            pretty_class_name(&g.class_names[ci])
        } else {
            format!("obj#{}", node)
        };

        let idom = if g.idom[idx] == vroot {
            None
        } else {
            Some(g.idom[idx])
        };

        nodes.insert(
            node,
            ObjGraphFlatNode {
                display_class: class_name,
                shallow: g.shallow[idx] as u64,
                retained: ret,
                edges_unknown: false, // set below
                edges_truncated: false,
                idom,
                dom_subtree_count: 0,        // computed below
                subtree_classes: Vec::new(), // computed below
            },
        );

        let kids = dom_children_of(node);
        let sig_kids: Vec<u32> = kids
            .iter()
            .copied()
            .filter(|&k| (k as usize) < g.retained.len() && g.retained[k as usize] >= sig_floor)
            .collect();
        if !sig_kids.is_empty() {
            dom_children_map.insert(node, sig_kids.clone());
            for k in sig_kids {
                queue.push_back(k);
            }
        }
    }

    // Bottom-up subtree count via iterative postorder DFS (avoids stack overflow).
    {
        let mut subtree_counts: HashMap<u32, u32> = HashMap::new();
        for &root in &roots {
            let mut stack: Vec<(u32, usize)> = vec![(root, 0)];
            while let Some((node, child_idx)) = stack.last_mut() {
                let node = *node;
                let children = dom_children_map
                    .get(&node)
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                if *child_idx < children.len() {
                    let child = children[*child_idx];
                    *child_idx += 1;
                    if !subtree_counts.contains_key(&child) {
                        stack.push((child, 0));
                    }
                } else {
                    stack.pop();
                    let child_sum: u32 = dom_children_map
                        .get(&node)
                        .map(|kids| {
                            kids.iter()
                                .map(|k| *subtree_counts.get(k).unwrap_or(&1))
                                .sum()
                        })
                        .unwrap_or(0);
                    subtree_counts.insert(node, 1 + child_sum);
                }
            }
        }
        for (&node_id, node) in nodes.iter_mut() {
            node.dom_subtree_count = *subtree_counts.get(&node_id).unwrap_or(&1);
        }
    }

    // Subtree class histogram: for each significant node, store the top-10 classes
    // by shallow heap in its dominated subtree.
    //
    // Algorithm: forward BFS from vroot to build nearest_sig[i] = the nearest
    // significant ancestor of i (or u32::MAX). Then single scan over all objects:
    // add each object's (class, shallow) to its nearest significant ancestor's
    // histogram. O(n) time, one u32 per object (160 MB at n=40M).
    {
        const TOP_K: usize = 10;

        // Subtree-class histogram: for each significant node, accumulate (class, shallow)
        // of all objects in its dominated subtree, stopping at nested significant nodes
        // (they handle their own subtrees).
        //
        // Algorithm: pruned DFS from each significant node through the dom-children CSR.
        // The DFS stops when it reaches another significant node (that node's subtree is
        // accounted for separately).  Total work = O(n) since each object is visited
        // exactly once.  Avoids the 2 GB nearest_sig array and the 1.3 GB BFS queue
        // that the prior BFS-fill approach used.
        type ClassMap = U32HashMap<(u32, u64)>;
        let mut histograms: HashMap<u32, ClassMap> = HashMap::with_capacity(nodes.len());
        // Bitset marking which node indices are "significant" (in `nodes`).
        // Replaces O(1) `nodes.contains_key(&child)` SipHash probes (called 329M
        // times during the DFS) with a single bit read per child. 41 MB at n=329M.
        let mut sig_set = crate::bitset::Bitset::with_len(n);
        for &sig_node in nodes.keys() {
            if (sig_node as usize) < n {
                sig_set.set(sig_node as usize);
            }
        }
        // Reusable DFS stack (cleared between significant nodes).
        let mut dfs: Vec<u32> = Vec::new();
        for &sig_node in nodes.keys() {
            let hm = histograms.entry(sig_node).or_default();
            // Accumulate sig_node itself.
            if (sig_node as usize) < g.class_idx.len() {
                let ci = g.class_idx[sig_node as usize];
                let sh = g.shallow.get(sig_node as usize).copied().unwrap_or(0) as u64;
                let e = hm.entry(ci).or_insert((0, 0));
                e.0 += 1;
                e.1 += sh;
            }
            // DFS through dom children, pruning at nested significant nodes.
            let sn = sig_node as usize;
            if sn < dc.rows() {
                for &child in dc.children(sn) {
                    if (child as usize) < n && !sig_set.get(child as usize) {
                        dfs.push(child);
                    }
                    // If child is itself significant, skip (it handles its own subtree).
                }
            }
            while let Some(node) = dfs.pop() {
                let idx = node as usize;
                if idx < g.class_idx.len() {
                    let ci = g.class_idx[idx];
                    let sh = g.shallow.get(idx).copied().unwrap_or(0) as u64;
                    let e = hm.entry(ci).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += sh;
                }
                if idx < dc.rows() {
                    for &child in dc.children(idx) {
                        if (child as usize) < n && !sig_set.get(child as usize) {
                            dfs.push(child);
                        }
                    }
                }
            }
        }

        // Extract top-K for each significant node.
        for (&node, node_entry) in nodes.iter_mut() {
            if let Some(hm) = histograms.remove(&node) {
                let mut rows: Vec<(u32, u32, u64)> =
                    hm.iter().map(|(&ci, &(cnt, sh))| (ci, cnt, sh)).collect();
                rows.sort_unstable_by(|a, b| {
                    b.2.cmp(&a.2).then_with(|| {
                        let name = |ci: u32| g.class_names.get(ci as usize);
                        name(a.0).cmp(&name(b.0)).then(a.0.cmp(&b.0))
                    })
                });
                rows.truncate(TOP_K);
                node_entry.subtree_classes = rows
                    .into_iter()
                    .map(|(ci, cnt, sh)| {
                        let name = if (ci as usize) < g.class_names.len() {
                            pretty_class_name(&g.class_names[ci as usize])
                        } else {
                            format!("obj#{}", ci)
                        };
                        SubtreeClassRow {
                            class: name,
                            instance_count: cnt,
                            total_shallow: sh,
                        }
                    })
                    .collect();
            }
        }
    }

    // Populate edges from ObjGraphCapture
    let mut edges_map: HashMap<u32, Vec<ObjGraphEdge>> = HashMap::new();
    if let Some(cap) = g.obj_graph_edges.as_ref() {
        for &src in nodes.keys().copied().collect::<Vec<_>>().iter() {
            let raw_edges = cap.edges_of(src as usize);
            if raw_edges.is_empty() {
                continue;
            }
            let truncated = raw_edges.len() > 100;
            let mut out: Vec<ObjGraphEdge> = Vec::with_capacity(raw_edges.len().min(100));
            for &(dst, name_idx) in raw_edges.iter().take(100) {
                let field_name = if name_idx == 0 {
                    String::new()
                } else {
                    cap.field_name_pool
                        .get(name_idx as usize)
                        .cloned()
                        .unwrap_or_default()
                };
                let dst_ci = g.class_idx.get(dst as usize).copied().unwrap_or(0) as usize;
                let child_class = if dst_ci < g.class_names.len() {
                    pretty_class_name(&g.class_names[dst_ci])
                } else {
                    format!("obj#{}", dst)
                };
                let child_retained = g.retained.get(dst as usize).copied().unwrap_or(0);
                out.push(ObjGraphEdge {
                    field_name,
                    child_idx: dst,
                    child_class,
                    child_retained,
                });
            }
            if let Some(node) = nodes.get_mut(&src) {
                node.edges_truncated = truncated;
            }
            if !out.is_empty() {
                edges_map.insert(src, out);
            }
        }
        // Mark nodes not in capture set as edges_unknown
        for (&idx, node) in nodes.iter_mut() {
            if !cap.captured.get(idx as usize) {
                node.edges_unknown = true;
            }
        }
    } else {
        // No capture: all nodes have edges_unknown
        for node in nodes.values_mut() {
            node.edges_unknown = true;
        }
    }

    // Populate inbound_edges from ObjGraphCapture.inbound
    let mut inbound_map: std::collections::HashMap<u32, Vec<InboundEdge>> =
        std::collections::HashMap::new();
    let mut inbound_truncated_set: std::collections::HashSet<u32> =
        std::collections::HashSet::new();
    if let Some(cap) = g.obj_graph_edges.as_ref() {
        for &dst in nodes.keys().copied().collect::<Vec<_>>().iter() {
            let raw_inbound = cap.inbound_of(dst as usize);
            if raw_inbound.is_empty() {
                continue;
            }
            let inbound_edges: Vec<InboundEdge> = raw_inbound
                .iter()
                .map(|&(src_idx, name_idx)| {
                    let field_name = if name_idx == 0 {
                        String::new()
                    } else {
                        cap.field_name_pool
                            .get(name_idx as usize)
                            .cloned()
                            .unwrap_or_default()
                    };
                    let src_usize = src_idx as usize;
                    let src_ci = g.class_idx.get(src_usize).copied().unwrap_or(0) as usize;
                    let src_class = if src_ci < g.class_names.len() {
                        pretty_class_name(&g.class_names[src_ci])
                    } else {
                        format!("obj#{}", src_idx)
                    };
                    let src_shallow = g.shallow.get(src_usize).copied().unwrap_or(0) as u64;
                    let src_retained = g.retained.get(src_usize).copied().unwrap_or(0);
                    InboundEdge {
                        src_idx,
                        field_name,
                        src_class,
                        src_shallow,
                        src_retained,
                    }
                })
                .collect();
            if !inbound_edges.is_empty() {
                inbound_map.insert(dst, inbound_edges);
            }
            if cap.inbound_truncated.get(dst as usize) {
                inbound_truncated_set.insert(dst);
            }
        }
    }

    // Pre-build depth-3 DomTreeNode trees for top-20 roots
    let display_of = |i: usize| -> String {
        let ci = g.class_idx[i] as usize;
        if ci < g.class_names.len() {
            pretty_class_name(&g.class_names[ci])
        } else {
            format!("obj#{}", i)
        }
    };
    let top_roots: Vec<u32> = roots.iter().take(20).copied().collect();
    let root_dom_trees: Vec<(u32, DomTreeNode)> = top_roots
        .iter()
        .map(|&root| {
            let tree = build_dom_subtree(
                root as usize,
                dc,
                &display_of,
                g,
                200, // max_nodes
                3,   // max_depth
            );
            (root, tree)
        })
        .collect();

    ObjGraphFlat {
        nodes,
        edges: edges_map,
        dom_children: dom_children_map,
        root_dom_trees,
        roots,
        sig_floor_bytes: sig_floor,
        inbound_edges: inbound_map,
        inbound_truncated: inbound_truncated_set,
        capture_params: CaptureParams {
            edge_cap,
            size_tier: size_tier.to_string(),
        },
    }
}

/// Build the Type-Level Reference Graph (TPFG, V13).
/// Uses the pre-aggregated class-pair count map (`g.type_ref_pairs`) that was
/// built from the live fwd-CSR before inbound construction consumed it.
/// Retained weight is estimated as: edge_count × avg_retained_per_src_class.
fn build_type_ref_graph(g: &Graph) -> Vec<TypeEdge> {
    let pairs = match g.type_ref_pairs.as_ref() {
        Some(p) => p,
        None => return vec![],
    };

    // Build per-class total retained and count so we can estimate retained weight.
    // Only classes that appear as sources in the pair map need this.
    let mut class_total_retained: Vec<u64> = vec![0u64; g.class_names.len()];
    let mut class_instance_count: Vec<u64> = vec![0u64; g.class_names.len()];
    for (i, &ci) in g.class_idx.iter().enumerate() {
        let ci = ci as usize;
        if ci < class_total_retained.len() {
            class_total_retained[ci] += g.retained.get(i).copied().unwrap_or(0);
            class_instance_count[ci] += 1;
        }
    }

    let pair_fields = g.type_ref_pair_fields.as_ref();

    let mut edges: Vec<TypeEdge> = pairs
        .iter()
        .map(|(&(sci, dci), &edge_count)| {
            let src_class = if (sci as usize) < g.class_names.len() {
                crate::report::pretty_class_name(&g.class_names[sci as usize])
            } else {
                format!("cls#{}", sci)
            };
            let dst_class = if (dci as usize) < g.class_names.len() {
                crate::report::pretty_class_name(&g.class_names[dci as usize])
            } else {
                format!("cls#{}", dci)
            };
            let sci_usize = sci as usize;
            let avg_retained =
                if sci_usize < class_instance_count.len() && class_instance_count[sci_usize] > 0 {
                    class_total_retained[sci_usize] / class_instance_count[sci_usize]
                } else {
                    0
                };
            let retained_weight = edge_count.saturating_mul(avg_retained);
            let top_field_names = pair_fields
                .and_then(|m| m.get(&(sci, dci)))
                .map(|v| v.iter().map(|(n, _)| n.clone()).collect())
                .unwrap_or_default();
            TypeEdge {
                src_class,
                dst_class,
                edge_count,
                retained_weight,
                top_field_names,
            }
        })
        .collect();

    // Ties (equal retained weight) need a fixed order: the edges come from a
    // HashMap whose iteration order varies per run, and the cut at 500 must
    // not depend on it either.
    edges.sort_unstable_by(|a, b| {
        b.retained_weight
            .cmp(&a.retained_weight)
            .then_with(|| b.edge_count.cmp(&a.edge_count))
            .then_with(|| a.src_class.cmp(&b.src_class))
            .then_with(|| a.dst_class.cmp(&b.dst_class))
    });
    edges.truncate(500);
    edges
}

/// Preference order when one object is a GC root of several types: the type
/// that best explains why it is alive comes first (lower = preferred). Thread
/// objects and stack references name concrete code; a JNI global or sticky
/// class root on the same object adds nothing.
fn root_type_rank(label: &str) -> u8 {
    match label {
        "Thread" => 0,
        "Java Frame" => 1,
        "JNI Local" => 2,
        "Native Stack" => 3,
        "Thread Block" => 4,
        "Busy Monitor" | "JNI Monitor" => 5,
        "System Class" | "Sticky Class" => 6,
        "Interned String" => 7,
        "JNI Global" => 8,
        _ => 9,
    }
}

/// A stack-frame local is listed in a thread's significant frames only when it
/// retains at least this much (the full stack is listed separately).
const SIGNIFICANT_LOCAL_MIN_BYTES: u64 = 64 * 1024;
/// Max locals listed per significant frame.
const SIGNIFICANT_LOCALS_PER_FRAME: usize = 10;

/// Of two GC-root type tags on the same object, the one that better explains
/// why it is alive (see `root_type_rank`). Not `min` of the raw tag: JNI Global
/// is tag 0x01 and Thread 0x08, so `min` labelled every thread object (which
/// the JVM also holds through a JNI global) as "JNI Global".
fn preferred_root_type(a: u8, b: u8) -> u8 {
    let rank = |t: u8| root_type_rank(gc_root_type_label_opt(t).unwrap_or(""));
    if (rank(b), b) < (rank(a), a) { b } else { a }
}

/// A histogram row for a class without instances is kept (static fields) when
/// it retains at least this much; smaller ones are only counted.
pub const HIST_STATIC_ONLY_MIN_RETAINED: u64 = 16 * 1024;

/// Max rows in `SystemOverview.resource_handles`.
pub const RESOURCE_HANDLES_CAP: usize = 25;

/// Classify `class` (pretty name) as a resource handle, or `None`.
///
/// Deliberately narrow, because a substring match on "Connection"/"Statement"
/// flagged enums, ORM metadata and APM agent classes as leaked handles:
/// * file / socket: JDK classes only (`java.*`, `sun.*`, `jdk.*`) whose simple
///   name is a concrete handle type;
/// * JDBC: simple name ends in `Connection` / `Statement` / `ResultSet`
///   (optionally `…Impl`) AND the package is JDBC-like (`jdbc`, or a pool:
///   HikariCP, DBCP, c3p0, IBM `jcc`). That keeps driver and pool proxy
///   classes and drops e.g. `org.apache.ibatis.mapping.MappedStatement` or a
///   SQL parser's `TSelectSqlStatement`.
pub fn resource_handle_kind(class: &str) -> Option<crate::report::ResourceKind> {
    use crate::report::ResourceKind;
    if class.ends_with("[]") {
        return None;
    }
    let (pkg, simple) = class.rsplit_once('.').unwrap_or(("", class));
    let jdk = pkg.starts_with("java.") || pkg.starts_with("sun.") || pkg.starts_with("jdk.");
    if jdk {
        const FILE: &[&str] = &[
            "FileInputStream",
            "FileOutputStream",
            "RandomAccessFile",
            "FileChannelImpl",
            "FileDescriptor",
        ];
        if FILE.contains(&simple) {
            return Some(ResourceKind::File);
        }
        if simple.ends_with("Socket")
            || simple.ends_with("SocketImpl")
            || simple.ends_with("SocketChannelImpl")
            || simple == "DatagramChannelImpl"
        {
            return Some(ResourceKind::Socket);
        }
        return None;
    }
    let pkg_l = pkg.to_ascii_lowercase();
    if !["jdbc", "hikari", "dbcp", "c3p0", "jcc"]
        .iter()
        .any(|p| pkg_l.contains(p))
    {
        return None;
    }
    let base = simple.strip_suffix("Impl").unwrap_or(simple);
    if base.ends_with("Connection") {
        Some(ResourceKind::JdbcConnection)
    } else if base.ends_with("Statement") || base.ends_with("ResultSet") {
        Some(ResourceKind::JdbcStatement)
    } else {
        None
    }
}

/// Retained bytes object `o` contributes to a per-class roll-up (holder
/// tables, dominator pairs): 0 when a dominator ancestor has the same class,
/// because `o`'s bytes are already inside that ancestor's retained size.
/// Same rule as the class histogram, so a class's roll-ups never exceed its
/// histogram retained size (or the heap). Without it a linked chain counts
/// every node's whole tail again (observed: 25 GB "retained" on a 21 GB heap).
fn class_rollup_retained(g: &Graph, o: usize) -> u64 {
    if g.has_same_class_ancestor.contains(o) {
        0
    } else {
        g.retained[o]
    }
}

/// Compute all report aggregates from the graph.
///
/// Ordering mirrors the previous three separate render calls so callers keep
/// the same free-as-you-go RSS discipline: the system-overview group is
/// computed first (main reader of `has_same_class_ancestor`), then the
/// leak-suspect group (the only reader of `dc_offsets`/`dc_targets`), then top
/// consumers. Takes `dc_offsets` and `dc_targets` by value so it can free them
/// (~4 GB on large dumps) immediately after their last use (before the remaining
/// collection/attribution/framework sections allocate intermediate data).
/// Takes `g` as `&mut Graph` to allow freeing `g.idom` (~2 GB) after
/// `build_references`, the last consumer of it.
pub fn build_model(
    g: &mut Graph,
    dc: crate::retained::DomChildren,
    leak_children_cap: usize,
    depth_counts: &[u64],
    opts: &crate::AnalyzeOptions,
    alloc_sites: Option<AllocSites>,
    precomputed_field_stats: Option<FieldStats>,
    redacted: bool,
) -> Report {
    let generated = now_iso8601();
    // Per-step wall markers to attribute build_model's ~157s (the biggest touchable
    // serial WALL lever in the dark phase). Relative to build_model entry. Gated on
    // HPROF_TIMING like the pass2/t_dark markers; stderr-only, byte-exact.
    #[cfg(not(target_family = "wasm"))]
    let _t_bm = std::time::Instant::now();
    macro_rules! t_bm {
        ($label:expr) => {
            if crate::trace::perf_enabled() {
                crate::trace::mark(&format!("build_model/{}", $label));
            }
            #[cfg(not(target_family = "wasm"))]
            if std::env::var_os("HPROF_TIMING").is_some() {
                eprintln!(
                    "[timing] build_model/{}: {:.3}s",
                    $label,
                    _t_bm.elapsed().as_secs_f64()
                );
            }
        };
    }
    // Precompute total_shallow (reachable only) and total_shallow_all (all objects)
    // in one O(n) pass over g.idom + g.shallow:
    // - precomputed_total_shallow is passed to build_leak_suspects and
    //   build_dominator_analysis, eliminating two redundant O(n) scans.
    // - total_shallow_all is passed to build_obj_graph_flat (--obj-graph only),
    //   eliminating that function's separate g.shallow.iter().sum() pass.
    // build_system_overview recomputes precomputed_total_shallow inside its fused
    // loop (unavoidable there), but the value matches: both include the synthetic
    // classloader object.
    let (precomputed_total_shallow, total_shallow_all): (u64, u64) = {
        let undef = u32::MAX;
        let mut reachable: u64 = 0u64;
        let mut all: u64 = 0u64;
        for i in 0..g.n {
            let sh = g.shallow[i] as u64;
            all += sh;
            if g.idom[i] != undef {
                reachable += sh;
            }
        }
        if let Some(sz) = g.system_classloader_shallow {
            reachable += sz as u64;
        }
        (reachable, all)
    };
    // Call the dc_offsets/dc_targets consumers FIRST so we can drop those ~4 GB
    // arrays before build_system_overview. build_system_overview only needs
    // idom/retained/shallow/class_idx — not the dominator-children CSR — so
    // running it after the dc drop cuts ~4 GB from the build_model RSS peak.
    // (build_stack_held_via and build_top_consumers also don't need dc, so they
    // can run here too, before overview is available for thread/top_components.)
    let leaks = build_leak_suspects(
        g,
        &dc,
        leak_children_cap,
        opts.root_path_max_depth,
        opts.dominator_tree_max_nodes,
        opts.dominator_tree_max_depth,
        precomputed_total_shallow,
    );
    t_bm!("leak_suspects");
    let reference_chains = super::refchains::build_reference_chains(g);
    t_bm!("reference_chains");
    crate::trace::probe("build_model: after leak_suspects aggregates");
    let classifier = crate::classify::build_classifier(opts.categories.clone());
    let dominator_analysis = build_dominator_analysis(
        g,
        &dc,
        depth_counts.len() as u32,
        precomputed_total_shallow,
        &classifier,
    );
    t_bm!("dominator_analysis");
    crate::trace::probe("build_model: after dominator_analysis aggregates");
    let obj_graph_flat = if opts.obj_graph {
        Some(build_obj_graph_flat(
            g,
            &dc,
            opts.report_size.edge_cap(),
            opts.report_size.tier_name(),
            total_shallow_all,
        ))
    } else {
        None
    };
    t_bm!("obj_graph_flat");
    // dc_offsets and dc_targets are not used after this point. Drop them now
    // (~4 GB on large dumps) before build_system_overview, so the ~4 GB dc
    // arrays are off the RSS budget during that O(n) scan.
    drop(dc);
    crate::trace::trim();
    crate::trace::probe("build_model: after drop(dc) — before system_overview");
    crate::trace::probe("build_model: before system_overview aggregates");
    let (overview, top_level_list, self_referential_classes, category_rollup) =
        build_system_overview(
            g,
            depth_counts,
            opts.top_consumers,
            opts.hist_root_path_top,
            &classifier,
        );
    t_bm!("system_overview");
    crate::trace::probe("build_model: after system_overview aggregates");
    let stack_held_via = build_stack_held_via(g);
    let top = build_top_consumers(
        g,
        opts.top_consumers,
        &stack_held_via,
        top_level_list,
        overview.total_shallow,
        &classifier,
        opts.force_unreachable_dominator,
    );
    t_bm!("top_consumers");
    let threads = build_thread_overview(g, overview.total_shallow);
    t_bm!("thread_overview");
    crate::trace::probe("build_model: after thread_overview aggregates");
    let top_components = build_top_components(&overview, &g.loader_retained);
    t_bm!("top_components");
    crate::trace::probe("build_model: after top_components aggregates");
    crate::trace::probe("build_model: after drop(dc+cap) — before type_ref/references/collections");
    let type_ref_graph = if opts.obj_graph {
        build_type_ref_graph(g)
    } else {
        vec![]
    };
    t_bm!("type_ref_graph");
    // obj_graph_edges (sparse capture) is not used after type_ref_graph. Free it now.
    drop(g.obj_graph_edges.take());
    // type_ref_pairs (pre-aggregated class-pair counts) is consumed by build_type_ref_graph.
    drop(g.type_ref_pairs.take());
    // type_ref_pair_fields (field-name tallies for type edges) is consumed by build_type_ref_graph.
    drop(g.type_ref_pair_fields.take());
    crate::trace::trim();
    let references = build_references(g);
    t_bm!("references");
    crate::trace::probe("build_model: after references only-weakly-retained rollup");
    let nio_buffer_owners = build_nio_buffer_owners(g, opts.root_path_max_depth);
    t_bm!("nio_buffer_owners");
    // g.idom is not used after build_references. Free it now (~2 GB on large dumps)
    // before collection/attribution/framework sections run.
    crate::trace::drop_vec(std::mem::take(&mut g.idom));
    crate::trace::trim();
    crate::trace::probe("build_model: after drop(g.idom) — before collection_attribution");
    let collection_attribution = build_collection_attribution(g, &overview);
    t_bm!("collection_attribution");
    crate::trace::probe("build_model: after collection_attribution");
    let fields_by_size = build_fields_by_size(g, &overview);
    t_bm!("fields_by_size");
    crate::trace::probe("build_model: after fields_by_size");
    let biggest_collections = build_biggest_collections(g);
    let collection_contents = build_collection_contents(g);
    t_bm!("biggest_collections+contents");
    crate::trace::probe("build_model: after biggest_collections+contents");
    let top_retainers = build_top_retainers(&fields_by_size, &threads);
    t_bm!("top_retainers");
    crate::trace::probe("build_model: after top_retainers");
    // ThreadLocal Leak Analyzer — always-on. The `(is_stale, val_idx)` records
    // are captured in the always-on pass-2 field-decode scan (bounded by
    // TL_ENTRY_CAP), and this aggregation is a single cheap pass over them, so
    // there is no reason to gate it behind --find-duplicates: a dump with
    // ThreadLocalMap$Entry instances now reports them unconditionally (the
    // old gating silently returned `thread_locals: []` even when ThreadLocal
    // instances were present).
    let thread_local_analysis = build_threadlocal_analysis(g);
    t_bm!("thread_local_analysis");
    crate::trace::probe("build_model: after thread_local_analysis");
    // Framework Auto-Analysis — always-on; each framework only emits when its
    // sentinel class is present in the heap.
    let framework_analysis = crate::pass2::scan_frameworks(g);
    t_bm!("framework_analysis");
    crate::trace::probe("build_model: after framework_analysis");
    // P2: Finalizer referent class breakdown — always-on; empty when no
    // Finalizer instances are present or fwd CSR was not built.
    let finalizer_classes = build_finalizer_classes(g);
    t_bm!("finalizer_classes");
    let pool_snapshots = build_pool_snapshots(g);
    t_bm!("pool_snapshots");
    let field_stats = if precomputed_field_stats.is_some() {
        // Precomputed before build_model to free the fwd CSR copy early (saves ~2 GB peak RSS).
        precomputed_field_stats
    } else if opts.field_stats {
        let fs = Some(build_field_stats(g));
        // Free the restored fwd CSR (only alive when --field-stats was passed).
        g.fwd_offsets = Vec::new();
        g.fwd_targets = crate::chunkvec::ChunkU32::zeroed(0);
        fs
    } else {
        None
    };
    t_bm!("field_stats");
    let mut report = Report {
        schema_version: SCHEMA_VERSION,
        generated,
        truncated_input: false,
        redacted_input: redacted,
        redacted_report: false,
        overview,
        leaks,
        top,
        threads,
        top_components,
        alloc_sites,
        arrays_by_size: g.arrays_by_size.clone(),
        dominator_analysis,
        collections: with_treeified_static_holders(g.collections.clone(), g),
        references,
        collection_attribution,
        fields_by_size,
        biggest_collections,
        collection_contents,
        leak_indicators: build_leak_indicators(g, nio_buffer_owners),
        waste_summary: None,
        waste_breakdown: Vec::new(),
        triage: Vec::new(),
        top_retainers,
        queries: Vec::new(),
        analysis_flags: crate::report::AnalysisFlags {
            find_duplicates: opts.find_duplicates,
            collections: opts.collections,
            obj_graph: opts.obj_graph,
            ref_paths: opts.ref_paths,
        },
        obj_graph_flat,
        type_ref_graph,
        thread_local_analysis,
        framework_analysis,
        field_stats,
        primary_culprits: Vec::new(),
        self_referential_classes,
        category_rollup,
        reference_chains,
        finalizer_classes,
        pool_snapshots,
    };
    // Resolve the ranked "who's actually responsible" answer from the
    // already-built leak suspects, before evaluating triage so the headline
    // rules can read it instead of each re-deriving their own notion of "the
    // culprit" (see CulpritRef docs in model.rs).
    report.primary_culprits = resolve_primary_culprits(&report.leaks);
    // Fold every quantifiable waste source into one headline reclaimable figure.
    report.waste_summary = build_waste_summary(&report);
    // Evaluate the OOM-triage rule framework once over the finished report.
    report.triage = crate::report::evaluate_triage(&report);
    // Unified "Where Is My Memory Going?" breakdown, derived from the SAME
    // rule registry evaluate_triage just ran — see build_waste_breakdown docs.
    report.waste_breakdown = crate::report::build_waste_breakdown(&report);
    if redacted {
        report.triage.insert(
            0,
            crate::report::model::TriageSignal {
                id: "redacted-dump".to_string(),
                severity: crate::report::model::TriageSeverity::Info,
                title: "Redacted dump".to_string(),
                detail: "Primitive field values and array contents are zeroed. \
                         Structural analyses (histogram, dominator tree, leak suspects, \
                         GC roots) are accurate. \
                         Duplicate-string and collections analyses are skipped."
                    .to_string(),
                anchor: None,
                anchor_label: None,
                bytes: None,
                nav_class: None,
            },
        );
    }
    t_bm!("waste_summary+triage+done");
    // Invariant: the "% Heap" denominator is one number. `leaks.total_shallow`
    // and `overview.total_shallow` are computed by separate passes but must agree,
    // or the same figure would slug to different percentages in different sections.
    debug_assert_eq!(
        report.leaks.total_shallow, report.overview.total_shallow,
        "reachable-shallow basis diverged: leaks={} overview={}",
        report.leaks.total_shallow, report.overview.total_shallow,
    );
    report
}

fn is_anonymous_class(name: &str) -> bool {
    // $<digits-only> — anonymous inner class (e.g. Foo$1, Bar$23)
    if let Some(pos) = name.rfind('$') {
        let after = &name[pos + 1..];
        if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    // Lambda, cglib anon, and reflection proxy patterns
    name.contains("$$Lambda$") || name.contains("$$Anon") || name.contains("$Proxy")
}

/// Is `pretty_class` (dotted, display form — e.g. `java.util.HashMap`,
/// `scala.collection.immutable.$colon$colon`) part of a standard-library
/// namespace a user cannot meaningfully "fix", as opposed to their own
/// application code? Used by signals where naming a stdlib-internal class as
/// THE thing to investigate would be actionable to nobody — e.g.
/// `self_referential_classes`, where `scala.collection.immutable.$colon$colon`
/// (Scala's own singly-linked-list `List` implementation — every `List` in
/// every Scala program is "self-referential" by construction) or
/// `java.lang.Object[]` (any nested array structure) would otherwise
/// constantly out-rank the one application-level recursive class that's
/// actually worth a developer's attention.
///
/// Deliberately broad (whole well-known namespaces, not a hand-picked list
/// of specific internal class names) since the alternative — enumerating
/// every JDK/Scala/Kotlin standard-library class that happens to be
/// self-referential — doesn't scale and will always be one release behind
/// whatever the JDK/stdlib authors change internally. This is intentionally
/// a narrower, more conservative version of the general JDK/Framework/App
/// classification work (package-based `--category` classifier) — this
/// helper only needs a binary "stdlib or not" answer, not a full taxonomy.
fn is_stdlib_class(pretty_class: &str) -> bool {
    const STDLIB_PREFIXES: &[&str] = &[
        "java.", "javax.", "jdk.", "sun.", "com.sun.", "scala.", "kotlin.",
    ];
    STDLIB_PREFIXES.iter().any(|p| pretty_class.starts_with(p))
        || is_prim_array_desc_display(pretty_class)
}

/// Fold every quantifiable waste source into one headline "reclaimable N bytes"
/// figure. Sources are approximate and may overlap slightly; `total_bytes` is
/// their arithmetic sum (the plan's §24 headline). Returns `None` when every
/// source is zero so the section is omitted rather than showing "0 B".
///
/// Reads only already-computed aggregates on the finished `Report`, so it runs
/// after the rest of the model is built and adds no heap pass.
fn build_waste_summary(report: &Report) -> Option<WasteSummary> {
    let mut sources: Vec<WasteSource> = Vec::new();
    let mut push = |label: &str, bytes: u64, anchor: Option<&str>| {
        if bytes > 0 {
            sources.push(WasteSource {
                label: label.to_string(),
                bytes,
                anchor: anchor.map(|s| s.to_string()),
            });
        }
    };

    // Under-filled collections: (capacity − used) × slot width, already summed
    // into each fill-ratio bucket's `wasted`.
    let coll_fill: u64 = report
        .collections
        .collection_fill_ratio
        .buckets
        .iter()
        .map(|b| b.wasted)
        .sum();
    push(
        "Under-filled Collections",
        coll_fill,
        Some(SectionId::Collections.slug()),
    );

    // Under-filled object arrays: null slots × reference width.
    let arr_fill: u64 = report
        .collections
        .array_fill_ratio
        .buckets
        .iter()
        .map(|b| b.wasted)
        .sum();
    push(
        "Under-filled Object Arrays",
        arr_fill,
        Some(SectionId::Collections.slug()),
    );

    // Duplicate Strings cost the String objects AND their backing arrays; the
    // primitive-array analysis sees those same arrays again, so they are taken
    // out of it and counted once, here.
    let dup_strings = report.overview.duplicate_strings.as_ref();
    if let Some(ds) = dup_strings {
        push(
            "Duplicate Strings",
            ds.approx_wasted_bytes,
            Some("duplicate-strings"),
        );
    }
    if let Some(dpa) = report.overview.duplicate_prim_arrays.as_ref() {
        // Rendered as a `###` subsection of System Overview, no dedicated anchor.
        push(
            "Duplicate Primitive Arrays",
            dpa.total_wasted_bytes
                .saturating_sub(dup_strings.map_or(0, |ds| ds.wasted_array_bytes)),
            None,
        );
    }

    if sources.is_empty() {
        return None;
    }
    // Largest reclaimable source first; ties broken by label for stable output.
    sources.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    let total_bytes: u64 = sources.iter().map(|s| s.bytes).sum();
    // Proportional estimate of waste in reachable objects: scale total_bytes by
    // the reachable fraction of the whole heap. Approximate — waste scans do not
    // separate reachable from unreachable per-instance.
    let reachable = report.overview.total_shallow;
    let total_heap = reachable + report.overview.unreachable_shallow;
    let reachable_bytes = if total_heap > 0 {
        (total_bytes as u128 * reachable as u128 / total_heap as u128) as u64
    } else {
        total_bytes
    };
    Some(WasteSummary {
        total_bytes,
        reachable_bytes,
        sources,
        // Explains the reachable_bytes vs total_bytes relation inline so JSON
        // consumers never have to guess (or invert the formula themselves).
        note: format!(
            "total_bytes counts waste across ALL objects (reachable + unreachable); \
             reachable_bytes is the proportional estimate for GC-reachable objects only \
             (total_bytes × {reachable} / {total_heap}, where reachable_shallow = {reachable} B \
             and total_shallow = {total_heap} B). Sources are approximate and may overlap."
        ),
    })
}

/// Walk the dominator tree for each of the top-N largest DirectByteBuffers and
/// return a `NioBufferOwner` per buffer, tracing who holds it up to a GC root.
/// Must be called while `g.idom` is still live (before the post-references drop).
fn build_nio_buffer_owners(g: &Graph, root_path_max_depth: usize) -> Vec<NioBufferOwner> {
    if g.direct_byte_buffer_top_records.is_empty() || g.idom.is_empty() {
        return vec![];
    }
    let n = g.idom.len();
    let vroot = n as u32;
    let undef = u32::MAX;

    // Build root_type_of: dense_idx → its most explanatory root type.
    let mut root_type_of: std::collections::HashMap<u32, u8> = std::collections::HashMap::new();
    for (idx, &ty) in g.gc_root_indices.iter().zip(g.gc_root_types.iter()) {
        root_type_of
            .entry(*idx)
            .and_modify(|e| *e = preferred_root_type(*e, ty))
            .or_insert(ty);
    }

    let mut records = g.direct_byte_buffer_top_records.clone();
    records.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    records.truncate(20);

    let mut owners = Vec::with_capacity(records.len());
    for (dense_idx, capacity) in records {
        let idx = dense_idx as usize;
        if idx >= n {
            continue;
        }
        let display_class = class_display(g, idx);
        let retained = g.retained.get(idx).copied().unwrap_or(0);

        let mut root_path: Vec<RootPathStep> = Vec::new();
        let mut cur = idx;
        let mut depth = 0usize;
        loop {
            let idom = g.idom[cur];
            let is_root = idom == vroot;
            let root_type_label = root_type_of
                .get(&(cur as u32))
                .and_then(|&ty| gc_root_type_label_opt(ty).map(|l| l.to_string()));
            let step_class = class_display(g, cur);
            // Skip intermediate objects whose class couldn't be resolved —
            // they have no display label and just produce blank "retains N B" noise.
            if !step_class.is_empty() || is_root {
                root_path.push(RootPathStep {
                    obj_index_1based: cur + 1,
                    object_index: cur,
                    display_class: step_class,
                    retained: g.retained.get(cur).copied().unwrap_or(0),
                    root_type_label,
                    field_edge: None,
                });
            }
            if is_root || idom == undef || depth >= root_path_max_depth {
                break;
            }
            cur = idom as usize;
            depth += 1;
        }

        owners.push(NioBufferOwner {
            capacity,
            obj_index_1based: idx + 1,
            object_index: idx,
            display_class,
            retained,
            root_path,
        });
    }
    owners
}

fn build_leak_indicators(g: &Graph, nio_buffer_owners: Vec<NioBufferOwner>) -> LeakIndicators {
    // 1. Anonymous/generated class count — one entry per distinct class in class_names.
    let anonymous_class_types = g
        .class_names
        .iter()
        .filter(|n| is_anonymous_class(n))
        .count() as u64;

    // Build a bitset over class indices that are anonymous/generated, then count instances.
    let n_classes = g.class_names.len();
    let mut anon_class: Vec<bool> = vec![false; n_classes];
    for (i, name) in g.class_names.iter().enumerate() {
        if is_anonymous_class(name) {
            anon_class[i] = true;
        }
    }
    let anonymous_class_instances = g
        .class_idx
        .iter()
        .filter(|&&ci| anon_class.get(ci as usize).copied().unwrap_or(false))
        .count() as u64;

    // 2. ThreadLocalMap$Entry null-key count — computed during the pass2
    // field-decode scan, where the weak referent's nullness is directly
    // observable. It cannot be reconstructed here from the forward CSR: a null
    // referent is an absent edge, indistinguishable from any other missing
    // target, and every instance additionally carries an untagged class-object
    // forward edge that would defeat an "any live target" heuristic.
    let thread_local_null_key_count = g.thread_local_null_key_count;

    // 3. DirectByteBuffer capacity sum + count + distribution — computed in pass2.
    let direct_byte_buffer_capacity_sum = g.direct_byte_buffer_capacity_sum;
    let direct_byte_buffer_count = g.direct_byte_buffer_count;
    let direct_byte_buffer_cap_buckets = g.direct_byte_buffer_cap_buckets;

    LeakIndicators {
        anonymous_class_types,
        anonymous_class_instances,
        thread_local_null_key_count,
        direct_byte_buffer_capacity_sum,
        direct_byte_buffer_count,
        direct_byte_buffer_cap_buckets,
        nio_buffer_owners,
    }
}

/// Build the ThreadLocal Leak Analyzer breakdown. Iterates `g.tl_entry_records`
/// (captured at field-decode time), looks up each value object's class name and
/// retained heap, then aggregates by class. Rows are sorted by retained heap
/// descending, then entry_count descending, then value_class ascending.
///
/// Only called when `--find-duplicates` / `--full-analysis` is set.
fn build_threadlocal_analysis(g: &Graph) -> Vec<ThreadLocalLeakRow> {
    use std::collections::HashMap;
    if g.tl_entry_records.is_empty() {
        return Vec::new();
    }

    // key: value_class name → (entry_count, stale_count, retained_sum)
    let mut by_class: HashMap<String, (u32, u32, u64)> = HashMap::new();

    for &(is_stale, val_idx) in &g.tl_entry_records {
        let val_idx = val_idx as usize;
        let class_name = if val_idx == usize::MAX {
            // null value — attribute to a synthetic placeholder
            "<null value>".to_string()
        } else {
            class_display(g, val_idx)
        };
        let retained = if val_idx != usize::MAX && val_idx < g.retained.len() {
            g.retained[val_idx]
        } else {
            0
        };
        let e = by_class.entry(class_name).or_insert((0, 0, 0));
        e.0 += 1; // entry_count
        if is_stale {
            e.1 += 1; // stale_count
        }
        e.2 += retained;
    }

    let mut rows: Vec<ThreadLocalLeakRow> = by_class
        .into_iter()
        .map(
            |(value_class, (entry_count, stale_count, retained))| ThreadLocalLeakRow {
                value_class,
                entry_count,
                stale_count,
                retained,
            },
        )
        .collect();

    // Sort: retained desc, entry_count desc, value_class asc for determinism.
    rows.sort_unstable_by(|a, b| {
        b.retained
            .cmp(&a.retained)
            .then_with(|| b.entry_count.cmp(&a.entry_count))
            .then_with(|| a.value_class.cmp(&b.value_class))
    });

    rows
}

/// Pretty class-display name for object index `i`, matching the derivation used
/// throughout the report (`build_dominator_analysis`'s `display_of`): resolve
/// the object's class row and render it via `pretty_class_name`. Returns an
/// empty string when the object index `i` or the resolved class row is out of
/// range.
fn class_display(g: &Graph, i: usize) -> String {
    let Some(&raw_ci) = g.class_idx.get(i) else {
        return String::new();
    };
    let ci = raw_ci as usize;
    if ci < g.class_names.len() {
        pretty_class_name(&g.class_names[ci])
    } else {
        String::new()
    }
}

/// Resolve the display type string for a collection element at dense index
/// `vi`. For plain elements, returns the class name. For Node/Entry wrapper
/// objects whose key/value fields were recorded in `g.node_kv`, returns
/// `"KeyClass → ValueClass"` (or a partial form when only one side is
/// available). Falls back to the raw class name when no KV data is present.
fn element_type_display(g: &Graph, vi: u32) -> String {
    if let Some(kv_map) = &g.node_kv {
        if let Some(&(key_idx, val_idx)) = kv_map.get(&vi) {
            let key_cls = if key_idx != u32::MAX {
                class_display(g, key_idx as usize)
            } else {
                String::new()
            };
            let val_cls = if val_idx != u32::MAX {
                class_display(g, val_idx as usize)
            } else {
                String::new()
            };
            return match (key_cls.is_empty(), val_cls.is_empty()) {
                (false, false) => format!("{} \u{2192} {}", key_cls, val_cls),
                (false, true) => key_cls,
                (true, false) => val_cls,
                (true, true) => class_display(g, vi as usize),
            };
        }
    }
    class_display(g, vi as usize)
}

/// Build the per-class breakdown of live `java.lang.ref.Finalizer` instances.
///
/// Finalizer is NOT matched by the Soft/Weak/Phantom reference classifier, so
/// it is treated as a Plain class and its instances are NOT captured in
/// `reference_referent_idx`. Instead, this function scans `class_idx` for
/// instances of `java/lang/ref/Finalizer` (and checks super-chain membership
/// via `class_names`), then follows the fwd-CSR edge at slot 1 (the `referent`
/// field, always the first Object field on `java.lang.ref.Reference`) to find
/// the referent object's class.
///
/// Falls back gracefully: if the fwd CSR is empty (e.g. consumed by field-stats
/// pass), returns empty — the triage rule that counts Finalizers still fires,
/// but the per-class table is absent.
fn build_finalizer_classes(g: &Graph) -> Vec<crate::report::model::FinalizerClassRow> {
    // The scan-time tally already has (class_name, count, shallow_sum) sorted by count.
    // We need to add retained sums, which are only available after dominators are computed.
    // Use g.finalizer_instances (finalizer_dense_idx, referent_dense_idx) to:
    //   1. Look up g.class_idx[referent_dense_idx] → class hist idx → class name.
    //   2. Sum g.retained[finalizer_dense_idx] per class name.

    if g.finalizer_instances.is_empty() {
        // Fall back to tally-only (no retained info): use count+shallow.
        // This happens when the dump has no Finalizer instances.
        return g
            .finalizer_referent_tally
            .iter()
            .map(
                |(name, count, sh)| crate::report::model::FinalizerClassRow {
                    referent_class: name.clone(),
                    count: *count,
                    retained: *sh,
                },
            )
            .collect();
    }

    // Build per-class retained sums from the per-instance data.
    let mut by_class: std::collections::HashMap<String, (u64, u64)> =
        std::collections::HashMap::new();
    const CAP: usize = 50;

    for &(fin_idx, ref_idx) in &g.finalizer_instances {
        let class_name = if ref_idx != u32::MAX {
            class_display(g, ref_idx as usize)
        } else {
            String::new()
        };
        let key = if class_name.is_empty() {
            "<unknown>".to_string()
        } else {
            class_name
        };
        let retained = g.retained.get(fin_idx as usize).copied().unwrap_or(0);
        if by_class.contains_key(&key) || by_class.len() < CAP * 4 {
            let e = by_class.entry(key).or_insert((0, 0));
            e.0 += 1;
            e.1 += retained;
        }
    }

    let mut rows: Vec<crate::report::model::FinalizerClassRow> = by_class
        .into_iter()
        .map(
            |(referent_class, (count, retained))| crate::report::model::FinalizerClassRow {
                referent_class,
                count,
                retained,
            },
        )
        .collect();
    rows.sort_unstable_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.referent_class.cmp(&b.referent_class))
    });
    rows.truncate(CAP);
    rows
}

/// Pool sentinel metadata aligned with the slot index in `g.pool_raw_records`.
/// slot 0 = ThreadPoolExecutor, slot 1 = HikariPool.
const POOL_SENTINEL_META: &[(&str, &str)] = &[
    (
        "java/util/concurrent/ThreadPoolExecutor",
        "ThreadPoolExecutor",
    ),
    ("com/zaxxer/hikari/pool/HikariPool", "HikariCP"),
];

fn build_pool_snapshots(g: &Graph) -> Vec<crate::report::model::PoolSnapshot> {
    use crate::report::model::{PoolInstanceRow, PoolSnapshot};
    if g.pool_raw_records.is_empty() {
        return Vec::new();
    }
    // Group records by slot.
    let n_slots = POOL_SENTINEL_META.len();
    let mut by_slot: Vec<Vec<(u32, i32, i32)>> = vec![Vec::new(); n_slots];
    for &(dense_idx, slot, f1, f2) in &g.pool_raw_records {
        if (slot as usize) < n_slots {
            by_slot[slot as usize].push((dense_idx, f1, f2));
        }
    }

    let mut out = Vec::new();
    for (slot, records) in by_slot.iter().enumerate() {
        if records.is_empty() {
            continue;
        }
        let (class_name, pool_type) = POOL_SENTINEL_META[slot];
        let total_retained: u64 = records
            .iter()
            .map(|&(idx, _, _)| g.retained.get(idx as usize).copied().unwrap_or(0))
            .sum();
        let instances: Vec<PoolInstanceRow> = records
            .iter()
            .take(20)
            .map(|&(dense_idx, f1, f2)| {
                let obj_index_1based = dense_idx as usize + 1;
                let object_index = dense_idx as usize;
                match slot {
                    0 => PoolInstanceRow {
                        // ThreadPoolExecutor: f1=corePoolSize, f2=maximumPoolSize
                        obj_index_1based,
                        object_index,
                        pool_size: if f1 == i32::MIN { None } else { Some(f1) },
                        max_pool_size: if f2 == i32::MIN { None } else { Some(f2) },
                        queue_depth: None,
                        active_count: None,
                    },
                    1 => PoolInstanceRow {
                        // HikariPool: f1=maximumPoolSize, f2=minimumIdle
                        obj_index_1based,
                        object_index,
                        pool_size: if f2 == i32::MIN { None } else { Some(f2) },
                        max_pool_size: if f1 == i32::MIN { None } else { Some(f1) },
                        queue_depth: None,
                        active_count: None,
                    },
                    _ => PoolInstanceRow::default(),
                }
            })
            .collect();
        out.push(PoolSnapshot {
            pool_type: pool_type.to_string(),
            class_name: class_name.replace('/', "."),
            instance_count: records.len() as u32,
            total_retained,
            instances,
        });
    }
    out
}

/// Build the reference-kind statistics for the report from the graph's
/// always-on reference analysis, filling in each present kind's
/// `only_weakly_retained` rollup.
///
/// A referent is "only weakly retained" iff it has NO strong dominator: because
/// the `referent` edge is excluded from the dominator tree, `g.idom[i] == undef`
/// means the object is reachable ONLY through the weak/soft/phantom edge. Those
/// referents are grouped by class (objects counted, shallow summed) from the
/// per-kind capped referent-index lists. RSS-neutral: the only new allocation is
/// a `HashMap<String,(u64,u64)>` bounded by the number of distinct referent
/// classes per kind.
fn build_references(g: &Graph) -> ReferencesAnalysis {
    use std::collections::HashMap;
    let undef = u32::MAX;
    let mut references = g.references.clone();

    // (Option<ReferenceStats>, referent-index list) per kind: 0=Soft,1=Weak,2=Phantom.
    let mut per_kind: [&mut Option<ReferenceStats>; 3] = [
        &mut references.soft,
        &mut references.weak,
        &mut references.phantom,
    ];
    for (kind, stats) in per_kind.iter_mut().enumerate() {
        let Some(stats) = stats.as_mut() else {
            continue;
        };

        // Count null referents: tracked at scan time in fielddecode.rs.
        stats.null_referent_count = g.reference_null_referent_count[kind];

        // Accumulate retained per class for the referent histogram (capped at
        // REFERENT_HIST_CAP classes; overflow lands in "<other>"). The
        // HashMap is bounded to the same 200-entry cap as the histogram itself.
        // This is a no-alloc pass: HashMap keys are borrowed from the existing
        // histogram rows, so we build a lookup map from row index.
        let known_classes: HashMap<&str, usize> = stats
            .referent_histogram
            .iter()
            .enumerate()
            .map(|(i, r)| (r.pretty_class.as_str(), i))
            .collect();
        let mut retained_per_class = vec![0u64; stats.referent_histogram.len()];
        let mut retained_other = 0u64;
        for &ri in &g.reference_referent_idx[kind] {
            let i = ri as usize;
            let ret = if i < g.retained.len() {
                g.retained[i]
            } else {
                0
            };
            let cls = class_display(g, i);
            if let Some(&idx) = known_classes.get(cls.as_str()) {
                retained_per_class[idx] += ret;
            } else {
                retained_other += ret;
            }
        }
        for (row, &ret) in stats
            .referent_histogram
            .iter_mut()
            .zip(retained_per_class.iter())
        {
            row.retained = ret;
        }
        // Back-fill the "<other>" row if present (always last when non-empty).
        if let Some(other_row) = stats
            .referent_histogram
            .last_mut()
            .filter(|r| r.pretty_class == "<other>")
        {
            other_row.retained = retained_other;
        }

        // only_weakly_retained: referents with no strong dominator (idom == undef).
        let mut by_class: HashMap<String, (u64, u64, u64)> = HashMap::new();
        for &ri in &g.reference_referent_idx[kind] {
            let i = ri as usize;
            if g.idom[i] != undef {
                continue; // has a strong dominator -> not only-weakly-retained
            }
            let e = by_class.entry(class_display(g, i)).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 += g.shallow[i] as u64;
            e.2 += if i < g.retained.len() {
                g.retained[i]
            } else {
                0
            };
        }
        let mut rows: Vec<RefStatClassRow> = by_class
            .into_iter()
            .map(
                |(pretty_class, (objects, shallow, retained))| RefStatClassRow {
                    pretty_class,
                    objects,
                    shallow,
                    retained,
                },
            )
            .collect();
        // Deterministic: retained desc, then pretty_class asc.
        rows.sort_unstable_by(|a, b| {
            b.retained
                .cmp(&a.retained)
                .then_with(|| a.pretty_class.cmp(&b.pretty_class))
        });
        stats.only_weakly_retained = rows;
    }

    references
}

/// Kind label for a raw record's `container_kind` byte. `_` maps to "mixed",
/// used both for unexpected bytes and as the aggregated label when one
/// `(holder,field)` key spans containers of more than one kind.
fn kind_label(k: u8) -> &'static str {
    match k {
        0 => "list",
        1 => "map",
        2 => "set",
        3 => "deque",
        4 => "queue",
        5 => "tree",
        6 => "object array",
        7 => "primitive array",
        _ => "mixed",
    }
}

/// Build the container-attribution rankings from the raw field-decode records,
/// attaching each container's retained size via its dense index. `None` when
/// `--collections` was off (the raw vec is absent). Aggregates two rankings:
/// most_overall (per Class#field, total elements/retained across all its
/// containers, distinct-container count) and biggest_single (per Class#field,
/// the single largest container by element count).
fn build_collection_attribution(
    g: &Graph,
    overview: &SystemOverview,
) -> Option<CollectionAttribution> {
    use std::collections::HashMap;
    let raw = g.collection_attribution_raw.as_ref()?;
    // holder-instance lookup: prettified class name → summed live instances
    // (sum across distinct class-loader rows sharing a pretty name).
    let mut holder_counts: HashMap<String, u64> = HashMap::new();
    for row in &overview.histogram {
        *holder_counts.entry(row.pretty_class.clone()).or_insert(0) += row.instances;
    }
    Some(aggregate_collection_attribution(
        raw,
        &g.retained,
        g.collection_attribution_truncated,
        &holder_counts,
        g.ref_size as u64,
    ))
}

/// Aggregate the raw fields-by-size groups into a ranking of `Class#field` by
/// total retained size of their pointees. `None` when `--collections` was off
/// (the raw vec is absent). For each group: sum `g.retained` over distinct
/// pointee indices, pick the dominant runtime pointee class (by summed
/// retained), and match the holder's live-instance count from the histogram.
/// Sorted by total_retained desc, truncated to `ATTRIBUTION_TOP_N`.
fn build_fields_by_size(g: &Graph, overview: &SystemOverview) -> Option<FieldsBySize> {
    use std::collections::HashMap;
    let raw = g.fields_by_size_raw.as_ref()?;
    // dense idx → element count, for the `elements` column (container pointees).
    let elems_by_idx: std::collections::HashMap<u32, u64> = g
        .coll_values_raw
        .as_ref()
        .map(|cv| {
            cv.iter()
                .map(|c| (c.container_idx, c.value_indices.len() as u64))
                .collect()
        })
        .unwrap_or_default();
    let mut holder_counts: HashMap<String, u64> = HashMap::new();
    for row in &overview.histogram {
        *holder_counts.entry(row.pretty_class.clone()).or_insert(0) += row.instances;
    }

    let mut rows: Vec<FieldBySizeRow> = raw
        .iter()
        .map(|grp| {
            let mut total_retained: u64 = 0;
            // Sum retained per pointee, and tally retained per runtime type to
            // pick the dominant one.
            let mut type_retained: HashMap<String, u64> = HashMap::new();
            for &idx in &grp.pointee_indices {
                let r = g.retained.get(idx as usize).copied().unwrap_or(0);
                total_retained += r;
                *type_retained
                    .entry(class_display(g, idx as usize))
                    .or_insert(0) += r;
            }
            // Dominant pointee type: the class with the most summed retained. If
            // more than one type is present and none has a strict majority of
            // retained, report `varies`.
            let pointee_type = dominant_pointee_type(&type_retained, total_retained);
            let holder_instances = holder_counts
                .get(&pretty_class_name(&grp.holder_class))
                .copied()
                .unwrap_or(0);
            let elements: u64 = grp
                .pointee_indices
                .iter()
                .filter_map(|idx| elems_by_idx.get(idx).copied())
                .sum();
            let category = classify_pointee(&pointee_type);
            FieldBySizeRow {
                holder_class: pretty_class_name(&grp.holder_class),
                field: grp.field.clone(),
                pointee_type,
                total_retained,
                pointees: grp.pointee_indices.len() as u64,
                holder_instances,
                elements,
                category,
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        b.total_retained
            .cmp(&a.total_retained)
            .then(b.pointees.cmp(&a.pointees))
            .then_with(|| a.holder_class.cmp(&b.holder_class))
            .then_with(|| a.field.cmp(&b.field))
    });
    let truncated = rows.len() > ATTRIBUTION_TOP_N;
    rows.truncate(ATTRIBUTION_TOP_N);
    Some(FieldsBySize { rows, truncated })
}

/// Pick the dominant runtime pointee type from a `type → summed retained` map:
/// the single type holding a strict majority (> 50%) of the group's retained
/// size, else `varies` when more than one type is present. A single type always
/// wins.
fn dominant_pointee_type(
    type_retained: &std::collections::HashMap<String, u64>,
    total_retained: u64,
) -> String {
    if type_retained.len() == 1 {
        return type_retained.keys().next().cloned().unwrap_or_default();
    }
    let (best, best_r) = type_retained
        .iter()
        .max_by_key(|(_, r)| **r)
        .map(|(t, r)| (t.clone(), *r))
        .unwrap_or_default();
    if total_retained > 0 && best_r * 2 > total_retained {
        best
    } else {
        "varies".to_string()
    }
}

/// Dominant element type by COUNT (>50% majority), else `varies`. Single type
/// always wins. Mirrors `dominant_pointee_type` but keyed on counts.
fn dominant_value_type(counts: &std::collections::HashMap<String, u64>) -> String {
    if counts.len() == 1 {
        return counts.keys().next().cloned().unwrap_or_default();
    }
    let total: u64 = counts.values().sum();
    let (best, best_c) = counts
        .iter()
        .max_by_key(|(_, c)| **c)
        .map(|(t, c)| (t.clone(), *c))
        .unwrap_or_default();
    if total > 0 && best_c * 2 > total {
        best
    } else {
        "varies".to_string()
    }
}

/// Top-K element types by count (desc), ties broken by type name asc.
fn top_value_shares(
    counts: &std::collections::HashMap<String, u64>,
    k: usize,
) -> Vec<ValueTypeShare> {
    let mut v: Vec<ValueTypeShare> = counts
        .iter()
        .map(|(t, c)| ValueTypeShare {
            type_name: t.clone(),
            count: *c,
        })
        .collect();
    v.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.type_name.cmp(&b.type_name))
    });
    v.truncate(k);
    v
}

/// Bucket a runtime pointee type into "array" / "collection" / "object" for the
/// Fields-by-Size category column. `varies` and empty fall back to "object".
fn classify_pointee(pointee_type: &str) -> String {
    if pointee_type.ends_with("[]") {
        "array".to_string()
    } else if pointee_type.starts_with("java.util.")
        || pointee_type.contains("Map")
        || pointee_type.contains("List")
        || pointee_type.contains("Set")
        || pointee_type.contains("Collection")
        || pointee_type.contains("scala.collection")
    {
        "collection".to_string()
    } else {
        "object".to_string()
    }
}

/// Build the per-instance "biggest collections" ranking from the raw
/// per-collection value tallies. `None` when `--collections` was off. Retained
/// is joined by the collection's dense index; owner is the primary incoming
/// `Class#field` resolved during field-decode. Combined list ranked by retained
/// desc then elements desc then class asc, top `ATTRIBUTION_TOP_N`; per-kind
/// lists reuse that order. Element/value type columns come from the
/// per-collection element-index tally.
fn build_biggest_collections(g: &Graph) -> Option<BiggestCollections> {
    let raw = g.coll_values_raw.as_ref()?;
    const TOP_N: usize = ATTRIBUTION_TOP_N;
    const TOP_K_TYPES: usize = 4;

    let mut rows: Vec<BiggestCollectionRow> = raw
        .iter()
        .map(|c| {
            let mut counts: std::collections::HashMap<String, u64> =
                std::collections::HashMap::new();
            for &vi in &c.value_indices {
                *counts.entry(element_type_display(g, vi)).or_insert(0) += 1;
            }
            let retained = g
                .retained
                .get(c.container_idx as usize)
                .copied()
                .unwrap_or(0);
            BiggestCollectionRow {
                kind: kind_label(c.kind).to_string(),
                container_class: c.container_class.clone(),
                elements: c.value_indices.len() as u64,
                retained: Some(retained),
                owner: c.owner.clone(),
                dominant_value_type: Some(dominant_value_type(&counts)),
                value_type_breakdown: top_value_shares(&counts, TOP_K_TYPES),
                obj_index_1based: c.container_idx.checked_add(1),
                object_index: c.container_idx.checked_add(1).map(|_| c.container_idx),
            }
        })
        .collect();

    rows.sort_by(|a, b| {
        b.retained
            .unwrap_or(0)
            .cmp(&a.retained.unwrap_or(0))
            .then(b.elements.cmp(&a.elements))
            .then_with(|| a.container_class.cmp(&b.container_class))
    });
    let truncated = rows.len() > TOP_N;
    let combined: Vec<BiggestCollectionRow> = rows.iter().take(TOP_N).cloned().collect();

    const KINDS: [&str; 6] = ["list", "map", "set", "deque", "queue", "tree"];
    let mut by_kind: Vec<CollectionKindTable> = Vec::new();
    for kind in KINDS {
        let mut krows: Vec<BiggestCollectionRow> =
            rows.iter().filter(|r| r.kind == kind).cloned().collect();
        if krows.is_empty() {
            continue;
        }
        krows.truncate(TOP_N);
        by_kind.push(CollectionKindTable {
            kind: kind.to_string(),
            rows: krows,
        });
    }

    Some(BiggestCollections {
        combined,
        by_kind,
        truncated,
    })
}

/// Aggregate the raw per-collection value tallies into a global per-collection-
/// class breakdown: for each container class, sum instances + total values and
/// merge element-type counts, keeping the top types. `None` when `--collections`
/// was off. Sorted by total_values desc, top `ATTRIBUTION_TOP_N`.
fn build_collection_contents(g: &Graph) -> Option<CollectionContents> {
    use std::collections::HashMap;
    let raw = g.coll_values_raw.as_ref()?;
    const TOP_N: usize = ATTRIBUTION_TOP_N;
    const TOP_K_TYPES: usize = 5;

    struct Acc {
        instances: u64,
        total_values: u64,
        type_counts: HashMap<String, u64>,
    }
    let mut by_class: HashMap<String, Acc> = HashMap::new();
    for c in raw {
        let acc = by_class.entry(c.container_class.clone()).or_insert(Acc {
            instances: 0,
            total_values: 0,
            type_counts: HashMap::new(),
        });
        acc.instances += 1;
        acc.total_values += c.value_indices.len() as u64;
        for &vi in &c.value_indices {
            *acc.type_counts
                .entry(element_type_display(g, vi))
                .or_insert(0) += 1;
        }
    }

    let mut rows: Vec<CollectionContentsRow> = by_class
        .into_iter()
        .map(|(collection_class, acc)| CollectionContentsRow {
            collection_class,
            instances: acc.instances,
            total_values: acc.total_values,
            top_value_types: top_value_shares(&acc.type_counts, TOP_K_TYPES),
        })
        .collect();
    rows.sort_by(|a, b| {
        b.total_values
            .cmp(&a.total_values)
            .then_with(|| a.collection_class.cmp(&b.collection_class))
    });
    let truncated = rows.len() > TOP_N;
    rows.truncate(TOP_N);
    Some(CollectionContents { rows, truncated })
}

/// Pure aggregation core (no `Graph` dependency, so it is directly unit
/// testable): fold the raw attribution records into the two `Class#field`
/// rankings, looking up each container's retained size in `retained` by its
/// dense object index. See [`build_collection_attribution`] for the semantics.
fn aggregate_collection_attribution(
    raw: &[AttributionRaw],
    retained: &[u64],
    truncated: bool,
    holder_counts: &std::collections::HashMap<String, u64>,
    obj_ref_width: u64,
) -> CollectionAttribution {
    use std::collections::HashMap;

    // most_overall accumulator, keyed by (holder_class, field).
    struct OverallAcc {
        total_elements: u64,
        total_retained: u64,
        total_wasted_slots: u64,
        // Distinct container indices under this key: powers container_count and
        // dedups elements/retained so a shared container isn't double-counted.
        seen: std::collections::HashSet<u32>,
        // Kind of the FIRST distinct container; `mixed` once a later distinct
        // container disagrees.
        first_kind: u8,
        mixed: bool,
    }
    // biggest_single accumulator, keyed by (holder_class, field).
    struct BiggestAcc {
        elements: u64,
        retained: u64,
        container_class: String,
        capacity: u64,
        container_kind: u8,
    }

    let mut overall: HashMap<(String, String), OverallAcc> = HashMap::new();
    let mut biggest: HashMap<(String, String), BiggestAcc> = HashMap::new();
    // tiny: keyed by (holder_class, field, container_kind), dedup by container_idx.
    struct TinyAcc {
        empty_count: u64,
        singleton_count: u64,
        seen: std::collections::HashSet<u32>,
    }
    let mut tiny: HashMap<(String, String, u8), TinyAcc> = HashMap::new();

    for rec in raw {
        let retained_bytes = retained
            .get(rec.container_idx as usize)
            .copied()
            .unwrap_or(0);
        let key = (rec.holder_class.clone(), rec.field.clone());

        // most_overall: dedup by distinct container index.
        let acc = overall.entry(key.clone()).or_insert_with(|| OverallAcc {
            total_elements: 0,
            total_retained: 0,
            total_wasted_slots: 0,
            seen: std::collections::HashSet::new(),
            first_kind: rec.container_kind,
            mixed: false,
        });
        if acc.seen.insert(rec.container_idx) {
            acc.total_elements += rec.elements;
            acc.total_retained += retained_bytes;
            acc.total_wasted_slots += rec.capacity.saturating_sub(rec.elements);
            // Mixed determination only considers DISTINCT containers.
            if rec.container_kind != acc.first_kind {
                acc.mixed = true;
            }
        }

        // biggest_single: track the single largest container by element count
        // (tie-break larger retained). Idempotent under duplicate container
        // rows, so no dedup is needed.
        let b = biggest.entry(key).or_insert_with(|| BiggestAcc {
            elements: 0,
            retained: 0,
            container_class: String::new(),
            capacity: 0,
            container_kind: rec.container_kind,
        });
        if rec.elements > b.elements || (rec.elements == b.elements && retained_bytes > b.retained)
        {
            b.elements = rec.elements;
            b.retained = retained_bytes;
            b.container_class = crate::report::pretty_class_name(&rec.container_class);
            b.capacity = rec.capacity;
            b.container_kind = rec.container_kind;
        }

        // tiny: count empty/singleton containers per (holder, field, kind).
        if rec.elements <= 1 {
            let ta = tiny
                .entry((
                    rec.holder_class.clone(),
                    rec.field.clone(),
                    rec.container_kind,
                ))
                .or_insert_with(|| TinyAcc {
                    empty_count: 0,
                    singleton_count: 0,
                    seen: std::collections::HashSet::new(),
                });
            if ta.seen.insert(rec.container_idx) {
                if rec.elements == 0 {
                    ta.empty_count += 1;
                } else {
                    ta.singleton_count += 1;
                }
            }
        }
    }

    let mut most_overall: Vec<FieldAttributionRow> = overall
        .into_iter()
        .map(|((holder_class, field), acc)| FieldAttributionRow {
            container_kind: if acc.mixed {
                "mixed".to_string()
            } else {
                kind_label(acc.first_kind).to_string()
            },
            total_elements: acc.total_elements,
            total_retained: acc.total_retained,
            total_wasted_slots: acc.total_wasted_slots,
            total_wasted_bytes: acc.total_wasted_slots.saturating_mul(obj_ref_width),
            container_count: acc.seen.len() as u64,
            holder_instances: holder_counts
                .get(&crate::report::pretty_class_name(&holder_class))
                .copied()
                .unwrap_or(0),
            holder_class,
            field,
        })
        .collect();
    // total_elements desc, total_retained desc, holder_class asc, field asc.
    most_overall.sort_by(|a, b| {
        b.total_elements
            .cmp(&a.total_elements)
            .then(b.total_retained.cmp(&a.total_retained))
            .then_with(|| a.holder_class.cmp(&b.holder_class))
            .then_with(|| a.field.cmp(&b.field))
    });
    most_overall.truncate(ATTRIBUTION_TOP_N);

    let mut biggest_single: Vec<FieldAttributionBiggestRow> = biggest
        .into_iter()
        .map(|((holder_class, field), b)| FieldAttributionBiggestRow {
            holder_class,
            field,
            container_class: b.container_class,
            elements: b.elements,
            retained: b.retained,
            capacity: b.capacity,
            container_kind: kind_label(b.container_kind).to_string(),
        })
        .collect();
    // elements desc, retained desc, holder_class asc, field asc.
    biggest_single.sort_by(|a, b| {
        b.elements
            .cmp(&a.elements)
            .then(b.retained.cmp(&a.retained))
            .then_with(|| a.holder_class.cmp(&b.holder_class))
            .then_with(|| a.field.cmp(&b.field))
    });
    biggest_single.truncate(ATTRIBUTION_TOP_N);

    let mut tiny_overhead: Vec<crate::report::model::TinyCollectionRow> = tiny
        .into_iter()
        .filter_map(|((holder_class, field, kind), ta)| {
            let total = ta.empty_count + ta.singleton_count;
            if total == 0 {
                return None;
            }
            Some(crate::report::model::TinyCollectionRow {
                holder_class,
                field,
                container_kind: kind_label(kind).to_string(),
                empty_count: ta.empty_count,
                singleton_count: ta.singleton_count,
                overhead_bytes: total.saturating_mul(80),
            })
        })
        .collect();
    tiny_overhead.sort_by(|a, b| {
        b.overhead_bytes
            .cmp(&a.overhead_bytes)
            .then_with(|| a.holder_class.cmp(&b.holder_class))
            .then_with(|| a.field.cmp(&b.field))
    });
    tiny_overhead.truncate(20);

    CollectionAttribution {
        most_overall,
        biggest_single,
        tiny_overhead,
        truncated,
    }
}

/// Max components (class loaders) surfaced in the Top Components view.
const TOP_COMPONENTS: usize = 10;
/// Max top classes listed inside each component.
const COMPONENT_TOP_CLASSES: usize = 5;

/// Eclipse-MAT-style "Top Components": group the class histogram by class loader
/// (component) and sum retained heap; report the top components with their top
/// classes. A bounded fold over `overview.histogram` (rows <= #loaders), so
/// RSS-safe. A component's retained size comes from `loader_retained` (computed
/// in the retained-size DFS, nested objects of one loader counted once), so it
/// never exceeds the heap and `pct` (against total_shallow) stays <= 100%.
/// Summing per-class retained instead would double-count every object nested
/// under another object of the same loader (observed: 658% on a 34 GB dump).
/// Falls back to that per-class sum only when `loader_retained` is empty.
fn build_top_components(
    overview: &SystemOverview,
    loader_retained: &crate::retained::LoaderRetained,
) -> TopComponents {
    use std::collections::HashMap;

    let total_shallow = overview.total_shallow;

    struct Acc {
        label: String,
        retained: u64,
        classes: Vec<ComponentClass>,
    }
    let mut by_loader: HashMap<u64, Acc> = HashMap::new();
    for row in &overview.histogram {
        let label = row
            .loader_label
            .clone()
            .unwrap_or_else(|| format!("loader @ {:#x}", row.loader_id));
        let acc = by_loader.entry(row.loader_id).or_insert_with(|| Acc {
            label,
            retained: 0,
            classes: Vec::new(),
        });
        acc.retained += row.retained;
        acc.classes.push(ComponentClass {
            pretty_class: row.pretty_class.clone(),
            retained: row.retained,
        });
    }

    let mut components: Vec<Component> = by_loader
        .into_iter()
        .map(|(loader_id, mut acc)| {
            if let Some(&r) = loader_retained.get(&loader_id) {
                acc.retained = r;
            }
            // Top classes within the component, retained desc (tie-break name asc).
            acc.classes.sort_by(|a, b| {
                b.retained
                    .cmp(&a.retained)
                    .then(a.pretty_class.cmp(&b.pretty_class))
            });
            acc.classes.truncate(COMPONENT_TOP_CLASSES);
            let pct = if total_shallow > 0 {
                acc.retained as f64 / total_shallow as f64 * 100.0
            } else {
                0.0
            };
            Component {
                loader_label: acc.label,
                retained: acc.retained,
                pct,
                pct_of_retained: 0.0, // filled below, once all components are known
                top_classes: acc.classes,
            }
        })
        .collect();
    // Components retained desc (tie-break label asc, then the component's top
    // class name asc for a total order — distinct loaders can share a label
    // and retained size, so the label alone is not a stable key).
    components.sort_by(|a, b| {
        b.retained
            .cmp(&a.retained)
            .then(a.loader_label.cmp(&b.loader_label))
            .then_with(|| {
                let ak = a.top_classes.first().map(|c| c.pretty_class.as_str());
                let bk = b.top_classes.first().map(|c| c.pretty_class.as_str());
                ak.cmp(&bk)
            })
    });
    let total_component_retained: u64 = components.iter().map(|c| c.retained).sum();
    for c in &mut components {
        c.pct_of_retained = if total_component_retained > 0 {
            c.retained as f64 / total_component_retained as f64 * 100.0
        } else {
            0.0
        };
    }
    components.truncate(TOP_COMPONENTS);
    TopComponents { components }
}

/// Compute the always-on "Dominator Analysis" (Big Drops + Immediate
/// Dominators) from the already-built dominator structures. RSS-neutral: reads
/// `g.idom`/`g.retained`/`g.shallow`/`g.class_idx` plus the dominator-children
/// CSR passed into `build_model`; the only per-object allocation is a handful of
/// class-indexed tallies (bounded by #classes, like the histogram) plus the
/// capped output row Vecs.
fn build_dominator_analysis(
    g: &Graph,
    dc: &crate::retained::DomChildren,
    longest_chain_depth: u32,
    total_shallow: u64,
    classifier: &crate::classify::Classifier,
) -> DominatorAnalysis {
    let n = g.n;
    let undef = u32::MAX;
    let class_count = g.class_names.len();
    let dom_children = |node: usize| -> &[u32] { dc.children(node) };
    let display_of = |i: usize| -> String {
        let ci = g.class_idx[i] as usize;
        if ci < class_count {
            pretty_class_name(&g.class_names[ci])
        } else {
            String::new()
        }
    };
    // Pre-classify all classes so per-object category lookups are O(1).
    let class_categories: Vec<&str> = (0..class_count)
        .map(|ci| classifier.classify(&pretty_class_name(&g.class_names[ci])))
        .collect();
    let is_own = |ci: usize| -> bool {
        ci < class_count && class_categories[ci] != "jdk" && class_categories[ci] != "framework"
    };

    const DROP_THRESHOLD_PCT: f64 = 1.0;
    let threshold = (total_shallow as f64 * DROP_THRESHOLD_PCT / 100.0) as u64;

    // ---- Fused pass: Big Drops (#1) + Immediate Dominators (#2) ────────────
    // Both walk every reachable node and read the same arrays (idom, retained,
    // shallow, class_idx) plus the dom-children CSR. Fusing them halves the
    // number of O(n) passes over these ~6.6 GB of arrays.
    let mut drops: Vec<BigDropRow> = Vec::new();
    let remap = class_row_remap(g);
    // Class-indexed aggregates fused into a single struct so dom/domd writes
    // share one cache line per class instead of four.
    #[derive(Default, Clone)]
    struct DomEntry {
        dom_count: u64,
        domd_count: u64,
        dom_shallow: u64,
        domd_shallow: u64,
    }
    let mut dom_entries: Vec<DomEntry> = vec![DomEntry::default(); class_count];
    // pair_map: packed u64 key (pci << 32 | cci) -> (count, shallow, retained)
    // Packing avoids the tuple-hash overhead of HashMap<(u32, u32), _>.
    // U64HashMap uses a fast multiplicative hash for integer keys (~3× faster than SipHash).
    let mut pair_map: U64HashMap<(u64, u64, u64)> = U64HashMap::default();
    // ci_to_top_app: per class-index, the first non-jdk/framework ancestor class
    // name found by walking g.idom on sampled objects. Populated only for
    // jdk/framework classes; remains None for own-code classes (not needed).
    // Uses the FIRST hit seen per class to keep the loop cheap.
    let mut ci_to_top_app: Vec<Option<String>> = vec![None; class_count];
    for i in 0..n {
        if g.idom[i] == undef {
            continue;
        }
        let kids = dom_children(i);
        let kids_empty = kids.is_empty();
        let ret_i = g.retained[i];

        // ── Big Drops ───────────────────────────────────────────────────────
        if ret_i >= threshold {
            let child_count = kids.len() as u64;
            let (largest_child_retained, largest_child_idx) = kids
                .iter()
                .map(|&c| (g.retained[c as usize], c))
                .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
                .unwrap_or((0, u32::MAX));
            let drop_bytes = ret_i.saturating_sub(largest_child_retained);
            if drop_bytes > 0 {
                let cls = display_of(i);
                let cat = classifier.classify(&cls).to_string();
                drops.push(BigDropRow {
                    obj_index_1based: (i as u64) + 1,
                    object_index: i as u64,
                    display_class: cls,
                    category: cat,
                    retained: ret_i,
                    child_count,
                    largest_child_retained,
                    largest_child_class: if largest_child_idx != u32::MAX {
                        display_of(largest_child_idx as usize)
                    } else {
                        String::new()
                    },
                    drop_bytes,
                });
            }
        }

        // ── Immediate Dominators ─────────────────────────────────────────────
        if !kids_empty {
            let pci_raw = g.class_idx[i] as usize;
            if pci_raw < class_count {
                let pci = remap[pci_raw] as usize;
                let de = &mut dom_entries[pci];
                de.dom_count += 1;
                de.dom_shallow += g.shallow[i] as u64;
                for &c in kids {
                    let cu = c as usize;
                    let cu_sh = g.shallow[cu] as u64;
                    let cu_ret = class_rollup_retained(g, cu);
                    let cci_raw = g.class_idx[cu] as usize;
                    de.domd_count += 1;
                    de.domd_shallow += cu_sh;
                    if cci_raw < class_count {
                        let cci = remap[cci_raw];
                        let key = ((pci as u64) << 32) | (cci as u64);
                        let e = pair_map.entry(key).or_insert((0, 0, 0));
                        e.0 += 1;
                        e.1 += cu_sh;
                        e.2 += cu_ret;
                    }
                }

                // ── Top-app-dominator collection ─────────────────────────────
                // For jdk/framework classes, walk up g.idom from this object to
                // find the first non-jdk/framework ancestor. Record only the
                // first hit per class — good enough for a display label.
                if !is_own(pci) && ci_to_top_app[pci].is_none() {
                    let mut cur = g.idom[i] as usize;
                    for _ in 0..30 {
                        if cur >= n || g.idom[cur] == undef {
                            break;
                        }
                        let cci_raw2 = g.class_idx[cur] as usize;
                        if cci_raw2 < class_count {
                            let cci2 = remap[cci_raw2] as usize;
                            if is_own(cci2) {
                                ci_to_top_app[pci] = Some(pretty_class_name(&g.class_names[cci2]));
                                break;
                            }
                        }
                        cur = g.idom[cur] as usize;
                    }
                }
            }
        }
    }
    drops.sort_unstable_by(|a, b| {
        b.drop_bytes
            .cmp(&a.drop_bytes)
            .then(a.obj_index_1based.cmp(&b.obj_index_1based))
    });
    drops.truncate(BIG_DROPS_CAP);
    let big_drops = BigDrops {
        threshold,
        rows: drops,
    };

    // ── "(GC Root)" synthetic dominator (BUG-3) ───────────────────────────────
    // The fused pass above only visits nodes with idom != undef (i.e. every
    // REAL reachable object), and for each one looks at ITS dominator children
    // — it never treats vroot itself as a dominator with children. That means
    // top-level dominators (objects whose idom IS vroot — held directly by a
    // GC root with no real intervening object) never appeared as the
    // "dominated" side of any (dominator, dominated) relationship: the
    // Immediate Dominators table had no row for whatever notionally "holds"
    // them, and the two-sided Sankey's LEFT side was blank when centered on
    // such a class (e.g. a Thread object that's itself a GC root).
    //
    // Fix: treat vroot (index n) as one more dominator, using class_count as
    // an out-of-range sentinel class index — rendered as the literal label
    // "(GC Root)" instead of a real class name, both in the ImmediateDominators
    // row and in any ImmDomPair whose dominator side is this sentinel.
    const GC_ROOT_LABEL: &str = "(GC Root)";
    let gc_root_sentinel = class_count; // always out of range for a real class_names index
    let mut gc_root_dom = DomEntry::default();
    {
        let vroot_kids = dom_children(n);
        for &kid in vroot_kids {
            let ku = kid as usize;
            if ku >= n {
                continue;
            }
            let cci_raw = g.class_idx[ku] as usize;
            if cci_raw >= class_count {
                continue;
            }
            let cci = remap[cci_raw] as usize;
            let cu_sh = g.shallow[ku] as u64;
            let cu_ret = class_rollup_retained(g, ku);
            gc_root_dom.domd_count += 1;
            gc_root_dom.domd_shallow += cu_sh;
            let key = ((gc_root_sentinel as u64) << 32) | (cci as u64);
            let e = pair_map.entry(key).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 += cu_sh;
            e.2 += cu_ret;
        }
    }

    let mut order: Vec<usize> = (0..class_count)
        .filter(|&ci| remap[ci] as usize == ci && dom_entries[ci].dom_count > 0)
        .collect();
    order.sort_unstable_by(|&a, &b| {
        dom_entries[b]
            .domd_shallow
            .cmp(&dom_entries[a].domd_shallow)
            .then(dom_entries[b].domd_count.cmp(&dom_entries[a].domd_count))
            .then_with(|| g.class_names[a].cmp(&g.class_names[b]))
            .then(a.cmp(&b))
    });
    order.truncate(IMMEDIATE_DOMINATORS_CAP);
    let mut rows: Vec<ImmediateDominatorRow> = order
        .into_iter()
        .map(|ci| {
            let cls = pretty_class_name(&g.class_names[ci]);
            let category = classifier.classify(&cls).to_string();
            let top_app_dominator = ci_to_top_app[ci].clone().unwrap_or_default();
            ImmediateDominatorRow {
                dominator_class: cls,
                category,
                top_app_dominator,
                dominator_count: dom_entries[ci].dom_count,
                dominated_count: dom_entries[ci].domd_count,
                dominator_shallow: dom_entries[ci].dom_shallow,
                dominated_shallow: dom_entries[ci].domd_shallow,
            }
        })
        .collect();
    // Insert the "(GC Root)" row (if it has any dominated objects) at its
    // correctly sorted position by dominated_shallow desc, then re-truncate —
    // this can only ever displace the current last row, never grow the cap.
    if gc_root_dom.domd_count > 0 {
        let gc_row = ImmediateDominatorRow {
            dominator_class: GC_ROOT_LABEL.to_string(),
            category: String::new(),
            top_app_dominator: String::new(),
            // The GC-root "system" has no shallow heap of its own — it is not
            // a real object, so dominator_count/dominator_shallow stay 0.
            dominator_count: 0,
            dominated_count: gc_root_dom.domd_count,
            dominator_shallow: 0,
            dominated_shallow: gc_root_dom.domd_shallow,
        };
        let pos = rows
            .iter()
            .position(|r| r.dominated_shallow <= gc_root_dom.domd_shallow)
            .unwrap_or(rows.len());
        rows.insert(pos.min(rows.len()), gc_row);
        rows.truncate(IMMEDIATE_DOMINATORS_CAP);
    }
    // Sort pairs by dominated_retained desc, cap.
    let mut pairs_vec: Vec<ImmDomPair> = pair_map
        .into_iter()
        .map(|(key, (cnt, shl, ret))| {
            let pci = (key >> 32) as usize;
            let cci = (key & 0xFFFF_FFFF) as usize;
            let (dom_cls, dominator_category, top_app_dominator) = if pci == gc_root_sentinel {
                (GC_ROOT_LABEL.to_string(), String::new(), String::new())
            } else {
                let cls = pretty_class_name(&g.class_names[pci]);
                let cat = classifier.classify(&cls).to_string();
                let top_app = ci_to_top_app
                    .get(pci)
                    .and_then(|v| v.clone())
                    .unwrap_or_default();
                (cls, cat, top_app)
            };
            let empty_name = String::new();
            let dom_class_name = pretty_class_name(if cci < class_count {
                &g.class_names[cci]
            } else {
                &empty_name
            });
            let dominated_category = if cci < class_count {
                classifier.classify(&dom_class_name).to_string()
            } else {
                String::new()
            };
            ImmDomPair {
                dominator_class: dom_cls,
                dominator_category,
                dominated_class: dom_class_name,
                dominated_category,
                top_app_dominator,
                pair_count: cnt,
                dominated_shallow: shl,
                dominated_retained: ret,
            }
        })
        .collect();
    pairs_vec.sort_unstable_by(|a, b| {
        b.dominated_retained
            .cmp(&a.dominated_retained)
            .then(a.dominator_class.cmp(&b.dominator_class))
            .then(a.dominated_class.cmp(&b.dominated_class))
            .then(b.dominated_shallow.cmp(&a.dominated_shallow))
            .then(b.pair_count.cmp(&a.pair_count))
            .then_with(|| a.top_app_dominator.cmp(&b.top_app_dominator))
    });
    let pairs_total_count = pairs_vec.len() as u64;
    // Beyond the first IMDOM_PAIRS_ALWAYS rows keep only pairs that account
    // for a noticeable share of the heap: the long tail of KB-sized pairs was
    // most of the 20k rows (and of the report size) but never worth a pivot.
    let min_bytes = total_shallow / IMDOM_PAIRS_MIN_HEAP_FRACTION;
    let mut kept = 0usize;
    pairs_vec.retain(|p| {
        kept += 1;
        kept <= IMDOM_PAIRS_ALWAYS || p.dominated_retained.max(p.dominated_shallow) >= min_bytes
    });
    let pairs_truncated =
        pairs_vec.len() as u64 != pairs_total_count || pairs_vec.len() > IMDOM_PAIRS_CAP;
    pairs_vec.truncate(IMDOM_PAIRS_CAP);
    let immediate_dominators = ImmediateDominators {
        rows,
        pairs: pairs_vec,
        pairs_truncated,
        pairs_total_count,
    };

    DominatorAnalysis {
        big_drops,
        immediate_dominators,
        longest_chain_depth,
    }
}

/// Decode a raw `java.lang.Thread.threadStatus` value into a MAT-style state
/// label like `[alive, runnable]`. The low bits are the JVMTI thread-state bit
/// field (`JVMTI_THREAD_STATE_*`). Mirrors Eclipse MAT's `getThreadState`.
fn thread_state_label(status: i32) -> String {
    // JVMTI thread-state bit constants.
    const ALIVE: i32 = 0x0001;
    const TERMINATED: i32 = 0x0002;
    const RUNNABLE: i32 = 0x0004;
    const BLOCKED_ON_MONITOR: i32 = 0x0400;
    const WAITING: i32 = 0x0080;
    const WAITING_INDEFINITELY: i32 = 0x0010;
    const WAITING_WITH_TIMEOUT: i32 = 0x0020;
    const SLEEPING: i32 = 0x0040;
    const IN_OBJECT_WAIT: i32 = 0x0100;
    const PARKED: i32 = 0x0200;

    let mut parts: Vec<&str> = Vec::new();
    if status & ALIVE != 0 {
        parts.push("alive");
    }
    if status & TERMINATED != 0 {
        parts.push("terminated");
    }
    if status & RUNNABLE != 0 {
        parts.push("runnable");
    }
    if status & BLOCKED_ON_MONITOR != 0 {
        parts.push("blocked on monitor");
    }
    if status & WAITING != 0 {
        parts.push("waiting");
    }
    if status & WAITING_INDEFINITELY != 0 {
        parts.push("waiting indefinitely");
    }
    if status & WAITING_WITH_TIMEOUT != 0 {
        parts.push("waiting with timeout");
    }
    if status & SLEEPING != 0 {
        parts.push("sleeping");
    }
    if status & IN_OBJECT_WAIT != 0 {
        parts.push("in Object.wait");
    }
    if status & PARKED != 0 {
        parts.push("parked");
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("[{}]", parts.join(", "))
    }
}

/// Aggregate per-object allocation stack-trace serials into per-site totals.
/// Skips serial 0 (no allocation info) and unreachable objects (idom ==
/// u32::MAX): only GC-reachable objects carry alloc-site statistics, so the
/// totals stay cross-checkable against the histogram / OQL (`SUM(@usedHeapSize)`)
/// instead of silently counting garbage the dominator pass already excluded.
/// Returns `traces_present: false` with an empty site list when every reachable
/// object has serial 0 (allocation tracking off). Otherwise sorts by object
/// count desc (tie-break retained_total desc, then stack_serial asc), keeps the
/// top `top_n`, and resolves frame lines from `g.alloc_frames_by_serial`.
pub fn build_alloc_sites(g: &Graph, top_n: usize) -> AllocSites {
    build_alloc_sites_from(g, top_n, g.alloc_stack_serial.iter().copied())
}

/// Streaming accumulator for alloc-site aggregation. Objects are fed one serial
/// at a time in index order via [`AllocAgg::push`]; [`AllocAgg::finish`] produces
/// the top-N `AllocSites`. This lets the big-dump path feed serials as they are
/// stream-decompressed from a deflate blob (via `CompressedU32::for_each_u32`),
/// never materialising a second ~2GB buffer alongside the decompressed bytes.
pub struct AllocAgg<'g> {
    g: &'g Graph,
    top_n: usize,
    idx: usize,
    // (object_count, shallow_total, retained_total) keyed by stack serial.
    agg: std::collections::HashMap<u32, (u64, u64, u64)>,
}

impl<'g> AllocAgg<'g> {
    pub fn new(g: &'g Graph, top_n: usize) -> Self {
        Self {
            g,
            top_n,
            idx: 0,
            agg: std::collections::HashMap::new(),
        }
    }

    /// Feed the serial for the next object index (in index order).
    pub fn push(&mut self, serial: u32) {
        let i = self.idx;
        self.idx += 1;
        if serial == 0 {
            return;
        }
        // Guard against a blob/graph length mismatch: `i` tracks the number of
        // serials streamed in, which must equal the object count. If a corrupt
        // or mismatched alloc-serial blob decodes to more entries than the
        // graph has objects, index directly would panic; skip the overrun
        // instead so aggregation degrades gracefully rather than crashing.
        if i >= self.g.shallow.len() {
            return;
        }
        // Reachable-only accounting: an object with no dominator (idom ==
        // u32::MAX) is garbage the rest of the report (histogram, leak
        // suspects, OQL) excludes, so alloc-site totals must exclude it too.
        // All four callers run with `g.idom` live (before build_model drops
        // it); when `idom` is unavailable the fallback counts every object.
        if i < self.g.idom.len() && self.g.idom[i] == u32::MAX {
            return;
        }
        let e = self.agg.entry(serial).or_insert((0, 0, 0));
        e.0 += 1;
        e.1 += self.g.shallow[i] as u64;
        e.2 += self.g.retained[i];
    }

    pub fn finish(mut self) -> AllocSites {
        // A trace without frames says "allocated somewhere" for every object it
        // covers (HotSpot attaches one dummy frameless trace to every object
        // when allocation tracking is off). It is no information: drop it, and
        // report "no traces" when nothing else is left.
        if let Some(frames) = self.g.alloc_frames_by_serial.as_ref() {
            self.agg
                .retain(|serial, _| frames.get(serial).is_some_and(|f| !f.is_empty()));
        }
        if self.agg.is_empty() {
            return AllocSites {
                traces_present: false,
                sites: vec![],
            };
        }
        let empty_frames: Vec<String> = Vec::new();
        let mut sites: Vec<AllocSite> = self
            .agg
            .into_iter()
            .map(
                |(stack_serial, (object_count, shallow_total, retained_total))| {
                    let frames = self
                        .g
                        .alloc_frames_by_serial
                        .as_ref()
                        .and_then(|m| m.get(&stack_serial))
                        .cloned()
                        .unwrap_or_else(|| empty_frames.clone());
                    AllocSite {
                        stack_serial,
                        frames,
                        object_count,
                        shallow_total,
                        retained_total,
                    }
                },
            )
            .collect();
        // Deterministic ordering: object_count desc, then retained_total desc,
        // then stack_serial asc.
        sites.sort_by(|a, b| {
            b.object_count
                .cmp(&a.object_count)
                .then_with(|| b.retained_total.cmp(&a.retained_total))
                .then_with(|| a.stack_serial.cmp(&b.stack_serial))
        });
        sites.truncate(self.top_n);
        AllocSites {
            traces_present: true,
            sites,
        }
    }
}

/// True when at least one allocation stack trace in the dump has frames.
/// When false, alloc-site aggregation cannot produce anything useful and the
/// per-object serial stream (one pass over all objects) can be skipped.
pub fn alloc_traces_have_frames(g: &Graph) -> bool {
    g.alloc_frames_by_serial
        .as_ref()
        .is_some_and(|m| m.values().any(|f| !f.is_empty()))
}

/// Core alloc-site aggregation, parameterised by the per-object serial source
/// (`serials` yields one serial per object index, in index order). This lets the
/// caller feed serials either from the dense `g.alloc_stack_serial` Vec or by
/// streaming them out of a decompressed byte buffer — avoiding materialising a
/// second ~2GB `Vec<u32>` alongside the decompressed bytes on the big dump.
pub(crate) fn build_alloc_sites_from<I: Iterator<Item = u32>>(
    g: &Graph,
    top_n: usize,
    serials: I,
) -> AllocSites {
    let mut agg = AllocAgg::new(g, top_n);
    for serial in serials {
        agg.push(serial);
    }
    agg.finish()
}

/// Resolve each thread stack into a `ThreadInfo`. The thread's class name is
/// looked up via its object index (`u32::MAX` = unresolved). Small: one entry
/// per stack trace.
pub(crate) fn build_thread_overview(g: &Graph, total_shallow: u64) -> ThreadOverview {
    let threads = g
        .thread_stacks
        .iter()
        .map(|t| {
            let class_name = if t.thread_obj_idx == u32::MAX {
                None
            } else {
                g.class_idx
                    .get(t.thread_obj_idx as usize)
                    .and_then(|&ci| g.class_names.get(ci as usize))
                    .map(|s| pretty_class_name(s))
            };
            let local_objects = Some(
                g.thread_local_samples
                    .get(&t.thread_serial)
                    .map(|idxs| {
                        let mut objs: Vec<ThreadLocalObj> = idxs
                            .iter()
                            .map(|&li| {
                                let display_class = g
                                    .class_idx
                                    .get(li as usize)
                                    .and_then(|&ci| g.class_names.get(ci as usize))
                                    .map(|s| pretty_class_name(s))
                                    .unwrap_or_else(|| "<unknown>".to_string());
                                ThreadLocalObj {
                                    obj_index_1based: li as usize + 1,
                                    object_index: li as usize,
                                    display_class,
                                    shallow: g.shallow[li as usize] as u64,
                                    retained: g.retained[li as usize],
                                }
                            })
                            .collect();
                        // Retained desc; tie-break on 1-based index asc for determinism.
                        objs.sort_by(|a, b| {
                            b.retained
                                .cmp(&a.retained)
                                .then(a.obj_index_1based.cmp(&b.obj_index_1based))
                        });
                        objs
                    })
                    .unwrap_or_default(),
            );

            // Thread object footprint (shallow/retained) from its heap index.
            let (shallow, retained) = if t.thread_obj_idx == u32::MAX {
                (0, 0)
            } else {
                let idx = t.thread_obj_idx as usize;
                (
                    g.shallow.get(idx).copied().unwrap_or(0) as u64,
                    g.retained.get(idx).copied().unwrap_or(0),
                )
            };

            // Always-on Thread properties (daemon/priority/state/context loader).
            let props = g.thread_props.get(&t.thread_serial);
            let is_daemon = props.map(|p| p.is_daemon).unwrap_or(false);
            let priority = props.map(|p| p.priority).unwrap_or(0);
            let thread_state = props
                .map(|p| thread_state_label(p.thread_status))
                .unwrap_or_default();
            let context_class_loader = props
                .map(|p| p.context_loader_addr)
                .filter(|&a| a != 0)
                .map(|addr| loader_label_for_addr(g, addr));

            // Gated per-frame significant locals (only when --thread-locals ran).
            let (significant_frames, max_local_retained) =
                build_significant_frames(g, t, total_shallow);

            // Dominant retained class: aggregate local_objects by class, pick the
            // class with the highest total retained (best-effort from the sample).
            let dominant_retained_class = {
                let objs = local_objects.as_deref().unwrap_or(&[]);
                let mut class_retained: std::collections::HashMap<&str, u64> =
                    std::collections::HashMap::new();
                for obj in objs {
                    *class_retained
                        .entry(obj.display_class.as_str())
                        .or_insert(0) += obj.retained;
                }
                // Ties (equal retained, common for identical virtual threads)
                // break by class name: HashMap iteration order is random, so
                // max_by_key alone picked a different class run to run.
                class_retained
                    .into_iter()
                    .max_by(|(ca, ra), (cb, rb)| ra.cmp(rb).then_with(|| cb.cmp(ca)))
                    .map(|(cls, _)| cls.to_string())
                    .unwrap_or_default()
            };

            ThreadInfo {
                thread_serial: t.thread_serial,
                name: g
                    .thread_props
                    .get(&t.thread_serial)
                    .map(|p| p.name.clone())
                    .filter(|s| !s.is_empty()),
                class_name,
                frames: t.frames.clone(),
                local_root_count: g
                    .thread_local_counts
                    .get(&t.thread_serial)
                    .copied()
                    .unwrap_or(0),
                local_objects,
                shallow,
                retained,
                max_local_retained,
                context_class_loader,
                is_daemon,
                priority,
                thread_state,
                dominant_retained_class,
                significant_frames,
            }
        })
        .collect();
    ThreadOverview { threads }
}

/// Resolve a context-class-loader object address to a display label
/// `ClassName @ 0xADDR`. Falls back to a bare address when the class of the
/// loader object cannot be resolved.
fn loader_label_for_addr(g: &Graph, addr: u64) -> String {
    // loader_labels is keyed by loader object address → its class NAME label.
    if let Some(label) = g.loader_labels.get(&addr) {
        return format!("{label} @ {addr:#x}");
    }
    format!("@ {addr:#x}")
}

/// Build the per-frame significant-locals interleave for one thread from the
/// gated `thread_local_frame_samples`. Returns the frames (top-first) with their
/// significant local objects (retained desc) plus the max local retained. Empty
/// when `--thread-locals` was not set (the gated map is empty).
fn build_significant_frames(
    g: &Graph,
    t: &crate::pass2::ThreadStack,
    total_shallow: u64,
) -> (Vec<SignificantFrame>, u64) {
    use std::collections::BTreeMap;
    let Some(pairs) = g.thread_local_frame_samples.get(&t.thread_serial) else {
        return (Vec::new(), 0);
    };
    if pairs.is_empty() {
        return (Vec::new(), 0);
    }
    // Group local indices by frame_number (u32::MAX = no-frame bucket, rendered last).
    let mut by_frame: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for &(frame_number, local_idx) in pairs {
        by_frame.entry(frame_number).or_default().push(local_idx);
    }

    let mut max_local_retained: u64 = 0;
    let mut frames_out: Vec<SignificantFrame> = Vec::new();
    for (&frame_number, locals) in &by_frame {
        // Frame label: the rendered frame line, or a synthetic label for the
        // no-frame bucket (JNI locals / native stack / thread block).
        let frame = if frame_number == u32::MAX {
            "<no frame> (JNI local / native stack)".to_string()
        } else {
            t.frames
                .get(frame_number as usize)
                .cloned()
                .unwrap_or_else(|| format!("<frame #{frame_number}>"))
        };
        let mut locals_out: Vec<SignificantLocal> = locals
            .iter()
            .map(|&li| {
                let display_class = g
                    .class_idx
                    .get(li as usize)
                    .and_then(|&ci| g.class_names.get(ci as usize))
                    .map(|s| pretty_class_name(s))
                    .unwrap_or_else(|| "<unknown>".to_string());
                let retained = g.retained.get(li as usize).copied().unwrap_or(0);
                max_local_retained = max_local_retained.max(retained);
                let pct = if total_shallow > 0 {
                    retained as f64 / total_shallow as f64 * 100.0
                } else {
                    0.0
                };
                SignificantLocal {
                    display_class: pretty_class_name(&display_class),
                    retained,
                    pct,
                }
            })
            .collect();
        // Retained desc, tie-break class name asc for determinism.
        locals_out.sort_by(|a, b| {
            b.retained
                .cmp(&a.retained)
                .then(a.display_class.cmp(&b.display_class))
        });
        // "Significant": small locals (a 40 B String) say nothing about where
        // memory goes and made this the bulk of the thread section.
        locals_out.retain(|l| l.retained >= SIGNIFICANT_LOCAL_MIN_BYTES);
        locals_out.truncate(SIGNIFICANT_LOCALS_PER_FRAME);
        if locals_out.is_empty() {
            continue;
        }
        frames_out.push(SignificantFrame {
            frame,
            locals: locals_out,
        });
    }
    (frames_out, max_local_retained)
}

/// Compute the heap fragmentation ratio: unreachable shallow heap as a fraction
/// of total heap (reachable + unreachable). Returns 0.0 for an empty heap.
fn compute_fragmentation_ratio(total_shallow: u64, unreachable_shallow: u64) -> f64 {
    let denom = total_shallow + unreachable_shallow;
    if denom == 0 {
        0.0
    } else {
        unreachable_shallow as f64 / denom as f64
    }
}

/// Compute the retained heap share of the single largest class in integer basis
/// points (100 bp = 1%). The histogram must already be sorted by retained
/// descending (as produced by `build_system_overview`). Returns 0 when empty.
fn compute_top_class_concentration_bp(
    histogram: &[crate::report::HistRow],
    total_retained: u64,
) -> u32 {
    if total_retained == 0 {
        return 0;
    }
    histogram
        .first()
        .map(|r| ((r.retained.saturating_mul(10_000)) / total_retained).min(10_000) as u32)
        .unwrap_or(0)
}

/// Aggregate all "System Overview" scalars, the class histogram, and the
/// derived breakdowns (GC-roots-by-type, heap composition, dominator-depth
/// histogram, retention concentration, loader rollup, duplicate classes) in a
/// bounded set of passes over the graph. Injects MAT's synthetic
/// `<system class loader>` object where MAT counts it, so totals match bit-exactly.
fn build_system_overview(
    g: &Graph,
    depth_counts: &[u64],
    top_n: usize,
    hist_root_path_top: usize,
    classifier: &crate::classify::Classifier,
) -> (
    SystemOverview,
    Vec<u32>,
    Vec<crate::report::SelfReferentialClassRow>,
    Vec<crate::report::CategoryRollup>,
) {
    let n = g.n;

    // Count reachable objects and total shallow; track unreachable in the same loop.
    // Hoisted here (also used by the reachable class histogram below) so the
    // duplicate-row remap is computed once.
    let class_count = g.class_names.len();
    // Fold duplicate `java/lang/Class` rows (primitive-type Class mirrors are
    // parsed as plain instances in a separate row) into the single canonical
    // row so histograms count by object type, matching MAT.
    let remap = class_row_remap(g);
    let mut total_objects: u64 = 0;
    let mut total_shallow: u64 = 0;
    let mut unreachable_count: u64 = 0;
    let mut unreachable_shallow: u64 = 0;
    let mut unreach_count: Vec<u64> = vec![0; class_count];
    let mut unreach_shallow: Vec<u64> = vec![0; class_count];
    const KIND_ORDER: [&str; 4] = [
        "Instances",
        "Object Arrays",
        "Primitive Arrays",
        "Class Objects",
    ];
    // Composition bucket index for object `i`, given its already-computed
    // Precompute a kind bucket per class row (0=Instances, 1=Object Arrays,
    // 2=Primitive Arrays). Vec<u8> of size class_count fits in L1 cache, replacing
    // the per-object class_names string lookup in the hot fused loop.
    // Class Objects (bucket 3) are identified by repr != MAX at call time.
    let kind_cache: Vec<u8> = g
        .class_names
        .iter()
        .map(|raw| {
            if is_prim_array_desc(raw) {
                2
            } else if raw.starts_with('[') {
                1
            } else {
                0
            }
        })
        .collect();
    let kind_idx_of = |ci_raw: usize, repr: u32| -> usize {
        if repr != u32::MAX {
            return 3; // Class Objects
        }
        if ci_raw < class_count {
            kind_cache[ci_raw] as usize
        } else {
            0
        }
    };
    let mut comp_objs = [0u64; 4];
    let mut comp_sh = [0u64; 4];
    // Same kind buckets, but for the UNREACHABLE heap (mirrors comp_objs/comp_sh).
    let mut unreach_comp_objs = [0u64; 4];
    let mut unreach_comp_sh = [0u64; 4];
    // Per primitive-element-type breakdown for unreachable prim arrays:
    // keys are human names like "byte[]"; collected then sorted by shallow desc.
    let mut unreach_prim_by_type: std::collections::HashMap<&'static str, (u64, u64)> =
        std::collections::HashMap::new();
    // retention_concentration: top-100 buffer instead of a ~2.6GB Vec<u64>.
    // Stores the top-100 retained values sorted descending (buf[0] = max,
    // buf[len-1] = current minimum). Only the minimum slot is ever evicted.
    // After the loop: total_retained / prefix sums / num_ge_1pct are all
    // derived from this tiny buffer — no 329M-element sort.
    let vroot_u32 = n as u32;
    let undef_u32 = u32::MAX;
    let mut top100_buf = [0u64; 100];
    let mut top100_len: usize = 0;
    let mut top_total_retained: u64 = 0;
    // classes_loaded and classloaders_loaded (class-object walk)
    let mut classes_loaded: u64 = 0;
    let mut loader_set: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Class histogram — fused into a single struct so all 5 per-class writes
    // during the O(n) loop below touch ONE cache line per class instead of 5.
    // 40 bytes × class_count ≈ 4 MB for a typical large dump — fits in L2.
    #[derive(Clone)]
    struct ClassHistEntry {
        count: u64,
        shallow: u64,
        retained: u64,
        max_shallow: u64,
        incoming_ref: u64,
        // How many instances of this class have a dominator-tree ancestor
        // that is ALSO an instance of this same class (has_same_class_ancestor
        // == true). Tallied for free in the same fused loop that already
        // reads this bit to exclude nested instances from `retained` (see
        // SelfReferentialClassAccumulation in triage.rs, which reads this via
        // the derived `SelfReferentialClassRow` list built after the loop).
        same_class_ancestor_count: u64,
    }
    let mut hist: Vec<ClassHistEntry> = vec![
        ClassHistEntry {
            count: 0,
            shallow: 0,
            retained: 0,
            max_shallow: 0,
            incoming_ref: 0,
            same_class_ancestor_count: 0,
        };
        class_count
    ];
    // Highest-retained reachable object per raw class index (keyed by ci_raw,
    // not remapped). Built during the fused loop; replaces the second O(n)
    // scan in the root_path block below. (u32::MAX, 0) = no object seen yet.
    let mut best_obj_per_ci: Vec<(u32, u64)> = vec![(u32::MAX, 0); class_count];
    for (ci_raw, &cnt) in g.incoming_refs_per_class.iter().enumerate() {
        if ci_raw < class_count {
            hist[remap[ci_raw] as usize].incoming_ref += cnt;
        }
    }

    // Pre-size with depth_counts[0] (= #objects at dom-depth 1 = #top-level
    // dominators) to avoid repeated reallocs during the O(n) push loop.
    let tl_cap = depth_counts.first().copied().unwrap_or(0) as usize;
    let mut top_level_list: Vec<u32> = Vec::with_capacity(tl_cap);
    // Single fused pass over all objects — computes totals, composition,
    // top-level retained, class histogram, and class-loader rollup together
    // to avoid 5 separate O(n) scans on large dumps.
    for i in 0..n {
        let id = g.idom[i];
        let sh = g.shallow[i] as u64;
        let ci_raw = g.class_idx[i] as usize;
        // Inline the class_obj_repr fast-filter using the already-loaded ci_raw,
        // avoiding a second g.class_idx[i] read. HashMap probe only for Class objects.
        let repr: u32 = if g.jlc_idx != undef_u32 && ci_raw as u32 != g.jlc_idx {
            undef_u32
        } else {
            g.class_obj_class_idx
                .get(&(i as u32))
                .copied()
                .unwrap_or(undef_u32)
        };
        if id != undef_u32 {
            total_objects += 1;
            total_shallow += sh;
            let b = kind_idx_of(ci_raw, repr);
            comp_objs[b] += 1;
            comp_sh[b] += sh;
            // Retention concentration: maintain top-100 buffer (no 329M Vec).
            if id == vroot_u32 {
                let ret = g.retained[i];
                top_level_list.push(i as u32);
                top_total_retained += ret;
                // Insert into sorted-descending top100_buf if it belongs.
                if top100_len < 100 {
                    top100_buf[top100_len] = ret;
                    top100_len += 1;
                    // Insertion-sort the new element into position.
                    let mut j = top100_len - 1;
                    while j > 0 && top100_buf[j] > top100_buf[j - 1] {
                        top100_buf.swap(j, j - 1);
                        j -= 1;
                    }
                } else if ret > top100_buf[99] {
                    // Evict minimum, insert new value, bubble up.
                    top100_buf[99] = ret;
                    let mut j = 99usize;
                    while j > 0 && top100_buf[j] > top100_buf[j - 1] {
                        top100_buf.swap(j, j - 1);
                        j -= 1;
                    }
                }
            }
            // Class histogram
            if ci_raw < class_count {
                let ci = remap[ci_raw] as usize;
                let h = &mut hist[ci];
                h.count += 1;
                h.shallow += sh;
                if sh > h.max_shallow {
                    h.max_shallow = sh;
                }
                let ret_i = g.retained[i];
                let has_same = g.has_same_class_ancestor.get(i);
                if !has_same {
                    h.retained += ret_i;
                }
                if has_same {
                    h.same_class_ancestor_count += 1;
                }
                // Track highest-retained object per raw class (for root_path).
                if ret_i > best_obj_per_ci[ci_raw].1 {
                    best_obj_per_ci[ci_raw] = (i as u32, ret_i);
                }
            }
            // Class object: add its retained to the represented class row,
            // and track classes_loaded / loader set.
            if repr != undef_u32 {
                if (repr as usize) < class_count {
                    let ci = remap[repr as usize] as usize;
                    hist[ci].retained += g.retained[i];
                }
                classes_loaded += 1;
                // `repr` IS `class_obj_class_idx[i]`, so reuse it as the row
                // index instead of re-probing the map.
                let lid = g.class_loader_id.get(repr as usize).copied().unwrap_or(0);
                loader_set.insert(lid);
            }
        } else {
            unreachable_count += 1;
            unreachable_shallow += sh;
            let b = kind_idx_of(ci_raw, repr);
            unreach_comp_objs[b] += 1;
            unreach_comp_sh[b] += sh;
            // Track prim-array sub-types for the composition chart.
            if b == 2 {
                if let Some(raw) = g.class_names.get(ci_raw) {
                    let human: &'static str = match raw.as_str() {
                        "[B" => "byte[]",
                        "[I" => "int[]",
                        "[C" => "char[]",
                        "[J" => "long[]",
                        "[D" => "double[]",
                        "[F" => "float[]",
                        "[S" => "short[]",
                        "[Z" => "boolean[]",
                        _ => "prim[]",
                    };
                    let e = unreach_prim_by_type.entry(human).or_insert((0, 0));
                    e.0 += 1;
                    e.1 += sh;
                }
            }
            if ci_raw < class_count {
                let ci = remap[ci_raw] as usize;
                unreach_count[ci] += 1;
                unreach_shallow[ci] += sh;
            }
        }
    }
    let classloaders_loaded = loader_set.len() as u64;

    // MAT materializes a synthetic <system class loader> object at 0x0
    // (class java/lang/ClassLoader, no HPROF record). Inject its count +
    // shallow so total_objects/total_shallow match MAT bit-exactly. The
    // object has no outbound edges, so nothing else (gc_roots, retained,
    // classes_loaded) is affected — see build_system_overview docs.
    if let Some(sz) = g.system_classloader_shallow {
        total_objects += 1;
        total_shallow += sz as u64;
    }

    let gc_roots = (g
        .gc_root_indices
        .len()
        .saturating_sub(g.synthetic_root_count)) as u64;
    // Break the roots down by HPROF type. Synthetic roots the analyzer injects
    // are all ROOT_SYSTEM_CLASS; subtract them from that bucket so the rows sum
    // to the reported `gc_roots` scalar. Sort by count desc, then label asc.
    let gc_roots_by_type = {
        let mut counts: std::collections::HashMap<&'static str, u64> =
            std::collections::HashMap::new();
        for &ty in &g.gc_root_types {
            *counts.entry(gc_root_type_label(ty)).or_insert(0) += 1;
        }
        if g.synthetic_root_count > 0 {
            let sys = gc_root_type_label(crate::types::heap::ROOT_SYSTEM_CLASS);
            if let Some(c) = counts.get_mut(sys) {
                *c = c.saturating_sub(g.synthetic_root_count as u64);
                if *c == 0 {
                    counts.remove(sys);
                }
            }
        }
        let mut rows: Vec<GcRootTypeRow> = counts
            .into_iter()
            .map(|(root_type, count)| GcRootTypeRow {
                root_type: root_type.to_string(),
                count,
            })
            .collect();
        rows.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.root_type.cmp(&b.root_type))
        });
        rows
    };
    // B5: heap composition by kind. Fixed 4-bucket order.
    let heap_composition = {
        let mut objs = comp_objs;
        let mut sh = comp_sh;
        // Synthetic <system class loader> counts as an Instance, matching how
        // total_objects/total_shallow count it above.
        if let Some(sz) = g.system_classloader_shallow {
            let b = 0; // "Instances" bucket in KIND_ORDER
            objs[b] += 1;
            sh[b] += sz as u64;
        }
        let by_kind = KIND_ORDER
            .iter()
            .enumerate()
            .filter(|&(b, _)| objs[b] > 0)
            .map(|(b, &k)| KindStat {
                kind: k.to_string(),
                objects: objs[b],
                shallow_heap: sh[b],
            })
            .collect();
        HeapComposition {
            by_kind,
            prim_array_by_type: vec![],
        }
    };
    // Unreachable-heap composition by kind (mirrors heap_composition; no
    // synthetic class-loader injection — that object is always reachable).
    let unreachable_composition = {
        let by_kind = KIND_ORDER
            .iter()
            .enumerate()
            .filter(|&(b, _)| unreach_comp_objs[b] > 0)
            .map(|(b, &k)| KindStat {
                kind: k.to_string(),
                objects: unreach_comp_objs[b],
                shallow_heap: unreach_comp_sh[b],
            })
            .collect();
        // Per-type breakdown for primitive arrays; sort by shallow desc,
        // include only when 2+ distinct types are present.
        let mut prim_array_by_type: Vec<KindStat> = unreach_prim_by_type
            .into_iter()
            .map(|(name, (objects, shallow_heap))| KindStat {
                kind: name.to_string(),
                objects,
                shallow_heap,
            })
            .collect();
        prim_array_by_type.sort_by(|a, b| {
            b.shallow_heap
                .cmp(&a.shallow_heap)
                .then_with(|| a.kind.cmp(&b.kind))
        });
        if prim_array_by_type.len() < 2 {
            prim_array_by_type.clear();
        }
        HeapComposition {
            by_kind,
            prim_array_by_type,
        }
    };
    // B2: dominator-depth histogram (depth = # idom hops up to vroot; 1 =
    // directly under vroot). The per-depth counts were tallied for free during
    // compute_retained's dominator-tree DFS (depth_counts[d-1] = objects at
    // depth d), so no separate ~2GB per-object memo scan runs here. Emit only
    // non-empty buckets, ascending by depth — identical to the old BTreeMap
    // output (which likewise skipped absent depths).
    let dominator_depth_histogram: Vec<DepthBucket> = depth_counts
        .iter()
        .enumerate()
        .filter(|&(_, &objects)| objects > 0)
        .map(|(i, &objects)| DepthBucket {
            depth: (i + 1) as u32,
            objects,
        })
        .collect();
    // B3: retention concentration over top-level dominators (idom == vroot).
    let retention_concentration = {
        let denom = total_shallow.max(1);
        let bp = |sum: u64| -> u32 { ((sum as u128 * 10_000) / denom as u128) as u32 };
        let top_k = |k: usize| -> u64 { top100_buf[..top100_len.min(k)].iter().sum() };
        let total_retained = top_total_retained;
        let one_pct = denom / 100;
        // Count objects with retained >= one_pct.  The top-100 buffer covers the
        // common case (one_pct > top100_buf[99] || top100_len < 100); the rare
        // fallback re-scans all top-level dominators only when many objects exceed
        // the 1%-of-total-shallow threshold.
        let num_objects_ge_1pct = if one_pct == 0 {
            // Degenerate: total_shallow is 0, threshold is 0, every top-level
            // dominator with retained >= 0 qualifies — i.e., all of them.
            let mut cnt = 0u64;
            for i in 0..n {
                if g.idom[i] == vroot_u32 {
                    cnt += 1;
                }
            }
            cnt
        } else if top100_len < 100 || top100_buf[99] < one_pct {
            // All qualifying objects are already in the buffer.
            top100_buf[..top100_len]
                .iter()
                .filter(|&&r| r >= one_pct)
                .count() as u64
        } else {
            // Full scan needed: >= 100 objects exceed the threshold (uncommon).
            let mut cnt = 0u64;
            for i in 0..n {
                if g.idom[i] == vroot_u32 && g.retained[i] >= one_pct {
                    cnt += 1;
                }
            }
            cnt
        };
        let top1_retained = top_k(1);
        let top10_retained = top_k(10);
        let top100_retained = top_k(100);
        RetentionSummary {
            total_retained,
            top1_bp: bp(top1_retained),
            top10_bp: bp(top10_retained),
            top100_bp: bp(top100_retained),
            top1_retained,
            top10_retained,
            top100_retained,
            num_objects_ge_1pct,
        }
    };

    // Inject the synthetic <system class loader> object into its class row so
    // the histogram totals also match MAT. Find the canonical row whose pretty
    // name is java.lang.ClassLoader; add +1 instance / +sz shallow (retained
    // unchanged — the object has no retained subtree).
    if let Some(sz) = g.system_classloader_shallow {
        for ci in 0..class_count {
            if remap[ci] as usize == ci
                && pretty_class_name(&g.class_names[ci]) == "java.lang.ClassLoader"
            {
                hist[ci].count += 1;
                hist[ci].shallow += sz as u64;
                break;
            }
        }
    }

    // Explicit tie-breaker on ascending class index so equal-retained rows are
    // deterministic. No truncation — `histogram_truncated_to` stays None.
    // Skip rows folded into a canonical row (their tallies moved to the
    // canonical `java/lang/Class` row, leaving them empty).
    let mut order: Vec<usize> = (0..class_count)
        .filter(|&ci| remap[ci] as usize == ci)
        .collect();
    order.sort_unstable_by(|&a, &b| {
        hist[b]
            .retained
            .cmp(&hist[a].retained)
            .then_with(|| g.class_names[a].cmp(&g.class_names[b]))
            .then(a.cmp(&b))
    });
    let mut histogram: Vec<HistRow> = order
        .iter()
        .copied()
        .map(|ci| {
            let pretty_class = pretty_class_name(&g.class_names[ci]);
            let category = classifier.classify(&pretty_class).to_string();
            HistRow {
                pretty_class,
                instances: hist[ci].count,
                shallow: hist[ci].shallow,
                retained: hist[ci].retained,
                max_instance_shallow: hist[ci].max_shallow,
                incoming_ref_count: hist[ci].incoming_ref,
                loader_id: g.class_loader_id.get(ci).copied().unwrap_or(0),
                loader_label: {
                    // `ci` is the histogram row index, aligned with class_loader_id.
                    let lid = g.class_loader_id.get(ci).copied().unwrap_or(0);
                    if lid == 0 {
                        Some("<boot>".to_string())
                    } else {
                        g.loader_labels.get(&lid).cloned()
                    }
                },
                superclass: g
                    .class_super_idx
                    .get(ci)
                    .copied()
                    .filter(|&s| s != u32::MAX && (s as usize) < g.class_names.len())
                    .map(|s| pretty_class_name(&g.class_names[s as usize])),
                root_path: None,
                category,
            }
        })
        .collect();

    // Populate root_path for the top-20 histogram rows by retained heap.
    // best_obj_per_ci was built during the fused loop above — no second O(n)
    // scan needed.
    if !g.idom.is_empty() && !g.retained.is_empty() {
        const HIST_ROOT_PATH_DEPTH: usize = 30;

        let top_count = histogram.len().min(hist_root_path_top);

        // Build GC-root type map.
        let mut root_type_of: std::collections::HashMap<u32, u8> = std::collections::HashMap::new();
        for (idx, &ty) in g.gc_root_indices.iter().zip(g.gc_root_types.iter()) {
            root_type_of
                .entry(*idx)
                .and_modify(|e| *e = preferred_root_type(*e, ty))
                .or_insert(ty);
        }

        let vroot = n as u32;

        for hist_pos in 0..top_count {
            let ci = order[hist_pos];
            let (start_obj, _) = if ci < best_obj_per_ci.len() {
                best_obj_per_ci[ci]
            } else {
                (u32::MAX, 0)
            };
            if start_obj == u32::MAX {
                continue;
            }

            let mut chain: Vec<RootPathStep> = Vec::new();
            let mut cur = start_obj;
            for _ in 0..HIST_ROOT_PATH_DEPTH {
                let cur_usize = cur as usize;
                if cur_usize >= n {
                    break;
                }
                let display = {
                    let raw_ci = g.class_idx.get(cur_usize).copied().unwrap_or(0) as usize;
                    if raw_ci < g.class_names.len() {
                        pretty_class_name(&g.class_names[raw_ci])
                    } else {
                        String::new()
                    }
                };
                let retained_val = g.retained.get(cur_usize).copied().unwrap_or(0);
                let root_label: Option<String> = root_type_of
                    .get(&cur)
                    .and_then(|&ty| gc_root_type_label_opt(ty).map(|l| l.to_string()));

                chain.push(RootPathStep {
                    obj_index_1based: cur_usize + 1,
                    object_index: cur_usize,
                    display_class: display,
                    retained: retained_val,
                    root_type_label: root_label.clone(),
                    field_edge: None,
                });

                if root_label.is_some() {
                    break;
                }
                let parent = g.idom.get(cur_usize).copied().unwrap_or(u32::MAX);
                if parent == u32::MAX || parent == vroot || parent == cur {
                    break;
                }
                cur = parent;
            }
            if !chain.is_empty() {
                histogram[hist_pos].root_path = Some(chain);
            }
        }
    }

    // ── Self-referential class detection ──────────────────────────────────────
    // `hist[ci].same_class_ancestor_count` was tallied for free in the fused
    // loop above (same bit read already used to exclude nested instances from
    // the histogram's `retained` column). Surface it here as an explicit,
    // named per-class signal: a class is "self-referential" when a high share
    // of its own instances are nested inside another instance of the same
    // class — a tree/chain-shaped recursive data structure, not independent
    // objects that merely happen to share a class.
    //
    // Stdlib classes are excluded (is_stdlib_class): java.lang.Object[] (any
    // nested array), scala.collection.immutable.$colon$colon (Scala's own
    // linked-list List — every List in every Scala program is
    // "self-referential" by construction), sun.security.util.KnownOIDs (an
    // enum whose constants happen to reference each other in the dominator
    // tree) all trivially satisfy the shape check on almost any dump and
    // would otherwise permanently out-rank the one application-level
    // recursive class a developer can actually act on. Confirmed empirically
    // on dump_2_scala-doku.hprof: without this filter, java.lang.Object[]
    // (11.4 MB, 92% nested) wins over the genuinely-interesting
    // cafesat.asts.core.Trees$ConnectiveApplication (4.1 MB, 80% nested) —
    // an AST, which actually IS a recursive structure worth naming.
    let self_referential_classes: Vec<crate::report::SelfReferentialClassRow> = {
        let mut rows: Vec<crate::report::SelfReferentialClassRow> = order
            .iter()
            .filter_map(|&ci| {
                let h = &hist[ci];
                if h.count < SELF_REF_MIN_INSTANCES || h.retained < SELF_REF_MIN_RETAINED {
                    return None;
                }
                let nested_pct = h.same_class_ancestor_count as f64 / h.count as f64 * 100.0;
                if nested_pct < SELF_REF_MIN_NESTED_PCT {
                    return None;
                }
                let pretty_class = pretty_class_name(&g.class_names[ci]);
                if is_stdlib_class(&pretty_class) {
                    return None;
                }
                Some(crate::report::SelfReferentialClassRow {
                    pretty_class,
                    instances: h.count,
                    nested_instances: h.same_class_ancestor_count,
                    nested_pct,
                    retained: h.retained,
                })
            })
            .collect();
        rows.sort_unstable_by(|a, b| {
            b.retained
                .cmp(&a.retained)
                .then_with(|| a.pretty_class.cmp(&b.pretty_class))
        });
        rows.truncate(SELF_REF_CAP);
        rows
    };

    // ── Classes-by-Category rollup ────────────────────────────────────────────
    // Aggregates the (already-classified) histogram rows by `category` —
    // a bounded reduction (one row per distinct category, typically 2-6),
    // not a new heap pass: `histogram` is already fully built above.
    let category_rollup: Vec<crate::report::CategoryRollup> = {
        let mut by_cat: std::collections::HashMap<&str, (u64, u64, u64, u64)> =
            std::collections::HashMap::new();
        for row in &histogram {
            let e = by_cat.entry(row.category.as_str()).or_insert((0, 0, 0, 0));
            e.0 += 1; // class_count
            e.1 += row.instances;
            e.2 += row.shallow;
            e.3 += row.retained;
        }
        let mut rows: Vec<crate::report::CategoryRollup> = by_cat
            .into_iter()
            .map(|(cat, (class_count, instances, shallow, retained))| {
                crate::report::CategoryRollup {
                    category: cat.to_string(),
                    class_count,
                    instances,
                    shallow,
                    retained,
                    // shallow_pct, not a retained-based percentage — see
                    // CategoryRollup::shallow_pct docs for why: shallow bytes
                    // are mutually exclusive per-object, so they correctly
                    // sum to ~100% across categories; summing `retained`
                    // across many classes does NOT (a class's retained total
                    // already includes its own backing arrays'/children's
                    // retained totals, so it is not a disjoint partition).
                    shallow_pct: if total_shallow > 0 {
                        shallow as f64 / total_shallow as f64 * 100.0
                    } else {
                        0.0
                    },
                }
            })
            .collect();
        // Ties broken by name: `by_cat` is a HashMap, so equal-shallow
        // categories otherwise came out in a different order on every run.
        rows.sort_unstable_by(|a, b| {
            b.shallow
                .cmp(&a.shallow)
                .then_with(|| a.category.cmp(&b.category))
        });
        rows
    };

    // ── Boxed Numbers: filter histogram for Java boxed types ─────────────────
    const BOXED_TYPES: &[&str] = &[
        "java.lang.Integer",
        "java.lang.Long",
        "java.lang.Double",
        "java.lang.Boolean",
        "java.lang.Short",
        "java.lang.Byte",
        "java.lang.Character",
        "java.lang.Float",
        "java.lang.BigInteger",
        "java.lang.BigDecimal",
    ];
    let boxed_numbers: Vec<crate::report::BoxedNumberRow> = {
        let mut rows: Vec<crate::report::BoxedNumberRow> = histogram
            .iter()
            .filter(|r| BOXED_TYPES.contains(&r.pretty_class.as_str()))
            .map(|r| crate::report::BoxedNumberRow {
                pretty_class: r.pretty_class.clone(),
                instances: r.instances,
                total_shallow: r.shallow,
                pct_of_heap_bp: if total_shallow > 0 {
                    ((r.shallow as f64 / total_shallow as f64) * 10_000.0) as u32
                } else {
                    0
                },
                avg_shallow: r.shallow.checked_div(r.instances).unwrap_or(0),
            })
            .collect();
        rows.sort_unstable_by(|a, b| {
            b.total_shallow
                .cmp(&a.total_shallow)
                .then_with(|| a.pretty_class.cmp(&b.pretty_class))
        });
        rows
    };

    // ── Header Overhead: per-class header cost (12/16 B × instances) ─────────
    // compressed_oops is computed later from g.ref_size / g.id_size; derive here.
    let header_bytes: u8 = if g.ref_size < g.id_size { 12 } else { 16 };
    let header_overhead: Vec<crate::report::HeaderOverheadRow> = {
        const HEADER_FLOOR_BYTES: u64 = 1024 * 1024; // 1 MiB total header cost
        const HEADER_PCT_BP_FLOOR: u32 = 3_000; // 30% of shallow
        let mut rows: Vec<crate::report::HeaderOverheadRow> = histogram
            .iter()
            .filter(|r| r.instances > 0 && r.shallow > 0)
            .filter_map(|r| {
                let total_header = r.instances.saturating_mul(header_bytes as u64);
                let header_pct_bp = ((total_header as f64 / r.shallow as f64) * 10_000.0) as u32;
                if header_pct_bp >= HEADER_PCT_BP_FLOOR || total_header >= HEADER_FLOOR_BYTES {
                    Some(crate::report::HeaderOverheadRow {
                        pretty_class: r.pretty_class.clone(),
                        instances: r.instances,
                        header_bytes,
                        total_header_bytes: total_header,
                        header_pct_of_shallow_bp: header_pct_bp,
                        avg_shallow: r.shallow / r.instances,
                    })
                } else {
                    None
                }
            })
            .collect();
        rows.sort_unstable_by(|a, b| {
            b.total_header_bytes
                .cmp(&a.total_header_bytes)
                .then_with(|| a.pretty_class.cmp(&b.pretty_class))
        });
        rows.truncate(30);
        rows
    };

    // Per-class unreachable-objects histogram: capped, shallow-desc. Only
    // canonical rows (remap[ci] == ci) with unreachable objects are emitted.
    // Retained-within-the-forest (if computed by the unreachable_retained stage)
    // is looked up per canonical class row; 0 when the stage did not run.
    let unreach_retained_by_class = g
        .unreachable_retained
        .as_ref()
        .map(|u| &u.retained_by_class);
    // Fold the raw-class-keyed retained map through `remap` into canonical rows
    // once (the histogram merges duplicate class rows into their canonical ci).
    let unreach_retained_canonical: Vec<u64> = {
        let mut v = vec![0u64; class_count];
        if let Some(map) = unreach_retained_by_class {
            for (&rc, &r) in map {
                if (rc as usize) < class_count {
                    let ci = remap[rc as usize] as usize;
                    v[ci] += r;
                }
            }
        }
        v
    };
    let unreachable_histogram: Vec<UnreachableClassRow> = {
        let mut order: Vec<usize> = (0..class_count)
            .filter(|&ci| remap[ci] as usize == ci && unreach_count[ci] > 0)
            .collect();
        order.sort_unstable_by(|&a, &b| {
            unreach_shallow[b]
                .cmp(&unreach_shallow[a])
                .then(unreach_count[b].cmp(&unreach_count[a]))
                .then_with(|| g.class_names[a].cmp(&g.class_names[b]))
                .then(a.cmp(&b))
        });
        order.truncate(UNREACHABLE_HISTOGRAM_CAP);
        order
            .into_iter()
            .map(|ci| {
                let pretty = pretty_class_name(&g.class_names[ci]);
                let category = classifier.classify(&pretty).to_string();
                UnreachableClassRow {
                    pretty_class: pretty,
                    objects: unreach_count[ci],
                    shallow: unreach_shallow[ci],
                    retained: unreach_retained_canonical[ci],
                    category,
                }
            })
            .collect()
    };

    // F2: class-loader rollup + duplicate-class detection. Both are bounded
    // folds over `histogram` (one pass; maps keyed by loader_id / pretty_class,
    // so at most #loaders / #class-names entries — no per-object arrays).
    let (loader_rollup, duplicate_classes) = {
        use std::collections::HashMap;
        const LOADER_CAP: usize = 8;
        // Rollup: aggregate per loader_id.
        let mut roll: HashMap<u64, LoaderRollup> = HashMap::new();
        // Duplicate detection: per pretty_class, the distinct loader ids and
        // (labels, totals) seen. Labels de-duped in first-seen order.
        struct DupAcc {
            loader_ids: std::collections::HashSet<u64>,
            loaders: Vec<String>,
            total_instances: u64,
            total_retained: u64,
            // loader_id -> (label, instances, shallow, retained); capped at
            // LOADER_CAP entries (an existing entry always accumulates).
            per_loader: HashMap<u64, (String, u64, u64, u64)>,
        }
        let mut dup: HashMap<String, DupAcc> = HashMap::new();

        for row in &histogram {
            let e = roll.entry(row.loader_id).or_insert_with(|| LoaderRollup {
                loader_label: row.loader_label.clone(),
                loader_id: row.loader_id,
                class_count: 0,
                instances: 0,
                shallow: 0,
                retained: 0,
            });
            e.class_count += 1;
            e.instances += row.instances;
            e.shallow += row.shallow;
            e.retained += row.retained;

            let d = dup
                .entry(row.pretty_class.clone())
                .or_insert_with(|| DupAcc {
                    loader_ids: std::collections::HashSet::new(),
                    loaders: Vec::new(),
                    total_instances: 0,
                    total_retained: 0,
                    per_loader: HashMap::new(),
                });
            // Duplicate classes come from distinct loaders that often share a
            // loader class name: keep the id so the rows can be told apart.
            let label = match &row.loader_label {
                Some(l) if row.loader_id != 0 => format!("{l} @ {:#x}", row.loader_id),
                Some(l) => l.clone(),
                None => format!("loader@{:#x}", row.loader_id),
            };
            if d.loader_ids.insert(row.loader_id) && d.loaders.len() < LOADER_CAP {
                d.loaders.push(label.clone());
            }
            d.total_instances += row.instances;
            d.total_retained += row.retained;
            if d.per_loader.contains_key(&row.loader_id) || d.per_loader.len() < LOADER_CAP {
                let e = d
                    .per_loader
                    .entry(row.loader_id)
                    .or_insert((label, 0, 0, 0));
                e.1 += row.instances;
                e.2 += row.shallow;
                e.3 += row.retained;
            }
        }

        let mut rollup: Vec<LoaderRollup> = roll.into_values().collect();
        rollup.sort_unstable_by(|a, b| {
            b.retained
                .cmp(&a.retained)
                .then(a.loader_id.cmp(&b.loader_id))
        });
        rollup.truncate(top_n);

        let mut dups: Vec<DuplicateClass> = dup
            .into_iter()
            .filter(|(_, d)| d.loader_ids.len() > 1)
            .map(|(pretty_class, d)| {
                let DupAcc {
                    loader_ids,
                    loaders,
                    total_instances,
                    total_retained,
                    per_loader,
                } = d;
                let mut per_loader: Vec<DuplicateClassLoaderRow> = per_loader
                    .into_iter()
                    .map(
                        |(loader_id, (loader_label, instances, shallow, retained))| {
                            DuplicateClassLoaderRow {
                                loader_label,
                                loader_id,
                                instances,
                                shallow,
                                retained,
                            }
                        },
                    )
                    .collect();
                per_loader.sort_unstable_by(|a, b| {
                    b.retained
                        .cmp(&a.retained)
                        .then(b.instances.cmp(&a.instances))
                        .then(a.loader_id.cmp(&b.loader_id))
                });
                DuplicateClass {
                    pretty_class,
                    loader_count: loader_ids.len() as u64,
                    loaders,
                    total_instances,
                    total_retained,
                    per_loader,
                }
            })
            .collect();
        dups.sort_unstable_by(|a, b| {
            b.total_retained
                .cmp(&a.total_retained)
                .then_with(|| a.pretty_class.cmp(&b.pretty_class))
        });
        dups.truncate(top_n);
        (rollup, dups)
    };

    // Heap-shape scalars.
    let heap_fragmentation_ratio = compute_fragmentation_ratio(total_shallow, unreachable_shallow);
    let top_class_concentration_bp =
        compute_top_class_concentration_bp(&histogram, retention_concentration.total_retained);

    // GC roots retained by type: aggregate retained heap per root type.
    let gc_roots_retained_by_type: Vec<crate::report::GcRootRetainedRow> = {
        use std::collections::HashMap;
        // by_type: root_type_label → (count, retained, HashMap<class_name → (count, retained)>)
        type ByTypeMap = HashMap<String, (u64, u64, HashMap<String, (u64, u64)>)>;
        let mut by_type: ByTypeMap = HashMap::new();
        // An object can be rooted several times (a thread object is usually
        // also a JNI global). Counting it under every type made the rows
        // overlap and named "JNI Global" as holding 85% of a heap that was
        // really held by thread objects. Attribute each object to its single
        // most explanatory root type instead (see `root_type_rank`).
        let mut best: HashMap<u32, (u8, &'static str)> = HashMap::new();
        for (&idx, &ty) in g.gc_root_indices.iter().zip(g.gc_root_types.iter()) {
            if let Some(label) = gc_root_type_label_opt(ty) {
                let rank = root_type_rank(label);
                let e = best.entry(idx).or_insert((rank, label));
                if rank < e.0 {
                    *e = (rank, label);
                }
            }
        }
        let mut best: Vec<(u32, &'static str)> =
            best.into_iter().map(|(i, (_, l))| (i, l)).collect();
        best.sort_unstable_by_key(|&(i, _)| i);
        for (idx, label) in best {
            {
                let i = idx as usize;
                let retained = g.retained.get(i).copied().unwrap_or(0);
                let cls = class_display(g, i);
                let e = by_type.entry(label.to_string()).or_default();
                e.0 += 1;
                e.1 = e.1.saturating_add(retained);
                let ce = e.2.entry(cls).or_insert((0, 0));
                ce.0 += 1;
                ce.1 = ce.1.saturating_add(retained);
            }
        }
        let mut rows: Vec<crate::report::GcRootRetainedRow> = by_type
            .into_iter()
            .map(|(root_type, (count, retained, class_map))| {
                let mut top: Vec<crate::report::GcRootClassRow> = class_map
                    .into_iter()
                    .map(|(class_name, (c, r))| crate::report::GcRootClassRow {
                        class_name,
                        count: c,
                        retained: r,
                    })
                    .collect();
                top.sort_unstable_by(|a, b| {
                    b.retained
                        .cmp(&a.retained)
                        .then(a.class_name.cmp(&b.class_name))
                });
                top.truncate(5);
                crate::report::GcRootRetainedRow {
                    root_type,
                    count,
                    retained,
                    top_classes: top,
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            b.retained
                .cmp(&a.retained)
                .then(a.root_type.cmp(&b.root_type))
        });
        rows
    };

    // Compressed OOPs: references narrower than identifiers (id_size 8 -> ref 4).
    let compressed_oops = Some(g.ref_size < g.id_size);
    let dump_creation = if g.header_timestamp_ms != 0 {
        Some(g.header_timestamp_ms as i64)
    } else {
        None
    };

    // Drop loaded-but-never-instantiated classes that retain (almost) nothing
    // from the published histogram — after the loader rollup and duplicate-
    // class folds above, which need every row. A class without instances can
    // still retain a lot through its static fields (419 MB for one class on a
    // 34 GB dump), so those rows stay; the dropped tail (~100k rows there,
    // 15 MB in total) is summarised by count and retained bytes.
    let (mut classes_without_instances, mut classes_without_instances_retained) = (0u64, 0u64);
    histogram.retain(|r| {
        let keep = r.instances > 0 || r.retained >= HIST_STATIC_ONLY_MIN_RETAINED;
        if !keep {
            classes_without_instances += 1;
            classes_without_instances_retained += r.retained;
        }
        keep
    });
    let (resource_handles, resource_handles_more) = {
        let mut rows: Vec<crate::report::ResourceHandleRow> = histogram
            .iter()
            .filter_map(|h| {
                resource_handle_kind(&h.pretty_class).map(|kind| crate::report::ResourceHandleRow {
                    pretty_class: h.pretty_class.clone(),
                    kind,
                    instances: h.instances,
                    shallow: h.shallow,
                    retained: h.retained,
                })
            })
            .collect();
        rows.sort_by(|a, b| {
            b.instances
                .cmp(&a.instances)
                .then_with(|| a.pretty_class.cmp(&b.pretty_class))
        });
        let more = rows.len().saturating_sub(RESOURCE_HANDLES_CAP) as u64;
        rows.truncate(RESOURCE_HANDLES_CAP);
        (rows, more)
    };
    let overview = SystemOverview {
        source_name: g.source_name.clone(),
        file_path: g.file_path.clone(),
        format: g.format.clone(),
        file_size: g.file_size,
        identifier_size_bits: g.id_size as u32 * 8,
        compressed_oops,
        dump_creation,
        total_objects,
        total_shallow,
        gc_roots,
        gc_roots_by_type,
        heap_composition,
        dominator_depth_histogram,
        retention_concentration,
        classes_loaded,
        classloaders_loaded,
        unreachable_count,
        unreachable_shallow,
        unreachable_retained: g
            .unreachable_retained
            .as_ref()
            .map(|u| u.total)
            .unwrap_or(0),
        unreachable_composition,
        unreachable_garbage_roots: g
            .unreachable_retained
            .as_ref()
            .map(|u| u.garbage_roots.clone())
            .unwrap_or_default(),
        unreachable_dominator_skipped: g
            .unreachable_retained
            .as_ref()
            .map(|u| u.dominator_skipped)
            .unwrap_or(false),
        unreachable_histogram,
        histogram,
        histogram_truncated_to: None,
        classes_without_instances,
        classes_without_instances_retained,
        resource_handles,
        resource_handles_more,
        system_properties: g
            .system_properties
            .iter()
            .map(|(k, v)| PropEntry {
                key: k.clone(),
                value: v.clone(),
            })
            .collect(),
        jvm_version: g.jvm_version.clone(),
        loader_rollup,
        duplicate_classes,
        record_census: g.record_census.clone(),
        duplicate_strings: g.dup_strings.clone(),
        duplicate_prim_arrays: g.dup_prim_arrays.clone(),
        boxed_numbers,
        header_overhead,
        boxed_number_holders: g.boxed_number_holders.clone(),
        heap_fragmentation_ratio,
        top_class_concentration_bp,
        gc_roots_retained_by_type,
    };
    (
        overview,
        top_level_list,
        self_referential_classes,
        category_rollup,
    )
}

/// Build the FULL multi-level dominator subtree rooted at `root`, walking the
/// dominator-children CSR via `dom_children`. Children at each node are sorted
/// retained-desc (tie: obj index asc) — the SAME comparator as the capped
/// `dominated` list — and expanded heaviest-first so that when the global
/// node budget (`max_nodes`) is exhausted the heaviest subtrees are retained.
/// Descent stops at `max_depth` (root is depth 0; a node AT `max_depth` keeps
/// an empty `children`). No cycle guard is needed (a dominator tree is a tree),
/// but both caps are enforced. Uses an explicit stack — never recurses — so it
/// is safe on deep trees.
/// Build the FULL multi-level dominator subtree rooted at `root`,
/// using an explicit-stack iterative post-order walk over the dominator-children
/// CSR (no recursion, so a deep tree cannot blow the native stack). Children are
/// sorted retained-desc (tie: obj idx asc) and the walk is bounded by both a
/// `max_nodes` cap (total emitted nodes) and a `max_depth` cap so the subtree
/// stays small regardless of heap shape.
fn build_dom_subtree(
    root: usize,
    dc: &crate::retained::DomChildren,
    display_of: &dyn Fn(usize) -> String,
    g: &Graph,
    max_nodes: usize,
    max_depth: usize,
) -> DomTreeNode {
    // A partially-built node plus the retained-desc-sorted queue of its child
    // node indices that still need to be visited (cursor at `child_pos`).
    struct Frame {
        depth: usize,
        node: DomTreeNode,
        pending: Vec<u32>,
        child_pos: usize,
    }

    // Sort a node's dominator children retained-desc, tie-break obj idx asc.
    let sorted_children = |idx: usize| -> Vec<u32> {
        let mut kids: Vec<u32> = dc.children(idx).to_vec();
        kids.sort_unstable_by(|&a, &b| {
            g.retained[b as usize]
                .cmp(&g.retained[a as usize])
                .then(a.cmp(&b))
        });
        kids
    };

    let make_node = |idx: usize| DomTreeNode {
        obj_index_1based: idx + 1,
        object_index: idx,
        display_class: display_of(idx),
        shallow: g.shallow[idx] as u64,
        retained: g.retained[idx],
        children: Vec::new(),
    };

    // Root counts as node 1. `max_nodes == 0` is treated as "at least the root".
    let mut emitted: usize = 1;

    // If the root is already at the depth cap there are no children to expand.
    let root_pending = if max_depth == 0 {
        Vec::new()
    } else {
        sorted_children(root)
    };
    let mut stack: Vec<Frame> = vec![Frame {
        depth: 0,
        node: make_node(root),
        pending: root_pending,
        child_pos: 0,
    }];

    // Iterative post-order: advance the top frame's cursor; when a child is
    // admitted push a new frame; when a frame's children are exhausted pop it
    // and splice its finished node into its parent's `children`.
    loop {
        let top = stack.last_mut().expect("stack never empties before break");
        let can_descend = top.depth < max_depth;
        if can_descend && top.child_pos < top.pending.len() && emitted < max_nodes {
            let child = top.pending[top.child_pos] as usize;
            top.child_pos += 1;
            emitted += 1;
            let depth = top.depth + 1;
            let pending = if depth < max_depth {
                sorted_children(child)
            } else {
                Vec::new()
            };
            stack.push(Frame {
                depth,
                node: make_node(child),
                pending,
                child_pos: 0,
            });
        } else {
            // This frame is done (depth/node cap hit or children exhausted).
            let done = stack.pop().expect("frame present").node;
            match stack.last_mut() {
                Some(parent) => parent.node.children.push(done),
                None => return done,
            }
        }
    }
}

/// Build the "Leak Suspects" model: single top-level dominators and class
/// groups whose retained heap exceeds `THRESHOLD_PCT` of the total, each with
/// its accumulation-point descent and bounded dominated-children detail. Always
/// walks the dominator chain (via `idom`) from each single suspect up to its GC
/// root (bounded by `root_path_max_depth`) and attaches the full dominator
/// subtree (bounded by `dom_max_nodes`/`dom_max_depth`).
pub(crate) fn build_leak_suspects(
    g: &Graph,
    dc: &crate::retained::DomChildren,
    cap: usize,
    root_path_max_depth: usize,
    dom_max_nodes: usize,
    dom_max_depth: usize,
    total_shallow: u64,
) -> LeakSuspects {
    let n = g.n;
    let undef = u32::MAX;

    let threshold = (total_shallow as f64 * THRESHOLD_PCT / 100.0) as u64;

    // The dominator-children CSR (dc_offsets/dc_targets) is built ONCE in main
    // by retained::build_dom_children_csr and shared with compute_retained.
    let dom_children = |node: usize| -> &[u32] { dc.children(node) };

    struct RawSuspect {
        is_single: bool,
        obj_idx: u32, // only meaningful for single
        class_idx: usize,
        instance_count: u64,
        retained: u64,
        shallow: u64,
    }

    let mut suspects: Vec<RawSuspect> = Vec::new();
    let mut single_class_set: std::collections::HashSet<usize> = std::collections::HashSet::new();

    // Fused pass: single suspects (Phase 1) + class-group accumulators (Phase 2)
    // in one sweep over dom_children(n) = ~329M top-level dominators, reading
    // retained/class_idx/shallow once instead of twice.
    let class_count = g.class_names.len();
    // Fuse 3 class-indexed Vecs into one struct for cache locality.
    #[derive(Default, Clone)]
    struct GroupEntry {
        retained: u64,
        count: u64,
        shallow: u64,
    }
    let mut groups: Vec<GroupEntry> = vec![GroupEntry::default(); class_count];
    for &i in dom_children(n) {
        let idx = i as usize;
        if idx >= g.n {
            continue;
        }
        let ret = g.retained[idx];
        let ci = g.class_idx[idx] as usize;
        let sh = g.shallow[idx] as u64;
        if ret >= threshold {
            single_class_set.insert(ci);
            suspects.push(RawSuspect {
                is_single: true,
                obj_idx: i,
                class_idx: ci,
                instance_count: 1,
                retained: ret,
                shallow: sh,
            });
        }
        if ci < class_count {
            let g_entry = &mut groups[ci];
            g_entry.retained += ret;
            g_entry.count += 1;
            g_entry.shallow += sh;
        }
    }
    for ci in 0..class_count {
        if groups[ci].retained >= threshold && !single_class_set.contains(&ci) {
            suspects.push(RawSuspect {
                is_single: false,
                obj_idx: u32::MAX,
                class_idx: ci,
                instance_count: groups[ci].count,
                retained: groups[ci].retained,
                shallow: groups[ci].shallow,
            });
        }
    }

    // Sort by retained desc, with explicit tie-breaker on (class_idx asc,
    // obj_idx asc) so equal-retained suspects are deterministic.
    suspects.sort_unstable_by(|a, b| {
        b.retained
            .cmp(&a.retained)
            .then_with(|| {
                g.class_names
                    .get(a.class_idx)
                    .cmp(&g.class_names.get(b.class_idx))
            })
            .then(a.class_idx.cmp(&b.class_idx))
            .then(a.obj_idx.cmp(&b.obj_idx))
    });

    // For class objects, show the class they represent (MAT parity: no
    // "class " prefix); otherwise the object's own class.
    let display_of = |idx: usize| -> String {
        let ci = g.class_idx[idx] as usize;
        if class_obj_repr(g, idx) != u32::MAX {
            let repr = class_obj_repr(g, idx) as usize;
            if repr < g.class_names.len() {
                return pretty_class_name(&g.class_names[repr]);
            }
        }
        if ci < g.class_names.len() {
            pretty_class_name(&g.class_names[ci])
        } else {
            String::from("?")
        }
    };

    // Map each root object index -> a representative root type. When one index
    // carries several root records we keep the minimum sub-tag (deterministic),
    // matching the representative-type convention documented on
    // `Graph::gc_root_types`. Suspects are top-level dominators (idom == vroot),
    // so the only single root that can hold one is the object itself; we resolve
    // the holding root TYPE by looking the suspect's object up in this map.
    let mut root_type_of: std::collections::HashMap<u32, u8> = std::collections::HashMap::new();
    for (idx, &ty) in g.gc_root_indices.iter().zip(g.gc_root_types.iter()) {
        root_type_of
            .entry(*idx)
            .and_modify(|e| *e = preferred_root_type(*e, ty))
            .or_insert(ty);
    }

    // Build the "merged shortest paths to GC roots" prefix tree for a class-group
    // suspect (Eclipse MAT "Merge Shortest Paths"). Each member's dominator chain
    // (member -> idom -> ... -> GC root, the SAME walk the single-suspect
    // `root_path` loop performs) is grafted beneath a synthetic virtual root
    // summarising the group. Chains are merged by the DISPLAYED class label at
    // each depth: two hops with the same displayed class collapse into one node.
    // Keying by the displayed class (rather than a numeric class row) matches
    // MAT's class-keyed merge and sidesteps class-mirror/remap edge cases.
    //
    // Implemented as a CLOSURE (not a free fn) so it can borrow the local
    // `display_of` / `root_type_of` closures and `g` directly — a free fn would
    // have to thread all of them through. The closure borrows `g`, `display_of`,
    // `root_type_of` immutably; the group loop below mutates `out` (a disjoint
    // binding), so the borrow checker is satisfied.
    //
    // The tree is assembled in a flat arena (indices, not references) to avoid
    // recursive borrows; find-or-create scans a node's `children` for a matching
    // label, so iterating members in a deterministic (ascending index) order
    // makes insertion order — and therefore the result — deterministic.

    // Helper: look up the field name on `parent` that references `child`.
    // Returns `None` when --ref-paths was not set or no matching named edge exists.
    let field_name_for = |parent: usize, child: usize| -> Option<String> {
        let pool = g.field_name_pool.as_ref()?;
        let idx_vec = g.fwd_field_name_idx.as_ref()?;
        if parent + 1 >= g.fwd_offsets.len() {
            return None;
        }
        let start = g.fwd_offsets[parent] as usize;
        let end = g.fwd_offsets[parent + 1] as usize;
        if start > end || end > g.fwd_targets.len() {
            return None;
        }
        for pos in start..end {
            if g.fwd_targets.get(pos) as usize == child {
                let name_idx = idx_vec.get(pos).copied().unwrap_or(0) as usize;
                if name_idx < pool.len() && !pool[name_idx].is_empty() {
                    return Some(pool[name_idx].clone());
                }
                return None;
            }
        }
        None
    };

    let vroot_u32 = n as u32;
    let build_merged_paths = |members: &[u32], group_label: &str| -> Option<MergedPathNode> {
        if members.is_empty() {
            return None;
        }
        struct MNode {
            display_class: String,
            object_count: u64,
            retained: u64,
            root_type_label: Option<String>,
            /// The field on the parent that points here. `None` when not all
            /// member chains agree on a single field name, or --ref-paths off.
            field_edge: Option<String>,
            children: Vec<usize>,
        }
        let mut arena: Vec<MNode> = Vec::new();
        // Synthetic virtual root summarising the whole group. Its label is the
        // group's own class; counts/retained accumulate as members are grafted.
        arena.push(MNode {
            display_class: group_label.to_string(),
            object_count: 0,
            retained: 0,
            root_type_label: None,
            field_edge: None,
            children: Vec::new(),
        });

        // Cache the child index for non-class-object members (label = group_label).
        // Members of a group suspect all share the same class, so almost all will
        // map to group_label. After the first hit, subsequent members skip the
        // O(children) find scan entirely.
        let mut normal_child_cache: Option<usize> = None;

        for &m in members {
            // Fast path: if this member's immediate dominator is vroot (or undef),
            // the chain is exactly [m] (depth 1). For non-class-object members the
            // display label equals group_label (all members share the same class),
            // so skip the per-member display_of call and reuse group_label directly.
            let m_idom = g.idom[m as usize];
            if m_idom == vroot_u32 || m_idom == undef {
                let ret = g.retained[m as usize];
                arena[0].object_count += 1;
                arena[0].retained += ret;
                // For class objects, display_of returns the represented-class name
                // (varies per member); fall through to label computation. For all
                // others, display_of == group_label (same class ⟹ same pretty name).
                let child = if class_obj_repr(g, m as usize) == u32::MAX {
                    // Normal instance: use cached child index or find/create once.
                    if let Some(c) = normal_child_cache {
                        c
                    } else {
                        let existing = arena[0]
                            .children
                            .iter()
                            .copied()
                            .find(|&c| arena[c].display_class == group_label);
                        let c = match existing {
                            Some(c) => c,
                            None => {
                                if arena.len() >= MERGED_PATH_MAX_NODES {
                                    continue;
                                }
                                let idx = arena.len();
                                arena.push(MNode {
                                    display_class: group_label.to_string(),
                                    object_count: 0,
                                    retained: 0,
                                    root_type_label: None,
                                    field_edge: None,
                                    children: Vec::new(),
                                });
                                arena[0].children.push(idx);
                                idx
                            }
                        };
                        normal_child_cache = Some(c);
                        c
                    }
                } else {
                    let label = display_of(m as usize);
                    let existing = arena[0]
                        .children
                        .iter()
                        .copied()
                        .find(|&c| arena[c].display_class == label);
                    match existing {
                        Some(c) => c,
                        None => {
                            if arena.len() >= MERGED_PATH_MAX_NODES {
                                continue;
                            }
                            let idx = arena.len();
                            arena.push(MNode {
                                display_class: label,
                                object_count: 0,
                                retained: 0,
                                root_type_label: None,
                                field_edge: None,
                                children: Vec::new(),
                            });
                            arena[0].children.push(idx);
                            idx
                        }
                    }
                };
                arena[child].object_count += 1;
                arena[child].retained += ret;
                if arena[child].root_type_label.is_none() {
                    if let Some(&ty) = root_type_of.get(&m) {
                        if let Some(lbl) = gc_root_type_label_opt(ty) {
                            arena[child].root_type_label = Some(lbl.to_string());
                        }
                    }
                }
                continue;
            }
            // General path: multi-hop chain walk for members not directly under vroot.
            let mut chain: Vec<usize> = Vec::new();
            let mut cur = m as usize;
            let mut depth = 0usize;
            loop {
                chain.push(cur);
                let idom = g.idom[cur];
                if idom == vroot_u32 || idom == undef {
                    break;
                }
                if depth >= root_path_max_depth {
                    break;
                }
                cur = idom as usize;
                depth += 1;
            }
            let last = chain.len().saturating_sub(1);
            // Graft the chain beneath the virtual root, merging by display label.
            let mut node = 0usize; // virtual root
            arena[node].object_count += 1;
            arena[node].retained += g.retained[m as usize];
            for (hop_i, &obj) in chain.iter().enumerate() {
                let label = display_of(obj);
                // The field edge on this node is the field on chain[hop_i+1]
                // (the parent, one hop closer to root) that references obj.
                let this_field_edge = if hop_i + 1 < chain.len() {
                    field_name_for(chain[hop_i + 1], obj)
                } else {
                    None
                };
                // find-or-create a child of `node` with this label.
                let existing = arena[node]
                    .children
                    .iter()
                    .copied()
                    .find(|&c| arena[c].display_class == label);
                let child = match existing {
                    Some(c) => {
                        // Clear field_edge if chains disagree.
                        if arena[c].field_edge.as_deref() != this_field_edge.as_deref() {
                            arena[c].field_edge = None;
                        }
                        c
                    }
                    None => {
                        // Node cap: stop creating NEW nodes once reached, but keep
                        // accumulating into existing matching nodes above.
                        if arena.len() >= MERGED_PATH_MAX_NODES {
                            break;
                        }
                        let idx = arena.len();
                        arena.push(MNode {
                            display_class: label,
                            object_count: 0,
                            retained: 0,
                            root_type_label: None,
                            field_edge: this_field_edge,
                            children: Vec::new(),
                        });
                        arena[node].children.push(idx);
                        idx
                    }
                };
                arena[child].object_count += 1;
                arena[child].retained += g.retained[obj];
                // The terminal hop is the GC root; label it if not already set.
                if hop_i == last && arena[child].root_type_label.is_none() {
                    if let Some(&ty) = root_type_of.get(&(obj as u32)) {
                        if let Some(lbl) = gc_root_type_label_opt(ty) {
                            arena[child].root_type_label = Some(lbl.to_string());
                        }
                    }
                }
                node = child;
            }
        }

        // Deterministic ordering: each node's children by retained desc, then
        // object_count desc, then display_class asc.
        for i in 0..arena.len() {
            let mut kids = std::mem::take(&mut arena[i].children);
            kids.sort_by(|&a, &b| {
                arena[b]
                    .retained
                    .cmp(&arena[a].retained)
                    .then(arena[b].object_count.cmp(&arena[a].object_count))
                    .then(arena[a].display_class.cmp(&arena[b].display_class))
            });
            arena[i].children = kids;
        }

        // Convert the arena into the nested model. Depth is bounded by
        // `root_path_max_depth`, so bounded recursion is safe here.
        fn to_model(arena: &[MNode], idx: usize) -> MergedPathNode {
            let node = &arena[idx];
            MergedPathNode {
                display_class: node.display_class.clone(),
                object_count: node.object_count,
                retained: node.retained,
                root_type_label: node.root_type_label.clone(),
                field_edge: node.field_edge.clone(),
                children: node.children.iter().map(|&c| to_model(arena, c)).collect(),
            }
        }
        Some(to_model(&arena, 0))
    };

    // GAP (thread-local owner): map each ThreadLocal value's dense index → its
    // class name, from `g.tl_entry_records` (captured unconditionally during the
    // field-decode scan). The parallel of `static_owners` for thread-local /
    // pooled-thread leaks, where there is NO static-field owner and the dominator
    // is a `Thread`. Probed per single suspect below to name the durable holder
    // an analyst would otherwise trace by hand through the ThreadLocalMap chain.
    // Empty on dumps with no live ThreadLocal entries, so costs nothing there.
    let tl_value_class: std::collections::HashMap<u32, String> = {
        let mut m = std::collections::HashMap::new();
        for &(_is_stale, val_idx) in &g.tl_entry_records {
            if val_idx != u32::MAX {
                m.entry(val_idx)
                    .or_insert_with(|| class_display(g, val_idx as usize));
            }
        }
        m
    };

    // Materialise into the model, resolving the accumulation point for singles
    // via MAT's findAccumulationPoint (big-drop-ratio descent) and the holding
    // GC-root type.
    let mut out: Vec<Suspect> = suspects
        .iter()
        .map(|s| {
            let mut path: Vec<PathStep> = Vec::new();
            let mut accumulation: Option<usize> = None;
            let mut root_type_label = String::new();
            if s.is_single {
                // The suspect object is a top-level dominator; if it is itself a
                // GC root of an identifiable type, that root type holds it.
                if let Some(&ty) = root_type_of.get(&s.obj_idx) {
                    if let Some(label) = gc_root_type_label_opt(ty) {
                        root_type_label = label.to_string();
                    }
                }
                // Descend the dominator tree to the largest-retained child while
                // that child retains >= BIG_DROP_RATIO of its parent; the parent
                // at the first big drop (or a leaf) is the accumulation point.
                let mut cur = s.obj_idx as usize;
                let mut cur_ret = g.retained[cur];
                path.push(PathStep {
                    depth: 0,
                    obj_index_1based: cur + 1,
                    object_index: cur,
                    display_class: display_of(cur),
                    retained: cur_ret,
                    is_class_mirror: g.class_obj_class_idx.contains_key(&(cur as u32)),
                });
                let mut depth = 0usize;
                loop {
                    let best_child = dom_children(cur).iter().max_by(|&&a, &&b| {
                        g.retained[a as usize]
                            .cmp(&g.retained[b as usize])
                            .then(b.cmp(&a))
                    });
                    let Some(&c) = best_child else {
                        // Leaf: current object is the accumulation point.
                        accumulation = Some(cur);
                        break;
                    };
                    let child = c as usize;
                    let child_ret = g.retained[child];
                    let drops = (child_ret as f64) < (cur_ret as f64) * BIG_DROP_RATIO;
                    if drops {
                        // Big drop: parent is the accumulation point; do not
                        // descend into the child.
                        accumulation = Some(cur);
                        break;
                    }
                    depth += 1;
                    if depth >= MAX_ACCUM_DEPTH {
                        // No big drop within MAX_DEPTH: no accumulation point.
                        break;
                    }
                    path.push(PathStep {
                        depth,
                        obj_index_1based: child + 1,
                        object_index: child,
                        display_class: display_of(child),
                        retained: child_ret,
                        is_class_mirror: g.class_obj_class_idx.contains_key(&(child as u32)),
                    });
                    cur = child;
                    cur_ret = child_ret;
                }
            }

            // Accumulated objects: the accumulation point's immediately
            // dominated children (retained-desc, tie obj-idx asc), capped.
            let mut dominated: Vec<DominatedRow> = Vec::new();
            let mut dominated_by_class: Vec<HistRow> = Vec::new();
            let mut dominated_total_count: u64 = 0;
            if let Some(ap) = accumulation {
                let mut kids: Vec<u32> = dom_children(ap).to_vec();
                dominated_total_count = kids.len() as u64;
                kids.sort_unstable_by(|&a, &b| {
                    g.retained[b as usize]
                        .cmp(&g.retained[a as usize])
                        .then(a.cmp(&b))
                });
                for &k in kids.iter().take(cap) {
                    let ki = k as usize;
                    dominated.push(DominatedRow {
                        obj_index_1based: ki + 1,
                        object_index: ki,
                        display_class: display_of(ki),
                        shallow: g.shallow[ki] as u64,
                        retained: g.retained[ki],
                    });
                }
                // By-class histogram of ALL immediately-dominated children.
                let class_count = g.class_names.len();
                let mut cls_count: std::collections::HashMap<usize, (u64, u64, u64)> =
                    std::collections::HashMap::new();
                for &k in &kids {
                    let ki = k as usize;
                    let ci = g.class_idx[ki] as usize;
                    if ci < class_count {
                        let e = cls_count.entry(ci).or_insert((0, 0, 0));
                        e.0 += 1;
                        e.1 += g.shallow[ki] as u64;
                        e.2 += g.retained[ki];
                    }
                }
                let mut rows: Vec<(usize, u64, u64, u64)> = cls_count
                    .into_iter()
                    .map(|(ci, (c, sh, ret))| (ci, c, sh, ret))
                    .collect();
                rows.sort_unstable_by(|a, b| b.3.cmp(&a.3).then(a.0.cmp(&b.0)));
                for (ci, c, sh, ret) in rows.into_iter().take(cap) {
                    dominated_by_class.push(HistRow {
                        pretty_class: pretty_class_name(&g.class_names[ci]),
                        instances: c,
                        shallow: sh,
                        retained: ret,
                        max_instance_shallow: 0,
                        incoming_ref_count: 0,
                        loader_id: g.class_loader_id.get(ci).copied().unwrap_or(0),
                        loader_label: {
                            // `ci` = g.class_idx[ki], a valid histogram row
                            // index aligned with class_loader_id.
                            let lid = g.class_loader_id.get(ci).copied().unwrap_or(0);
                            if lid == 0 {
                                Some("<boot>".to_string())
                            } else {
                                g.loader_labels.get(&lid).cloned()
                            }
                        },
                        // Per-suspect breakdown: superclass grouping isn't offered here.
                        superclass: None,
                        root_path: None,
                        // Not classified: this is a per-suspect "accumulated
                        // objects" breakdown, not the global class rollup —
                        // category grouping isn't meaningful at this scope.
                        category: String::new(),
                    });
                }
            }

            // Keywords: suspect class + accumulation-point class, first-seen order.
            // For a single suspect whose object is itself a class mirror, resolve
            // the REPRESENTED class (via display_of) so we print e.g.
            // `scala.runtime.LazyVals$` not `java.lang.Class` (MAT parity). Group
            // suspects have no object (obj_idx == u32::MAX) so use their class row.
            let pretty_class = if s.obj_idx != u32::MAX {
                display_of(s.obj_idx as usize)
            } else {
                pretty_class_name(&g.class_names[s.class_idx])
            };
            let mut keywords: Vec<String> = vec![pretty_class.clone()];
            let (accumulation_class, accumulation_retained, accumulation_obj_1based) =
                match accumulation {
                    Some(ap) => {
                        let ac = display_of(ap);
                        if !keywords.contains(&ac) {
                            keywords.push(ac.clone());
                        }
                        (Some(ac), Some(g.retained[ap]), Some(ap + 1))
                    }
                    None => (None, None, None),
                };

            let dominated_len_captured = dominated.len() as u64;

            // Build the FULL multi-level dominator subtree rooted at the
            // accumulation point, bounded by dom_max_nodes / dom_max_depth.
            // Explicit-stack walk to avoid recursion blowing the stack on deep
            // trees; heaviest children are expanded first so a node-cap cutoff
            // keeps the largest subtrees.
            let dominator_tree_node: Option<DomTreeNode> = accumulation
                .map(|ap| build_dom_subtree(ap, dc, &display_of, g, dom_max_nodes, dom_max_depth));

            // GAP 1: name the static-field GC-root owner of a leaking container
            // (the #1 real leak, otherwise misattributed to a transient
            // `Thread`). `g.static_owners` (pointee → (class row, field-name
            // idx)) was precomputed in pass2 while the forward CSR was live.
            // Probe the suspect object, the accumulation point, and the descent
            // `path` between them — the leaking collection is usually one of
            // these — and take the first static owner found.
            let (
                owner_static_class,
                owner_static_field,
                owner_static_target_class,
                owner_static_target_retained,
            ) = if s.is_single && !g.static_owners.is_empty() {
                let mut probes: Vec<u32> = Vec::with_capacity(path.len() + 2);
                probes.push(s.obj_idx);
                if let Some(ap) = accumulation {
                    // Only probe if index fits in u32 to avoid truncation bugs
                    if let Ok(ap_u32) = u32::try_from(ap) {
                        probes.push(ap_u32);
                    }
                }
                for st in &path {
                    // Only probe if index fits in u32 to avoid truncation bugs
                    if let Ok(idx_u32) = u32::try_from(st.object_index) {
                        probes.push(idx_u32);
                    }
                }
                let mut found = (String::new(), String::new(), String::new(), 0u64);
                for p in probes {
                    // A class mirror's holder is whatever references the
                    // `Class` object itself (e.g. `LauncherHelper.mainClass`),
                    // not the class it represents; its statics are reached
                    // through the next probe on the path.
                    if g.class_obj_class_idx.contains_key(&p) {
                        continue;
                    }
                    if let Some(&(class_row, name_idx)) = g.static_owners.get(&p) {
                        let cls = if (class_row as usize) < g.class_names.len() {
                            pretty_class_name(&g.class_names[class_row as usize])
                        } else {
                            continue;
                        };
                        let field = g
                            .static_field_names
                            .get(name_idx as usize)
                            .cloned()
                            .unwrap_or_default();
                        // The class of the object the field holds (the probe).
                        let target = g
                            .class_idx
                            .get(p as usize)
                            .and_then(|&ci| g.class_names.get(ci as usize))
                            .map(|n| pretty_class_name(n))
                            .unwrap_or_default();
                        let target_retained = g.retained.get(p as usize).copied().unwrap_or(0);
                        found = (cls, field, target, target_retained);
                        break;
                    }
                }
                found
            } else {
                (String::new(), String::new(), String::new(), 0)
            };

            // Thread-local owner (parallel to the static-field owner above): when
            // no static owner was found, check whether the suspect / accumulation
            // point / a descent-path node is itself a ThreadLocal value — i.e. the
            // container is held alive through a `ThreadLocal` on a (possibly
            // pooled) `Thread`. Names the thread-local value class so the holder
            // is actionable without hand-tracing the ThreadLocalMap chain.
            let owner_thread_local_class =
                if s.is_single && owner_static_class.is_empty() && !tl_value_class.is_empty() {
                    let mut probes: Vec<u32> = Vec::with_capacity(path.len() + 2);
                    probes.push(s.obj_idx);
                    if let Some(ap) = accumulation {
                        if let Ok(ap_u32) = u32::try_from(ap) {
                            probes.push(ap_u32);
                        }
                    }
                    for st in &path {
                        if let Ok(idx_u32) = u32::try_from(st.object_index) {
                            probes.push(idx_u32);
                        }
                    }
                    probes
                        .iter()
                        .find_map(|p| tl_value_class.get(p).cloned())
                        .unwrap_or_default()
                } else {
                    String::new()
                };

            Suspect {
                is_single: s.is_single,
                pretty_class,
                instance_count: s.instance_count,
                retained: s.retained,
                shallow: s.shallow,
                path,
                accumulation_obj_1based,
                accumulation_class,
                accumulation_retained,
                dominated,
                dominated_total_count,
                dominated_shown: dominated_len_captured,
                dominated_by_class,
                keywords,
                root_type_label,
                root_path: None,
                dominator_tree: dominator_tree_node,
                merged_paths: None,
                // Group suspects have no single dominator path: `path` /
                // `accumulation_*` / `root_path` stay empty and the group's
                // dominator chains live in `merged_paths` (attached below).
                // The note makes that explicit in the JSON instead of leaving
                // consumers to guess whether the empties are a bug.
                path_note: if s.is_single {
                    String::new()
                } else {
                    "Class-group suspect: `path`, `accumulation_*` and `root_path` apply only \
                     to single-object suspects and are empty here; the group's merged \
                     dominator paths to GC roots are in `merged_paths`."
                        .to_string()
                },
                owner_static_class,
                owner_static_field,
                owner_static_target_class,
                owner_static_target_retained,
                owner_thread_local_class,
            }
        })
        .collect();

    // For each SINGLE suspect, walk the DOMINATOR chain from the
    // suspect object up toward the GC root, emitting a bounded reference chain.
    // For each SINGLE suspect, walk dominator chain from suspect object toward GC
    // root (bounded by `root_path_max_depth`) and attaches the full dominator
    // chain. This mirrors MAT's Leak Suspects "path to the accumulation point", which is
    // itself dominator-based: `idom[node]` is the object that must be released for
    // `node` to become collectable, so the chain suspect -> idom -> ... -> root is
    // exactly "what is keeping this alive". It reuses the already-resident `idom`
    // array (no inbound-CSR preservation, no decompression, no extra RSS).
    {
        let vroot = n as u32;
        for (k, s) in suspects.iter().enumerate() {
            if !s.is_single {
                continue;
            }
            let mut chain: Vec<RootPathStep> = Vec::new();
            let mut cur = s.obj_idx as usize;
            let mut depth = 0usize;
            loop {
                // A node dominated directly by the virtual root (idom == vroot) is
                // a GC root; label it and terminate. `undef` guards unreachable
                // nodes (should not occur for a reachable suspect, but is cheap).
                let idom = g.idom[cur];
                let is_root = idom == vroot;
                let root_type_label = root_type_of
                    .get(&(cur as u32))
                    .and_then(|&ty| gc_root_type_label_opt(ty).map(|l| l.to_string()));
                // The field_edge for step i is the field on the NEXT hop (idom[cur])
                // that references cur. We look it up here, before advancing cur.
                let field_edge = if !is_root && idom != undef {
                    field_name_for(idom as usize, cur)
                } else {
                    None
                };
                chain.push(RootPathStep {
                    obj_index_1based: cur + 1,
                    object_index: cur,
                    display_class: display_of(cur),
                    retained: g.retained[cur],
                    root_type_label,
                    field_edge,
                });
                if is_root || idom == undef {
                    break;
                }
                if depth >= root_path_max_depth {
                    break;
                }
                cur = idom as usize;
                depth += 1;
            }
            // Edge names are only captured with --ref-paths. Without them, an
            // anonymous inner class (`Outer$1`) directly below its enclosing
            // `Outer` on the path can only be reaching it through the synthetic
            // outer-instance field `this$0` (the double-brace-initialization
            // trap: the small `$1` set keeps the whole enclosing object alive).
            for i in 0..chain.len().saturating_sub(1) {
                if chain[i].field_edge.is_none()
                    && is_anonymous_inner_of(&chain[i + 1].display_class, &chain[i].display_class)
                {
                    chain[i].field_edge = Some("this$0".to_string());
                }
            }
            out[k].root_path = Some(chain);
        }
    }

    // For each GROUP suspect, build the merged shortest-paths-to-GC-roots prefix
    // tree (symmetric to the single-suspect `root_path` loop above). Members are
    // the top-level dominators (children of vroot) whose class row matches the
    // group's class — the same member enumeration `dom_children(n)` already used
    // twice in this fn, filtered by class. Sorted ascending for determinism.
    //
    // Pre-scan: build member lists for all group suspect classes in ONE pass over
    // dom_children(n), rather than O(G) separate filter-scans over the same slice.
    {
        let group_class_indices: std::collections::HashSet<usize> = suspects
            .iter()
            .filter(|s| !s.is_single)
            .map(|s| s.class_idx)
            .collect();
        let mut class_members: std::collections::HashMap<usize, Vec<u32>> =
            std::collections::HashMap::new();
        if !group_class_indices.is_empty() {
            for &i in dom_children(n) {
                let ci = g.class_idx[i as usize] as usize;
                if group_class_indices.contains(&ci) {
                    class_members.entry(ci).or_default().push(i);
                }
            }
            for v in class_members.values_mut() {
                v.sort_unstable();
            }
        }
        for (k, s) in suspects.iter().enumerate() {
            if s.is_single {
                continue;
            }
            let members = class_members.get(&s.class_idx).map_or(&[] as &[u32], |v| v);
            let group_label = out[k].pretty_class.clone();
            out[k].merged_paths = build_merged_paths(members, &group_label);
        }
    }

    LeakSuspects {
        total_shallow,
        suspects: out,
    }
}

// ── Primary culprit resolution ───────────────────────────────────────────────

/// Floor (percent of total reachable heap) a suspect's retained size must
/// cross to be considered THE dominant culprit at all. This is the ONLY
/// place this threshold lives — `triage.rs`'s `HeadlineRetainer`/
/// `Concentration`/`DominantGcRootType` rules no longer check their own copy;
/// they defer entirely to `Report.primary_culprits` (empty means "no suspect
/// crossed this floor"), so there is exactly one "is this dominant" bar
/// across the whole report instead of several independently-maintained ones.
pub(crate) const CULPRIT_DOMINANT_PCT: f64 = 50.0;
/// Within a dominant suspect's `path`, how much of the suspect's OWN retained
/// size a deeper step must still account for to be considered "basically the
/// whole problem" and therefore a candidate refinement of the headline class.
/// High on purpose: this is not "is this step significant" (most are, since
/// retained size only shrinks descending the tree) but "is this step still
/// the whole story", so the resolver doesn't stop short at some intermediate
/// container that only holds e.g. 60% of the total.
const CULPRIT_PATH_RETAINED_PCT: f64 = 95.0;
/// Second, independent suspect must retain at least this percent of total
/// heap to be reported as a SECOND, co-equal culprit (a compound/multi-leak
/// dump) rather than silently folded into/hidden behind the first.
const CULPRIT_SECONDARY_PCT: f64 = 10.0;
/// Cap on the number of culprits returned — a handful at most; beyond this
/// the report should point at Leak Suspects/Top Consumers for the full list
/// rather than trying to headline everything.
const CULPRIT_CAP: usize = 3;

/// Reuses `builtin_coll_descs()` (the same collection-recognition table
/// `--collections` analysis is built on) as the container-class list, so
/// there is exactly one place that knows "which classes are generic JDK/
/// framework collections" rather than a second, independently-maintained
/// copy. Computed once per `resolve_primary_culprits` call (not per path
/// step) and passed down, since `builtin_coll_descs()` allocates a ~30-entry
/// Vec each call.
fn jdk_container_class_names() -> std::collections::HashSet<String> {
    crate::pass2::builtin_coll_descs()
        .iter()
        .map(|d| pretty_class_name(&d.class_name))
        .collect()
}

/// Is `display_class` a "low signal" class for headline-naming purposes —
/// either a bare JDK collection-internal backing structure (`Object[]`,
/// `HashMap$Node[]`, a primitive array, ...) or a generic JDK/Scala/Guava/
/// Eclipse-Collections/Trove CONTAINER class itself (`ArrayList`, `HashMap`,
/// ...)? These are all real objects and genuinely where MAT's big-drop
/// descent says the bytes concretely sit, but naming one of them as THE
/// culprit in a headline is actionable to nobody — "your `java.util.ArrayList`
/// retains 4.5 MB" or "your `java.lang.Object[]` retains 4.5 MB" tells a
/// reader nothing about what to fix, since every application uses these
/// everywhere. The resolver prefers to stop one step earlier, at the
/// application-level class that actually OWNS that container/array (e.g.
/// `RecursiveHashMaps$Node`, whose `children: List<Node>` field happens to be
/// implemented as an ArrayList backed by an Object[] — neither of which is
/// itself the thing a developer needs to go fix).
///
/// Deliberately NARROWER than `is_stdlib_class`: a `java.lang.Thread` is a
/// perfectly valid culprit to NAME here (confirmed on the empty-array-list
/// fixture — "investigate this Thread's locals" IS actionable), it's only
/// the bare containers/arrays/internal node types that are excluded.
fn is_jdk_collection_internal(
    display_class: &str,
    container_classes: &std::collections::HashSet<String>,
) -> bool {
    if is_prim_array_desc_display(display_class) {
        return true;
    }
    if matches!(display_class, "java.lang.Object" | "java.lang.Object[]") {
        return true;
    }
    // Internal bucket/entry types for maps/sets that aren't themselves
    // modeled as a named CollDesc container (they're the thing INSIDE one).
    if matches!(
        display_class,
        "java.util.HashMap$Node"
            | "java.util.HashMap$Node[]"
            | "java.util.LinkedHashMap$Entry"
            | "java.util.concurrent.ConcurrentHashMap$Node"
            | "java.util.concurrent.ConcurrentHashMap$Node[]"
            | "java.util.Hashtable$Entry"
            | "java.util.Hashtable$Entry[]"
            | "java.util.TreeMap$Entry"
            | "java.util.WeakHashMap$Entry"
            | "java.util.ArrayDeque$Node"
    ) {
        return true;
    }
    // The generic container classes themselves (ArrayList, HashMap, Vector,
    // Guava Immutable*, Eclipse Collections Unified*, Trove T*HashMap, ...).
    container_classes.contains(display_class)
}

/// `is_prim_array_desc` (format.rs) matches raw binary-name descriptors
/// (`[I`, `[B`, ...); `PathStep.display_class` is already pretty-printed
/// (`int[]`, `byte[]`, ...), so check the printed form directly instead of
/// un-prettifying it.
fn is_prim_array_desc_display(display_class: &str) -> bool {
    matches!(
        display_class,
        "byte[]" | "char[]" | "int[]" | "long[]" | "short[]" | "float[]" | "double[]" | "boolean[]"
    )
}

/// True when `inner` is an anonymous class (`Outer$1`, `Outer$1Local`) declared
/// in `outer`: its instances hold the enclosing instance in the synthetic
/// field `this$0`.
pub(crate) fn is_anonymous_inner_of(inner: &str, outer: &str) -> bool {
    inner
        .strip_prefix(outer)
        .and_then(|rest| rest.strip_prefix('$'))
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// Resolve `Report.primary_culprits` from the already-computed
/// `leaks.suspects` list (no new heap pass — this only walks each suspect's
/// small `path` Vec, already bounded by `MAX_ACCUM_DEPTH`). See `CulpritRef`
/// and `CulpritBasis` docs in model.rs for the full rationale.
pub(crate) fn resolve_primary_culprits(leaks: &LeakSuspects) -> Vec<crate::report::CulpritRef> {
    use crate::report::{CulpritBasis, CulpritRef};

    let total = leaks.total_shallow;
    if total == 0 {
        return Vec::new();
    }
    let container_classes = jdk_container_class_names();

    // Resolve ONE suspect's refined headline class + the retained bytes at
    // that refined step (not necessarily the suspect's own top-level
    // `retained`, since resolution may descend past it).
    let resolve_one = |idx: usize, s: &Suspect| -> CulpritRef {
        let suspect_ret = s.retained;
        // Walk the path (already root-to-accumulation order, depth ascending)
        // picking the DEEPEST step that (a) still retains >= the "basically
        // the whole problem" floor relative to the suspect's own retained
        // size, and (b) is not a bare JDK collection-internal. Falls back to
        // the suspect's own top-level class (depth 0) if the path is empty
        // or every deeper step fails one of the two conditions.
        let mut best = (s.pretty_class.clone(), suspect_ret);
        let mut best_i: Option<usize> = None;
        for (i, step) in s.path.iter().enumerate() {
            if suspect_ret == 0 {
                break;
            }
            let step_pct = step.retained as f64 / suspect_ret as f64 * 100.0;
            if step_pct < CULPRIT_PATH_RETAINED_PCT {
                // Retained size only shrinks descending the tree, so once a
                // step drops below the floor, no deeper step can recover —
                // stop walking rather than checking the rest of the path.
                break;
            }
            if !is_jdk_collection_internal(&step.display_class, &container_classes) {
                best = (step.display_class.clone(), step.retained);
                best_i = Some(i);
            }
            // If this step IS a JDK-internal, deliberately keep the
            // previous `best` (don't overwrite with the internal) and keep
            // walking — a later, deeper step might still be meaningful if it
            // retains enough (e.g. a Node inside a List inside a Node).
        }
        // A class mirror is named after the class it represents; what leaks is
        // the container its static field holds (`HashMap` via
        // `HashCollisions.CACHE`, not "HashCollisions"). `is_jdk_collection_internal`
        // skipped that container above, so move to the step below the mirror.
        let mirror_at = best_i.or(Some(0));
        if let Some(mi) = mirror_at.filter(|&i| s.path.get(i).is_some_and(|st| st.is_class_mirror))
        {
            if let Some(next) = s.path.get(mi + 1).filter(|st| {
                suspect_ret > 0
                    && st.retained as f64 / suspect_ret as f64 * 100.0 >= CULPRIT_PATH_RETAINED_PCT
            }) {
                best = (next.display_class.clone(), next.retained);
            }
        }
        // A thread is a GC root, not a culprit: when one object below it still
        // holds (nearly) all of its heap — a collection caught mid-grow, a
        // request's huge buffer, a map table mid-resize — name that object.
        // Prefer a container (`ArrayList`, `HashMap`, …) over its backing
        // array; keep the thread only when no single child qualifies.
        let thread_at_top = best_i.unwrap_or(0) == 0
            && (best.0 == "java.lang.Thread"
                || (s.root_type_label == "Thread" && best.0.ends_with("Thread")));
        if thread_at_top && suspect_ret > 0 {
            let holds_nearly_all = |st: &&crate::report::model::PathStep| {
                st.retained as f64 / suspect_ret as f64 * 100.0 >= CULPRIT_PATH_RETAINED_PCT
            };
            let below: Vec<&crate::report::model::PathStep> = s
                .path
                .iter()
                .skip(1)
                .take_while(|st| holds_nearly_all(st))
                .collect();
            let pick = below
                .iter()
                .find(|st| container_classes.contains(st.display_class.as_str()))
                .or_else(|| below.first());
            if let Some(st) = pick {
                best = (st.display_class.clone(), st.retained);
            }
        }
        CulpritRef {
            class_name: best.0,
            suspect_index: idx,
            retained_pct: best.1 as f64 / total as f64 * 100.0,
            retained: best.1,
            basis: CulpritBasis::SingleObject,
        }
    };

    let Some((first_idx, first)) = leaks
        .suspects
        .iter()
        .enumerate()
        .find(|(_, s)| s.retained as f64 / total as f64 * 100.0 >= CULPRIT_DOMINANT_PCT)
    else {
        // No single suspect crosses the dominance floor: a genuinely
        // diffuse/healthy heap. Correctly report NO culprit rather than
        // forcing a confident-sounding answer onto whatever ranks #1 by a
        // thin margin — see CulpritBasis docs.
        return Vec::new();
    };

    let mut out = vec![resolve_one(first_idx, first)];

    // Compound-dump support: a second, independently significant suspect
    // (not the same underlying object/class) is reported alongside the
    // first with CulpritBasis::Compound, rather than silently disappearing
    // behind the dominant one — see CulpritBasis docs.
    for (idx, s) in leaks.suspects.iter().enumerate().skip(first_idx + 1) {
        if out.len() >= CULPRIT_CAP {
            break;
        }
        let pct = s.retained as f64 / total as f64 * 100.0;
        if pct < CULPRIT_SECONDARY_PCT {
            break; // suspects are retained-desc sorted; nothing further qualifies
        }
        let mut c = resolve_one(idx, s);
        c.basis = CulpritBasis::Compound;
        if c.class_name != out[0].class_name {
            out.push(c);
        }
    }

    out
}

/// Bucket a DESC-sorted slice of retained sizes into a power-of-two size
/// distribution plus basic stats. Additive; not parity-compared.
#[allow(dead_code)]
pub(crate) fn build_size_distribution(retained_desc: &[u64]) -> TopSizeDistribution {
    if retained_desc.is_empty() {
        return TopSizeDistribution::default();
    }
    let count = retained_desc.len() as u64;
    // sorted DESC, so max is first, min is last.
    let max = retained_desc[0];
    let min = *retained_desc.last().unwrap();
    let total: u64 = retained_desc.iter().sum();
    // Median of a DESC-sorted slice: middle element (lower-median for even n,
    // deterministic).
    let median = retained_desc[retained_desc.len() / 2];
    // Power-of-two buckets: bucket key = next_power_of_two(r).max(1). Aggregate
    // counts into a BTreeMap so buckets come out ascending & deterministic.
    let mut map: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    for &r in retained_desc {
        // `next_power_of_two` panics (debug) / wraps to 0 (release) for r > 2^63;
        // clamp such absurd values (physically unreachable — an ~8 EiB single
        // dominator) into the top bucket rather than corrupting the histogram.
        let upper = if r <= 1 {
            1
        } else {
            r.checked_next_power_of_two().unwrap_or(u64::MAX)
        };
        *map.entry(upper).or_insert(0) += 1;
    }
    let buckets = map
        .into_iter()
        .map(|(upper_bytes, count)| SizeBucket { upper_bytes, count })
        .collect();
    TopSizeDistribution {
        buckets,
        count,
        min,
        max,
        median,
        total,
    }
}

/// Build a dense-object-index → "ClassName#methodName()" map for every object
/// that appears as a significant local in any thread's stack frames. Used to
/// annotate `ObjRow::held_via` for objects held by stack frames rather than
/// fields. Returns an empty map when `--thread-locals` was not set (the gated
/// `thread_local_frame_samples` map is empty).
fn build_stack_held_via(g: &Graph) -> std::collections::HashMap<u32, String> {
    use std::collections::HashMap;
    let mut out: HashMap<u32, String> = HashMap::new();
    let mut thread_serials: Vec<u32> = g.thread_local_frame_samples.keys().copied().collect();
    thread_serials.sort_unstable();
    for _thread_serial in thread_serials {
        let pairs = &g.thread_local_frame_samples[&_thread_serial];
        // Find the ThreadStack for this thread so we can resolve frame_number.
        let stack = g
            .thread_stacks
            .iter()
            .find(|ts| pairs.iter().any(|_| ts.thread_serial == _thread_serial));
        for &(frame_number, local_idx) in pairs {
            if out.contains_key(&local_idx) {
                continue; // first writer wins — highest-retained frame
            }
            let label = if let Some(ts) = stack {
                if frame_number == u32::MAX {
                    "<no frame>".to_string()
                } else {
                    ts.frames
                        .get(frame_number as usize)
                        .cloned()
                        .unwrap_or_else(|| format!("<frame #{frame_number}>"))
                }
            } else {
                format!("<frame #{frame_number}>")
            };
            // Convert the pre-rendered "class.method (source:line)" label to
            // "ClassName#methodName()" for the held-via column.
            out.insert(local_idx, frame_to_class_method(&label));
        }
    }
    out
}

/// Convert a pre-rendered frame line `"com.example.Foo.bar (Foo.java:42)"` to
/// `"com.example.Foo#bar()"`. Falls back to the original string on any parse
/// failure so the column always has a non-empty value.
fn frame_to_class_method(frame: &str) -> String {
    // Frame format: "class.method (source:line)" — strip the " (…)" suffix first.
    let label = if let Some(paren) = frame.find(" (") {
        &frame[..paren]
    } else {
        frame
    };
    // Split at the LAST dot to separate class from method.
    if let Some(dot) = label.rfind('.') {
        let class = &label[..dot];
        let method = &label[dot + 1..];
        if !class.is_empty() && !method.is_empty() {
            return format!("{}#{}()", class, method);
        }
    }
    frame.to_string()
}

/// Build the merged Top Retainers table (§813): combine `fields_by_size` rows
/// (Class#field retainers) and significant thread frames, deduplicated and
/// sorted by retained desc. Capped at 25 rows. Returns an empty Vec when both
/// sources are absent.
fn build_top_retainers(
    fields_by_size: &Option<FieldsBySize>,
    threads: &ThreadOverview,
) -> Vec<RetainerRow> {
    use std::collections::HashMap;
    let mut by_name: HashMap<String, (String, u64)> = HashMap::new(); // name -> (kind, retained)

    // Source 1: Class#field attribution rows.
    if let Some(fbs) = fields_by_size {
        for row in &fbs.rows {
            let name = format!("{}#{}", row.holder_class, row.field);
            let entry = by_name.entry(name).or_insert(("field".to_string(), 0));
            entry.1 = entry.1.saturating_add(row.total_retained);
        }
    }

    // Source 2: significant stack frames from thread overview.
    for thread in &threads.threads {
        for sf in &thread.significant_frames {
            if sf.frame.starts_with('<') {
                continue; // skip synthetic no-frame bucket
            }
            let label = frame_to_class_method(&sf.frame);
            let frame_retained: u64 = sf.locals.iter().map(|l| l.retained).sum();
            if frame_retained == 0 {
                continue;
            }
            let entry = by_name
                .entry(label)
                .or_insert(("stack-frame".to_string(), 0));
            entry.1 = entry.1.saturating_add(frame_retained);
        }
    }

    let mut rows: Vec<RetainerRow> = by_name
        .into_iter()
        .map(|(name, (kind, retained))| RetainerRow {
            name,
            kind,
            retained,
        })
        .collect();
    // Retained desc; tie-break name asc for determinism.
    rows.sort_by(|a, b| b.retained.cmp(&a.retained).then(a.name.cmp(&b.name)));
    rows.truncate(25);
    rows
}

/// Push (r, idx) into a max-heap of capacity `cap`, maintaining the max-heap
/// invariant (heap[0] = worst = smallest retained, or largest idx on tie).
/// A new entry beats the worst when: r > heap[0].0 || (r == heap[0].0 && idx < heap[0].1).
#[inline]
fn heap_push_topn(heap: &mut Vec<(u64, u32)>, r: u64, idx: u32, cap: usize) {
    if cap == 0 {
        return;
    }
    if heap.len() < cap {
        heap.push((r, idx));
        // Sift up: parent at (i-1)/2; child beats parent if child.retained < parent.retained
        // (or equal retained + child.idx > parent.idx), i.e., child is "worse".
        let mut i = heap.len() - 1;
        while i > 0 {
            let p = (i - 1) / 2;
            if heap_worse(heap[i], heap[p]) {
                heap.swap(p, i);
                i = p;
            } else {
                break;
            }
        }
    } else if heap_beats_worst(r, idx, heap[0]) {
        heap[0] = (r, idx);
        // Sift down.
        let mut i = 0usize;
        loop {
            let l = 2 * i + 1;
            let r_c = 2 * i + 2;
            let mut worst = i;
            if l < heap.len() && heap_worse(heap[l], heap[worst]) {
                worst = l;
            }
            if r_c < heap.len() && heap_worse(heap[r_c], heap[worst]) {
                worst = r_c;
            }
            if worst == i {
                break;
            }
            heap.swap(i, worst);
            i = worst;
        }
    }
}

/// Returns true if entry `a` is "worse" than `b` (should be closer to the top
/// of the max-heap, i.e., should be evicted first when the heap is full).
/// "Worse" means: smaller retained, or equal retained + larger idx.
#[inline(always)]
fn heap_worse(a: (u64, u32), b: (u64, u32)) -> bool {
    a.0 < b.0 || (a.0 == b.0 && a.1 > b.1)
}

/// Returns true if new entry (r, idx) beats the current worst heap[0].
#[inline(always)]
fn heap_beats_worst(r: u64, idx: u32, worst: (u64, u32)) -> bool {
    r > worst.0 || (r == worst.0 && idx < worst.1)
}

/// Build the "Top Consumers" model: biggest objects (top-level dominators by
/// retained), biggest classes, and the pruned package tree. Bounded reductions
/// over the graph; no per-object Vec is retained.
fn build_top_consumers(
    g: &Graph,
    top_n: usize,
    stack_held_via: &std::collections::HashMap<u32, String>,
    mut top_level: Vec<u32>,
    _total_shallow: u64,
    classifier: &crate::classify::Classifier,
    three_hop: bool,
) -> TopConsumers {
    let undef = u32::MAX;
    let n = g.n;
    let vroot = n as u32;
    let class_count = g.class_names.len();

    // Sub-step timing (HPROF_TIMING-gated, stderr-only, byte-exact): splits the
    // build_top_consumers phase across its distinct passes so we can pick the
    // real hot sub-part rather than optimizing blind.
    #[cfg(not(target_family = "wasm"))]
    let _t_tc = std::time::Instant::now();
    macro_rules! t_tc {
        ($label:expr) => {
            #[cfg(not(target_family = "wasm"))]
            if std::env::var_os("HPROF_TIMING").is_some() {
                eprintln!(
                    "[timing] top_consumers/{}: {:.3}s",
                    $label,
                    _t_tc.elapsed().as_secs_f64()
                );
            }
        };
    }

    // top_level is pre-computed by build_system_overview's fused loop, eliminating
    // a redundant O(n) scan over g.idom.
    t_tc!("collect_top_level");

    t_tc!("total_shallow");

    // Biggest Classes by Retained Heap + Biggest Packages: fused single pass over
    // top_level. The two separate O(top_level) loops (biggest_classes and
    // package_tree_build) each read g.retained/shallow/class_idx for every
    // top-level dominator (~329M random reads each). Fusing them cuts the random
    // reads in half at no algorithmic cost.
    let mut class_retained: Vec<u64> = vec![0; class_count];
    let mut class_count_map: Vec<u64> = vec![0; class_count];
    // Fold duplicate `java/lang/Class` rows into the canonical row (see
    // `class_row_remap`) so the by-type count matches the histogram + MAT.
    let remap = class_row_remap(g);

    // ── BUG-4 fix: count/retain ALL reachable objects, not just top-level
    // dominators ──────────────────────────────────────────────────────────────
    // The loop below (over `top_level`, i.e. objects with idom == vroot) only
    // ever sees objects that are DIRECT GC roots. A class like `Node` in a
    // self-referential tree, or `java.util.HashMap` in general, is almost
    // never itself a direct GC root — it's held by some other object — so it
    // was entirely invisible in `biggest_classes` no matter how much heap its
    // instances collectively retained. This dedicated O(n) pass fixes that by
    // walking every reachable object once, matching the semantics already
    // used by the System-Overview histogram (`build_system_overview`, same
    // `hist[ci].retained += ret_i` guarded by `!has_same_class_ancestor`) so
    // the two views report the same retained total per class rather than
    // silently disagreeing: a `retained` figure that double/triple-counts a
    // deeply self-referential subtree is actively misleading (e.g. a 10,000-
    // deep Node chain would otherwise sum to ~10,000x a single node's shallow
    // size instead of the correct total). `instances` DOES count every
    // reachable instance regardless of ancestry — "how many Node objects
    // exist" is a different, still-correct question from "how many bytes does
    // the Node class retain", and callers (e.g. BUG-4's classes_loaded check)
    // expect the former.
    for i in 0..n {
        if g.idom[i] == undef {
            continue; // unreachable
        }
        let ci_raw = g.class_idx[i] as usize;
        if ci_raw >= class_count {
            continue;
        }
        let ci = remap[ci_raw] as usize;
        class_count_map[ci] += 1;
        if !g.has_same_class_ancestor.get(i) {
            class_retained[ci] += g.retained[i];
        }
        // Class object: attribute its retained heap to the class it represents,
        // matching build_system_overview's histogram (which also adds it), so the
        // two views agree on per-class retained size. (The class object's own
        // retained is still counted under java.lang.Class above.)
        if g.jlc_idx != undef && ci_raw as u32 == g.jlc_idx {
            if let Some(&repr) = g.class_obj_class_idx.get(&(i as u32)) {
                if (repr as usize) < class_count {
                    class_retained[remap[repr as usize] as usize] += g.retained[i];
                }
            }
        }
    }

    // Biggest Packages: build a pruned package TREE (MAT PackageTreeResult
    // parity). Accumulate cumulative retained/shallow/count into a tree keyed by
    // an INTERNED segment id (u32), not the segment String. Each distinct package
    // segment (e.g. "java", "util") is interned once into `seg_names`; the hot
    // per-dominator loop then does zero String allocation (the old
    // `entry(seg.to_string())` allocated a fresh key on EVERY segment of EVERY
    // top-level dominator, even on BTreeMap hits — tens of millions of wasted
    // allocs). Keying by id changes the BTreeMap's traversal order vs the old
    // string keys, but `convert` re-sorts every node's children by
    // (retained desc, name asc), so the emitted tree is byte-identical.
    // HashMap is faster than BTreeMap for the hot per-dominator insertions;
    // `convert` sorts children explicitly anyway, so insertion order is irrelevant.
    struct Builder {
        top_dominator_count: u64,
        shallow_heap: u64,
        retained_heap: u64,
        children: U32HashMap<Builder>,
    }
    impl Builder {
        fn new() -> Builder {
            Builder {
                top_dominator_count: 0,
                shallow_heap: 0,
                retained_heap: 0,
                children: U32HashMap::default(),
            }
        }
    }

    // Segment interner: id -> owned name (for `convert`), and borrowed
    // segment slice -> id. The segment slices borrow from `g.class_names`
    // (never mutated in this function), so they are valid for the whole loop
    // and can key the map directly with no owned copy or unsafe.
    let mut seg_names: Vec<String> = Vec::new();
    let mut seg_ids: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();

    // Per-class accumulators for the package tree. Decoupling the O(top_level)
    // accumulation from the tree traversal replaces ~329M × 6 HashMap probes
    // (one per segment per dominator) with ~100K × 6 probes (one per class).
    // The single O(top_level) pass below only does sequential reads + flat writes.
    // Layout: (retained_sum, shallow_sum, count).
    let mut class_tl: Vec<(u64, u64, u64)> = vec![(0, 0, 0); class_count];

    let mut root = Builder::new();
    // Reused across dominators so only its capacity persists (no per-dominator
    // Vec alloc); segments borrow from `raw_name` within each iteration.
    let mut segs: Vec<&str> = Vec::with_capacity(8);
    // Per-class memo of the resolved interned-segment-id PATH. The name that
    // drives the package path is `g.class_names[name_ci]`, and #classes (memo
    // size) is tiny vs #dominators (~329M on the 34GB dump), so the vast
    // majority of dominators repeat a class already seen. Caching the id path
    // per class turns ~329M `package_segments` name-parses + per-segment
    // `seg_ids` string-hash lookups into ~#classes of them, plus a cheap
    // `Vec<u32>` replay per dominator. `u32::MAX` marks "not yet computed".
    // Byte-exact: same interned ids, same tree, same `convert` output.
    let mut class_seg_path: Vec<Option<Vec<u32>>> = vec![None; class_count];

    // Size-distribution, top-N extraction, and median are all computed inline
    // during the package_tree_build loop below, sharing the retained reads already
    // paid there.  This eliminates the old sort_keys Vec (2.6 GB on the 34 GB
    // dump) and the two extra sequential passes over it.
    let k = top_level.len();
    let actual_top = top_n.min(k);
    let mut total_ret: u64 = 0;
    let mut dist_max_r: u64 = 0;
    let mut dist_min_r: u64 = u64::MAX;
    // Power-of-two bucket histogram: dist_counts[i] counts objects where
    // next_power_of_two(retained) == 2^i.  64 entries cover the full u64 range.
    let mut dist_counts = [0u64; 64];
    // Top-N extraction: max-heap of (retained, obj_index) pairs.
    // heap[0] = worst current entry (smallest retained, or largest idx on tie).
    // A new entry (r, i) beats the worst if r > heap[0].0 || (r == heap[0].0 && i < heap[0].1).
    let mut heap: Vec<(u64, u32)> = Vec::with_capacity(actual_top + 1);

    for &i in &top_level {
        let idx = i as usize;
        let ci_raw = g.class_idx[idx] as usize;
        let retained = g.retained[idx];
        let shallow = g.shallow[idx] as u64;

        // (class_retained / class_count_map are now computed in the dedicated
        // all-reachable-objects pass above — see the BUG-4 fix comment — so no
        // accumulation is needed here. The duplicate-row remap `ci`/`ci_raw`
        // reads below still need `ci_raw`, kept as-is.)

        // Use the class the object represents (for class objects), else own class.
        // Inline the jlc_idx fast-filter from class_obj_repr using the already-loaded
        // ci_raw, avoiding a second g.class_idx[idx] load. HashMap probe only for Class objects.
        let repr: u32 = if g.jlc_idx != undef && ci_raw as u32 != g.jlc_idx {
            undef
        } else {
            g.class_obj_class_idx
                .get(&(idx as u32))
                .copied()
                .unwrap_or(undef)
        };
        let name_ci: usize = if repr != undef && (repr as usize) < class_count {
            repr as usize
        } else if ci_raw < class_count {
            ci_raw
        } else {
            // Distribution + top-N even for objects with no valid name_ci.
            total_ret = total_ret.saturating_add(retained);
            if retained > dist_max_r {
                dist_max_r = retained;
            }
            if retained < dist_min_r {
                dist_min_r = retained;
            }
            let upper = if retained <= 1 {
                1
            } else {
                retained.checked_next_power_of_two().unwrap_or(1 << 63)
            };
            dist_counts[upper.trailing_zeros() as usize] += 1;
            heap_push_topn(&mut heap, retained, i, actual_top);
            continue;
        };

        // Accumulate into the per-class bucket (no tree traversal here — the tree
        // is built in a second pass below over the ~100K classes, not 329M objects).
        let e = &mut class_tl[name_ci];
        e.0 += retained;
        e.1 += shallow;
        e.2 += 1;

        // Memoize the segment-id path for this class on first encounter. No tree
        // traversal yet — just intern the segments and store the path.
        if class_seg_path[name_ci].is_none() {
            let raw_name: &str = &g.class_names[name_ci];
            package_segments(raw_name, &mut segs);
            let mut path: Vec<u32> = Vec::with_capacity(segs.len());
            for &seg in &segs {
                let id = match seg_ids.get(seg) {
                    Some(&id) => id,
                    None => {
                        let id = seg_names.len() as u32;
                        seg_names.push(seg.to_string());
                        seg_ids.insert(seg, id);
                        id
                    }
                };
                path.push(id);
            }
            class_seg_path[name_ci] = Some(path);
        }

        // Distribution + top-N tracking, sharing the `retained` load above.
        total_ret = total_ret.saturating_add(retained);
        if retained > dist_max_r {
            dist_max_r = retained;
        }
        if retained < dist_min_r {
            dist_min_r = retained;
        }
        let upper = if retained <= 1 {
            1
        } else {
            retained.checked_next_power_of_two().unwrap_or(1 << 63)
        };
        dist_counts[upper.trailing_zeros() as usize] += 1;
        heap_push_topn(&mut heap, retained, i, actual_top);
    }

    // Second pass: fold per-class accumulators into the package tree. This runs
    // ~class_count (~100K) times instead of top_level.len() (~329M) times, cutting
    // the tree-traversal HashMap probes by ~3000×.
    for name_ci in 0..class_count {
        let (ret_sum, sh_sum, cnt) = class_tl[name_ci];
        if cnt == 0 {
            continue;
        }
        let path = match class_seg_path[name_ci].as_ref() {
            Some(p) => p,
            None => continue,
        };
        root.top_dominator_count += cnt;
        root.shallow_heap += sh_sum;
        root.retained_heap += ret_sum;
        let mut node = &mut root;
        for &id in path {
            node = node.children.entry(id).or_insert_with(Builder::new);
            node.top_dominator_count += cnt;
            node.shallow_heap += sh_sum;
            node.retained_heap += ret_sum;
        }
    }
    t_tc!("package_tree_build");

    // Post-loop: extract biggest_classes from the accumulated class_retained/count_map
    // (both were populated in the fused loop above alongside the package tree).
    let mut class_order: Vec<usize> = (0..class_count)
        .filter(|&ci| class_retained[ci] > 0)
        .collect();
    class_order.sort_unstable_by(|&a, &b| {
        class_retained[b]
            .cmp(&class_retained[a])
            .then_with(|| g.class_names[a].cmp(&g.class_names[b]))
            .then(a.cmp(&b))
    });

    // ── Holder breakdown: two O(n) passes over all objects ────────────────────
    // Pass 1: for each obj whose class is in top-N, accumulate
    //   level1[top_ci][idom_ci] += (count=1, retained)
    // Pass 2: for each level-1 holder class that emerged, accumulate
    //   level2[holder_ci][idom2_ci] += (count=1, retained)
    const HOLDER_CAP: usize = 10;

    // Compute holders for the top 3× window so that classes ranked just
    // outside top_n (e.g. a culprit at rank 25 when top_n=20) still get
    // holder data. The holder pass is an O(n) linear scan — widening is cheap.
    let holder_window = (top_n * 3).min(class_order.len());

    // top_class_flag[ci] = rank in holder window (usize::MAX = not in window)
    let mut top_class_flag: Vec<usize> = vec![usize::MAX; class_count];
    for (rank, &ci) in class_order.iter().take(holder_window).enumerate() {
        top_class_flag[ci] = rank;
    }

    // biggest_classes_holders[rank] = Vec<HolderRow> (populated below)
    let mut biggest_classes_holders: Vec<Vec<crate::report::HolderRow>> =
        vec![vec![]; holder_window];

    // level1_accum[rank] = HashMap<holder_ci, (count, retained_sum)>
    let mut level1_accum: Vec<std::collections::HashMap<usize, (u64, u64)>> =
        vec![std::collections::HashMap::new(); holder_window];
    // BUG-2 fix: instances whose idom IS vroot are held directly by a GC root
    // (a Java stack frame, JNI global, thread object, etc.) with no real
    // intervening object. Pass 1 below used to `continue` on `par == vroot`,
    // which silently dropped these instances from the holder breakdown
    // entirely — a class made ENTIRELY of GC-root-held instances (e.g.
    // PhilosopherThread, whose instances are thread objects) ended up with an
    // empty `holders` array and no explanation of who/what holds it. Track
    // them separately here and synthesize a "(GC Root)" HolderRow for any
    // class that has at least one such instance, matching the synthetic
    // "(GC Root)" dominator already added to the Dominator Analysis section
    // (BUG-3, above) so both views use the same label for the same concept.
    let mut gc_root_accum: Vec<(u64, u64)> = vec![(0, 0); holder_window]; // (count, retained_sum)

    if !g.idom.is_empty() && !g.class_idx.is_empty() {
        t_tc!("holder_pre_pass1");
        // Pass 1
        for obj in 0..n {
            let ci = g.class_idx[obj] as usize;
            if ci >= class_count {
                continue;
            }
            let rank = top_class_flag[ci];
            if rank == usize::MAX {
                continue;
            }
            let par = g.idom[obj];
            if par == undef {
                continue;
            }
            // `par == vroot` must be checked BEFORE the `par as usize >= n`
            // bounds guard below: vroot's numeric value IS n (the virtual
            // root is index n, one past the last real object), so that guard
            // would otherwise `continue` past every GC-root-held instance
            // before the GC-root branch ever ran.
            if par == vroot {
                let e = &mut gc_root_accum[rank];
                e.0 += 1;
                e.1 += class_rollup_retained(g, obj);
                continue;
            }
            if par as usize >= n {
                continue;
            }
            let par_ci = g.class_idx[par as usize] as usize;
            if par_ci >= class_count {
                continue;
            }
            let e = level1_accum[rank].entry(par_ci).or_insert((0, 0));
            e.0 += 1;
            e.1 += class_rollup_retained(g, obj);
        }
        t_tc!("holder_pass1");

        // Collect the set of level-1 holder class indices for Pass 2
        let mut holder_flag: Vec<usize> = vec![usize::MAX; class_count];
        for (rank, map) in level1_accum.iter().enumerate() {
            for &hci in map.keys() {
                if hci < class_count {
                    holder_flag[hci] = rank; // any rank is fine; we just need the flag
                }
            }
        }

        // level2_accum[holder_ci] = HashMap<idom2_ci, (count, retained_sum)>
        // Note: unlike Pass 1 (above), this does NOT synthesize a "(GC Root)"
        // entry for `par == vroot` — a level-1 holder whose own instances are
        // direct GC roots just gets an empty `level2` (no second-level
        // breakdown), which already renders sensibly (nothing to show) rather
        // than needing a sentinel. Scope kept to what BUG-2 actually requires
        // (the level-1 `ClassRow.holders` breakdown).
        let mut level2_accum: Vec<std::collections::HashMap<usize, (u64, u64)>> =
            vec![std::collections::HashMap::new(); class_count];

        // Pass 2
        for obj in 0..n {
            let ci = g.class_idx[obj] as usize;
            if ci >= class_count || holder_flag[ci] == usize::MAX {
                continue;
            }
            let par = g.idom[obj];
            if par == undef || par == vroot || par as usize >= n {
                continue;
            }
            let par_ci = g.class_idx[par as usize] as usize;
            if par_ci >= class_count {
                continue;
            }
            let e = level2_accum[ci].entry(par_ci).or_insert((0, 0));
            e.0 += 1;
            e.1 += class_rollup_retained(g, obj);
        }
        t_tc!("holder_pass2");

        // Collect level-2 holder class indices for Pass 3.
        // Only needed when three_hop is enabled (--full-analysis); skip the
        // allocation and O(n) scan in basic mode to save ~10–15s on large dumps.
        let mut level2_flag: Vec<bool> = vec![false; class_count];
        if three_hop {
            for map in &level2_accum {
                for &hci2 in map.keys() {
                    if hci2 < class_count {
                        level2_flag[hci2] = true;
                    }
                }
            }
        }

        // level3_accum[holder_ci] = HashMap<idom3_ci, (count, retained_sum)>
        // Pass 3: same structure as Pass 2 but scans level-2 holder classes.
        // Skipped when three_hop=false (basic analysis) to avoid a full O(n) scan.
        let mut level3_accum: Vec<std::collections::HashMap<usize, (u64, u64)>> =
            vec![std::collections::HashMap::new(); class_count];

        if three_hop {
            // Pass 3
            for obj in 0..n {
                let ci = g.class_idx[obj] as usize;
                if ci >= class_count || !level2_flag[ci] {
                    continue;
                }
                let par = g.idom[obj];
                if par == undef || par == vroot || par as usize >= n {
                    continue;
                }
                let par_ci = g.class_idx[par as usize] as usize;
                if par_ci >= class_count {
                    continue;
                }
                let e = level3_accum[ci].entry(par_ci).or_insert((0, 0));
                e.0 += 1;
                e.1 += class_rollup_retained(g, obj);
            }
        }
        t_tc!("holder_pass3");

        // Build level-2 HolderRows per holder class
        let build_level2 = |hci: usize| -> Vec<crate::report::HolderRow> {
            let mut v: Vec<(usize, u64, u64)> = level2_accum[hci]
                .iter()
                .map(|(&ci, &(cnt, ret))| (ci, cnt, ret))
                .collect();
            v.sort_unstable_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
            v.into_iter()
                .take(HOLDER_CAP)
                .filter_map(|(ci, cnt, ret)| {
                    if ci < g.class_names.len() {
                        Some(crate::report::HolderRow {
                            holder_class: pretty_class_name(&g.class_names[ci]),
                            count: cnt,
                            retained: ret,
                            level2: vec![],
                            via_class: vec![],
                        })
                    } else {
                        None
                    }
                })
                .collect()
        };

        // Attach holders to biggest_classes entries
        for (rank, map) in level1_accum.iter().enumerate() {
            let mut v: Vec<(usize, u64, u64)> = map
                .iter()
                .map(|(&ci, &(cnt, ret))| (ci, cnt, ret))
                .collect();
            v.sort_unstable_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
            if let Some(row) = biggest_classes_holders.get_mut(rank) {
                // Build the full (uncapped) level-1 list so the multi-hop pass
                // below can reference all direct holders when bubbling up.
                let level1_hcis: std::collections::HashSet<usize> =
                    v.iter().map(|&(hci, ..)| hci).collect();

                *row = v
                    .iter()
                    .filter_map(|&(hci, cnt, ret)| {
                        if hci < g.class_names.len() {
                            Some(crate::report::HolderRow {
                                holder_class: pretty_class_name(&g.class_names[hci]),
                                count: cnt,
                                retained: ret,
                                level2: build_level2(hci),
                                via_class: vec![],
                            })
                        } else {
                            None
                        }
                    })
                    .collect();

                // Pass 2.5: bubble up multi-hop holders (up to 3 hops) that
                // are NOT already direct (level-1) holders. via_class records
                // the intermediate path from direct dominator toward the target.
                //
                // multi_hop[(upstream_hci, via_path)] = (total_count, total_retained)
                // via_path is ordered: [direct_l1_holder, ..., direct_l2_holder]
                // i.e. for a 2-hop chain A→B→Target: via=[B]
                //      for a 3-hop chain A→B→C→Target: via=[C, B]  (innermost first)
                // One row per (upstream class, path): summing an upstream class
                // over several paths while showing only one `via` made rows
                // like "A via B" exceed what B itself holds.
                let mut multi_hop: std::collections::HashMap<(usize, Vec<usize>), (u64, u64)> =
                    std::collections::HashMap::new();
                // Target bytes held through each direct holder class. A path
                // A → B → Target can carry at most what B holds of the target;
                // level2/level3 tallies are B's (or C's) OWN retained size,
                // which also covers everything else B holds. Without this cap
                // the multi-hop rows reported up to ~2× the class's retained.
                let direct_ret: std::collections::HashMap<usize, u64> =
                    v.iter().map(|&(hci, _, ret)| (hci, ret)).collect();

                // 2-hop: level-2 holders of level-1 holders
                let mut two_hop_hcis: std::collections::HashSet<usize> =
                    std::collections::HashSet::new();
                for &(hci, ..) in &v {
                    if hci >= class_count {
                        continue;
                    }
                    let cap = direct_ret.get(&hci).copied().unwrap_or(0);
                    for (&hci2, &(cnt2, ret2)) in &level2_accum[hci] {
                        if level1_hcis.contains(&hci2) || hci2 >= g.class_names.len() {
                            continue;
                        }
                        two_hop_hcis.insert(hci2);
                        let e = multi_hop.entry((hci2, vec![hci])).or_insert((0, 0));
                        e.0 += cnt2;
                        e.1 += ret2.min(cap);
                    }
                }

                // 3-hop: level-3 holders of level-2 holders (that weren't
                // already surfaced as direct or 2-hop holders)
                for &(hci, ..) in &v {
                    if hci >= class_count {
                        continue;
                    }
                    let cap1 = direct_ret.get(&hci).copied().unwrap_or(0);
                    for (&hci2, &(_, ret2)) in &level2_accum[hci] {
                        if hci2 >= class_count {
                            continue;
                        }
                        // A → C → B → Target carries at most what C → B does.
                        let cap = cap1.min(ret2);
                        for (&hci3, &(cnt3, ret3)) in &level3_accum[hci2] {
                            if level1_hcis.contains(&hci3)
                                || two_hop_hcis.contains(&hci3)
                                || hci3 >= g.class_names.len()
                                || hci2 >= g.class_names.len()
                            {
                                continue;
                            }
                            let e = multi_hop.entry((hci3, vec![hci2, hci])).or_insert((0, 0));
                            e.0 += cnt3;
                            e.1 += ret3.min(cap);
                        }
                    }
                }

                for ((hci_up, path), (cnt, ret)) in multi_hop {
                    row.push(crate::report::HolderRow {
                        holder_class: pretty_class_name(&g.class_names[hci_up]),
                        count: cnt,
                        retained: ret,
                        level2: vec![],
                        via_class: path
                            .iter()
                            .map(|&c| pretty_class_name(&g.class_names[c]))
                            .collect(),
                    });
                }

                row.sort_unstable_by(|a, b| {
                    b.retained
                        .cmp(&a.retained)
                        .then(a.holder_class.cmp(&b.holder_class))
                        .then(a.via_class.cmp(&b.via_class))
                });
                row.truncate(HOLDER_CAP);

                // BUG-2 fix: append the synthetic "(GC Root)" holder (if this
                // class has any directly-GC-root-held instances), then
                // re-sort by retained desc and re-cap so it lands in its
                // correct relative position rather than always trailing.
                let (gc_cnt, gc_ret) = gc_root_accum[rank];
                if gc_cnt > 0 {
                    row.push(crate::report::HolderRow {
                        holder_class: "(GC Root)".to_string(),
                        count: gc_cnt,
                        retained: gc_ret,
                        level2: vec![],
                        via_class: vec![],
                    });
                    row.sort_unstable_by(|a, b| {
                        b.retained
                            .cmp(&a.retained)
                            .then(a.holder_class.cmp(&b.holder_class))
                            .then(a.via_class.cmp(&b.via_class))
                    });
                    row.truncate(HOLDER_CAP);
                }
            }
        }
    }

    let biggest_classes: Vec<ClassRow> = class_order
        .iter()
        .take(top_n)
        .enumerate()
        .map(|(rank, &ci)| {
            let pretty = pretty_class_name(&g.class_names[ci]);
            let category = classifier.classify(&pretty).to_string();
            ClassRow {
                pretty_class: pretty,
                instances: class_count_map[ci],
                retained: class_retained[ci],
                category,
                holders: biggest_classes_holders
                    .get(rank)
                    .cloned()
                    .unwrap_or_default(),
            }
        })
        .collect();
    drop(class_retained);
    drop(class_count_map);
    drop(class_order);
    t_tc!("biggest_classes");

    // Prune below-threshold nodes (top-down) and convert to the sorted model.
    // Children are keyed by interned segment id; `seg_names` maps id -> name.
    let total = root.retained_heap;
    let threshold_bp = PACKAGE_THRESHOLD_BP;
    fn convert(
        name: String,
        b: Builder,
        total: u64,
        threshold_bp: u32,
        seg_names: &[String],
    ) -> PackageNode {
        let mut children: Vec<PackageNode> = b
            .children
            .into_iter()
            // Prune any child below the threshold share of the total.
            .filter(|(_, cb)| {
                cb.retained_heap as u128 * 10_000 >= total as u128 * threshold_bp as u128
            })
            .map(|(id, cb)| {
                convert(
                    seg_names[id as usize].clone(),
                    cb,
                    total,
                    threshold_bp,
                    seg_names,
                )
            })
            .collect();
        // Sort retained-desc, tie-broken by name-asc.
        children.sort_by(|a, b| {
            b.retained_heap
                .cmp(&a.retained_heap)
                .then_with(|| a.name.cmp(&b.name))
        });
        PackageNode {
            name,
            top_dominator_count: b.top_dominator_count,
            shallow_heap: b.shallow_heap,
            retained_heap: b.retained_heap,
            children,
        }
    }
    let biggest_packages = convert(String::new(), root, total, threshold_bp, &seg_names);
    t_tc!("package_tree_convert");

    // ── Post-loop finalization ────────────────────────────────────────────────
    // distribution + heap were computed inline in the package_tree_build loop.
    if dist_min_r == u64::MAX {
        dist_min_r = 0;
    }

    // ── Exact median via power-of-two bucket + targeted second scan ───────────
    // dist_counts[i] is the complete histogram already computed during the main loop.
    // Find the 64-bucket containing the median (position k/2 in descending order).
    // Then do ONE sequential pass over top_level (still unmodified here) collecting
    // retained values in that bucket, sort the small result, pick the exact value.
    // This eliminates the old sort_keys Vec (2.6 GB on the 34 GB dump) and its
    // two extra O(n) passes.
    let median_r = if k == 0 {
        0u64
    } else {
        let median_pos = k / 2; // 0-based position in descending order
        // Walk dist_counts from the LARGEST bucket downward, accumulating counts.
        let mut cum = 0u64;
        let mut med_bucket_idx = 0usize;
        'find_bucket: for bi in (0..64usize).rev() {
            let cnt = dist_counts[bi];
            if cum + cnt > median_pos as u64 {
                med_bucket_idx = bi;
                break 'find_bucket;
            }
            cum += cnt;
        }
        let bucket_median_pos = median_pos - cum as usize;
        let bucket_count = dist_counts[med_bucket_idx] as usize;
        let mut bucket_vals: Vec<u64> = Vec::with_capacity(bucket_count);
        // Precompute the bucket range as direct u64 bounds to avoid calling
        // checked_next_power_of_two for every element in the scan.
        // Bucket bi=0: r in [0,1] (next_power_of_two(0)==1, next_power_of_two(1)==1).
        // Bucket bi in [1,62]: r in (2^(bi-1), 2^bi].
        // Bucket bi=63: r in (2^62, u64::MAX] (checked_next_power_of_two returns None
        //               for r > 2^63, which is mapped to bucket 63 via unwrap_or(1<<63)).
        let buck_hi: u64 = if med_bucket_idx == 63 {
            u64::MAX
        } else {
            1u64 << med_bucket_idx
        };
        let buck_lo_excl: u64 = if med_bucket_idx == 0 {
            0
        } else {
            1u64 << (med_bucket_idx - 1)
        };
        // top_level[..k] is still the original unmodified list here.
        for &oi in &top_level[..k] {
            let r = g.retained[oi as usize];
            // bi=0: r <= 1 (r > 0 is NOT required: {0,1} both qualify)
            // bi>=1: buck_lo_excl < r <= buck_hi
            let in_bucket = if med_bucket_idx == 0 {
                r <= 1
            } else {
                r > buck_lo_excl && r <= buck_hi
            };
            if in_bucket {
                bucket_vals.push(r);
            }
        }
        if bucket_vals.is_empty() {
            0
        } else {
            bucket_vals.sort_unstable_by(|a, b| b.cmp(a));
            bucket_vals[bucket_median_pos.min(bucket_vals.len() - 1)]
        }
    };

    // ── Top-N extraction: write heap into top_level[..top_n] ─────────────────
    // Sort the heap (tiny, ≤top_n elements) descending by (retained DESC, idx ASC)
    // and fill top_level[0..heap.len()] with the top-N object indices.
    // NOTE: this must happen AFTER the median scan above, which needs the original
    // top_level[..k] contents.
    heap.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (slot, &(_, oi)) in top_level[..heap.len()].iter_mut().zip(heap.iter()) {
        *slot = oi;
    }
    t_tc!("sort_top_level");

    // ── Size distribution (from dist_counts already computed) ─────────────────
    let size_distribution = if k == 0 {
        TopSizeDistribution::default()
    } else {
        let dist_buckets: Vec<SizeBucket> = dist_counts
            .iter()
            .enumerate()
            .filter(|&(_, &c)| c > 0)
            .map(|(i, &c)| SizeBucket {
                upper_bytes: 1u64 << i,
                count: c,
            })
            .collect();
        TopSizeDistribution {
            buckets: dist_buckets,
            count: k as u64,
            min: dist_min_r,
            max: dist_max_r,
            median: median_r,
            total: total_ret,
        }
    };

    t_tc!("size_distribution");

    // Biggest Objects
    // Owner attribution (Class#field) for the biggest objects, resolved only
    // under `--collections` (fields_by_size_raw is None otherwise). Build a
    // reverse map pointee-dense-idx -> Class#field, restricted to the top-N
    // object indices we're about to emit so it stays small. First writer wins
    // (raw groups are already deterministically ordered).
    let biggest_owner: std::collections::HashMap<u32, String> = {
        use std::collections::{HashMap, HashSet};
        match g.fields_by_size_raw.as_ref() {
            Some(raw) => {
                let targets: HashSet<u32> = top_level.iter().take(top_n).copied().collect();
                let mut m: HashMap<u32, String> = HashMap::new();
                for fs in raw {
                    for &p in &fs.pointee_indices {
                        if targets.contains(&p) {
                            m.entry(p)
                                .or_insert_with(|| format!("{}#{}", fs.holder_class, fs.field));
                        }
                    }
                }
                m
            }
            None => std::collections::HashMap::new(),
        }
    };
    let biggest_objects: Vec<ObjRow> = top_level
        .iter()
        .take(top_n)
        .map(|&i| {
            let idx = i as usize;
            let ci = g.class_idx[idx] as usize;
            // For class objects, show the class they represent (MAT parity: no
            // "class " prefix)
            let display_class = if class_obj_repr(g, idx) != undef {
                let repr = class_obj_repr(g, idx) as usize;
                if repr < g.class_names.len() {
                    pretty_class_name(&g.class_names[repr])
                } else if ci < g.class_names.len() {
                    pretty_class_name(&g.class_names[ci])
                } else {
                    String::from("?")
                }
            } else if ci < g.class_names.len() {
                pretty_class_name(&g.class_names[ci])
            } else {
                String::from("?")
            };

            // R-01: pct/pct_bp are "retained share" so the denominator must be
            // total retained, not total shallow. Using total_shallow inflated the
            // displayed percentage when shallow << retained (typical for arrays).
            let pct = if total_ret > 0 {
                g.retained[idx] as f64 / total_ret as f64 * 100.0
            } else {
                0.0
            };
            // Integer basis points of the retained share, for deterministic
            // JSON output (round-half-to-even via f64::round on *10000).
            let pct_bp = if total_ret > 0 {
                (g.retained[idx] as f64 / total_ret as f64 * 10000.0).round() as u64
            } else {
                0
            };

            let owner = biggest_owner.get(&i).cloned();
            // held_via: use stack frame annotation only when no field owner found.
            let held_via = if owner.is_none() {
                stack_held_via.get(&i).cloned()
            } else {
                None
            };
            // holder_chain: walk up to 2 idom hops toward the GC root
            let holder_chain = if !g.idom.is_empty() {
                let mut chain = Vec::with_capacity(2);
                let mut cur = idx;
                for _ in 0..2 {
                    let par = g.idom[cur];
                    if par == undef || par == vroot || par as usize >= n {
                        break;
                    }
                    let par_ci = g.class_idx[par as usize] as usize;
                    if par_ci < g.class_names.len() {
                        chain.push(pretty_class_name(&g.class_names[par_ci]));
                    }
                    cur = par as usize;
                }
                chain
            } else {
                vec![]
            };
            ObjRow {
                obj_index_1based: idx + 1,
                object_index: idx,
                display_class: display_class.clone(),
                category: classifier.classify(&display_class).to_string(),
                shallow: g.shallow[idx] as u64,
                retained: g.retained[idx],
                pct_bp,
                pct,
                owner,
                held_via,
                holder_chain,
            }
        })
        .collect();

    t_tc!("biggest_objects");

    TopConsumers {
        biggest_objects,
        biggest_classes,
        threshold_bp,
        biggest_packages,
        size_distribution,
    }
}

#[cfg(test)]
mod fragmentation_tests {
    use super::*;

    #[test]
    fn fragmentation_ratio_zero_when_no_unreachable() {
        assert_eq!(compute_fragmentation_ratio(1000, 0), 0.0_f64);
    }

    #[test]
    fn fragmentation_ratio_half() {
        assert!((compute_fragmentation_ratio(500, 500) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn fragmentation_ratio_zero_empty_heap() {
        assert_eq!(compute_fragmentation_ratio(0, 0), 0.0_f64);
    }
}

#[cfg(test)]
mod top_level_sort_tests {
    // Proves the packed-u64 single-key sort used in `build_top_consumers`
    // (`sort_top_level`) produces byte-identical order to the reference
    // `retained desc, idx asc` comparator. The packing arithmetic
    // `((max_retained - retained) << idx_bits) | idx` is the delicate part, so
    // we exercise edge cases plus randomized inputs with heavy duplicate keys.

    // The reference: sort indices by retained desc, tie-broken by index asc.
    fn comparator_order(top_level: &[u32], retained: &[u64]) -> Vec<u32> {
        let mut v = top_level.to_vec();
        v.sort_unstable_by(|&a, &b| {
            retained[b as usize]
                .cmp(&retained[a as usize])
                .then(a.cmp(&b))
        });
        v
    }

    // Mirror of the production packed-key path (must stay in sync with
    // build_top_consumers). Returns None if the values don't co-fit in 64 bits,
    // in which case production falls back to the exact comparator.
    fn packed_order(top_level: &[u32], retained: &[u64]) -> Option<Vec<u32>> {
        if top_level.is_empty() {
            return Some(Vec::new());
        }
        // top_level is index-ascending in production; the test inputs honor that,
        // so the last element is the max index.
        let max_idx = *top_level.last().unwrap();
        let idx_bits = (u32::BITS - max_idx.leading_zeros()).max(1);
        let retained_bits = 64u32.saturating_sub(idx_bits);
        let max_retained = retained.iter().copied().max().unwrap_or(0);
        let fits = retained_bits >= 64 || max_retained < (1u64 << retained_bits);
        if !(fits && idx_bits < 64) {
            return None;
        }
        let idx_mask = (1u64 << idx_bits) - 1;
        let mut keys: Vec<u64> = top_level
            .iter()
            .map(|&i| {
                let inv = max_retained - retained[i as usize];
                (inv << idx_bits) | (i as u64 & idx_mask)
            })
            .collect();
        keys.sort_unstable();
        Some(keys.iter().map(|&k| (k & idx_mask) as u32).collect())
    }

    fn assert_matches(top_level: &[u32], retained: &[u64]) {
        let want = comparator_order(top_level, retained);
        let got = packed_order(top_level, retained)
            .expect("test inputs are constructed to fit in 64 bits");
        assert_eq!(got, want, "packed order != comparator order");
    }

    #[test]
    fn empty() {
        assert_matches(&[], &[]);
    }

    #[test]
    fn single() {
        assert_matches(&[0], &[42]);
    }

    #[test]
    fn distinct_retained() {
        // idx 0..5, retained increasing → sorted order is 4,3,2,1,0.
        let retained = vec![10u64, 20, 30, 40, 50];
        assert_matches(&[0, 1, 2, 3, 4], &retained);
    }

    #[test]
    fn all_equal_retained_preserves_idx_asc() {
        // Every retained equal → order is purely idx ascending (stable tiebreak).
        let retained = vec![7u64; 8];
        assert_matches(&[0, 1, 2, 3, 4, 5, 6, 7], &retained);
    }

    #[test]
    fn some_zero_retained() {
        let retained = vec![0u64, 5, 0, 5, 0];
        assert_matches(&[0, 1, 2, 3, 4], &retained);
    }

    #[test]
    fn max_retained_is_zero() {
        // max_retained == 0 → inv == 0 for all, key == idx, order is idx asc.
        let retained = vec![0u64, 0, 0];
        assert_matches(&[0, 1, 2], &retained);
    }

    #[test]
    fn randomized_heavy_duplicates() {
        // Deterministic xorshift PRNG; retained drawn from a tiny domain so many
        // ties collide, stressing the idx-asc tiebreak inside the packing.
        let mut state = 0x9E3779B97F4A7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for trial in 0..200 {
            let n = (next() % 300) as usize + 1;
            // Small retained domain (0..=6) => heavy duplicate keys.
            let retained: Vec<u64> = (0..n).map(|_| next() % 7).collect();
            // top_level is index-ascending, a subset of 0..n. Include all for
            // simplicity (still index-ascending).
            let top_level: Vec<u32> = (0..n as u32).collect();
            let want = comparator_order(&top_level, &retained);
            let got = packed_order(&top_level, &retained)
                .unwrap_or_else(|| panic!("trial {trial}: unexpected non-fit"));
            assert_eq!(got, want, "trial {trial}: n={n}");
        }
    }

    #[test]
    fn large_retained_values() {
        // Retained values in the hundreds of millions with a small index space:
        // idx_bits is tiny, retained_bits huge, so packing must not overflow.
        let retained = vec![900_000_000u64, 100, 500_000_000, 900_000_000, 0];
        assert_matches(&[0, 1, 2, 3, 4], &retained);
    }
}

#[cfg(test)]
mod histogram_select_tests {
    // Tests for the sequential top-N + histogram median used in sort_top_level.

    fn histogram_median(keys: &[u64]) -> u64 {
        let k = keys.len();
        if k == 0 {
            return 0;
        }
        let median_pos = k / 2;
        let mut lo = u64::MIN;
        let mut hi = u64::MAX;
        let mut target_pos = median_pos;
        let mut median_key = keys[0];

        'outer: for shift in (0u32..64).step_by(8).rev() {
            let lo_digit = (lo >> shift) as u8;
            let hi_digit = (hi >> shift) as u8;
            let mask_lo = if shift < 64 {
                (1u64 << shift).wrapping_sub(1)
            } else {
                0
            };
            let mut counts = [0u64; 256];
            for &key in keys.iter() {
                if key >= lo && key <= hi {
                    counts[((key >> shift) & 0xFF) as usize] += 1;
                }
            }
            for d in lo_digit..=hi_digit {
                let c = counts[d as usize];
                if c as usize > target_pos {
                    let above = if shift < 56 {
                        lo >> (shift + 8) << (shift + 8)
                    } else {
                        0
                    };
                    lo = above
                        | ((d as u64) << shift)
                        | (if d == lo_digit { lo & mask_lo } else { 0 });
                    hi = above
                        | ((d as u64) << shift)
                        | (if d == hi_digit { hi & mask_lo } else { mask_lo });
                    if c == 1 || shift == 0 {
                        for &key in keys.iter() {
                            if key >= lo && key <= hi {
                                median_key = key;
                                break 'outer;
                            }
                        }
                    }
                    break;
                }
                target_pos -= c as usize;
            }
        }
        median_key
    }

    fn reference_median(keys: &[u64]) -> u64 {
        let mut v = keys.to_vec();
        v.sort_unstable();
        v[v.len() / 2]
    }

    #[test]
    fn single_element() {
        assert_eq!(histogram_median(&[42]), 42);
    }

    #[test]
    fn two_elements() {
        assert_eq!(histogram_median(&[1, 5]), reference_median(&[1, 5]));
    }

    #[test]
    fn odd_sorted() {
        let keys = vec![1u64, 3, 7, 9, 11];
        assert_eq!(histogram_median(&keys), reference_median(&keys));
    }

    #[test]
    fn even_sorted() {
        let keys = vec![1u64, 2, 4, 8];
        assert_eq!(histogram_median(&keys), reference_median(&keys));
    }

    #[test]
    fn duplicates() {
        let keys = vec![5u64, 5, 5, 10, 10];
        assert_eq!(histogram_median(&keys), reference_median(&keys));
    }

    #[test]
    fn large_values() {
        let keys = vec![
            1_000_000_000u64,
            2_000_000_000,
            3_000_000_000,
            4_000_000_000,
            5_000_000_000,
        ];
        assert_eq!(histogram_median(&keys), reference_median(&keys));
    }

    #[test]
    fn max_u64() {
        let keys = vec![0u64, u64::MAX / 2, u64::MAX];
        assert_eq!(histogram_median(&keys), reference_median(&keys));
    }

    #[test]
    fn randomized() {
        let mut state = 0xDEADBEEF_CAFEBABEu64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for trial in 0..500 {
            let n = (next() % 200) as usize + 1;
            let keys: Vec<u64> = (0..n).map(|_| next()).collect();
            assert_eq!(
                histogram_median(&keys),
                reference_median(&keys),
                "trial {trial}: n={n}"
            );
        }
    }
}

#[cfg(test)]
mod attribution_tests {
    use super::*;

    fn rec(
        container_idx: u32,
        holder: &str,
        field: &str,
        kind: u8,
        container_class: &str,
        elements: u64,
    ) -> AttributionRaw {
        AttributionRaw {
            container_idx,
            holder_class: holder.to_string(),
            field: field.to_string(),
            container_kind: kind,
            container_class: container_class.to_string(),
            elements,
            // Arrays carry real capacity; here default it to elements so the
            // biggest-single capacity mirrors elements in these tests.
            capacity: elements,
        }
    }

    /// Empty holder-instance map ⇒ every row's `holder_instances` is 0. Used by
    /// most aggregate tests that don't exercise Metric A.
    fn no_holders() -> std::collections::HashMap<String, u64> {
        std::collections::HashMap::new()
    }

    /// Two keys with different total_elements come out in DESC order; the pure
    /// helper's most_overall/biggest_single are populated as expected.
    #[test]
    fn test_ordering_desc_by_elements() {
        // key A: com/foo/Big#items, one container idx 0 with 100 elements.
        // key B: com/foo/Small#items, one container idx 1 with 10 elements.
        let raw = vec![
            rec(0, "com/foo/Big", "items", 0, "java/util/ArrayList", 100),
            rec(1, "com/foo/Small", "items", 0, "java/util/ArrayList", 10),
        ];
        let retained = vec![5000u64, 500u64];
        // Metric A: holder-instance lookup keyed by PRETTIFIED class name.
        let mut holders = std::collections::HashMap::new();
        holders.insert("com.foo.Big".to_string(), 3u64);
        let ca = aggregate_collection_attribution(&raw, &retained, false, &holders, 8);
        assert_eq!(ca.most_overall.len(), 2);
        assert_eq!(ca.most_overall[0].holder_class, "com/foo/Big");
        assert_eq!(ca.most_overall[0].total_elements, 100);
        assert_eq!(ca.most_overall[0].total_retained, 5000);
        assert_eq!(
            ca.most_overall[0].holder_instances, 3,
            "holder_instances populated from the map"
        );
        assert_eq!(ca.most_overall[1].holder_instances, 0, "absent holder ⇒ 0");
        assert_eq!(ca.most_overall[1].holder_class, "com/foo/Small");
        // biggest_single mirrors the ordering.
        assert_eq!(ca.biggest_single[0].holder_class, "com/foo/Big");
        assert_eq!(ca.biggest_single[0].elements, 100);
        assert_eq!(
            ca.biggest_single[0].capacity, 100,
            "rec() defaults capacity to elements"
        );
        assert_eq!(ca.biggest_single[0].container_class, "java.util.ArrayList");
        assert!(!ca.truncated);
    }

    /// Distinct-container dedup: two records with the SAME container_idx under
    /// one key count that container's elements/retained ONCE, container_count 1.
    #[test]
    fn test_distinct_container_dedup() {
        // Two Cache instances share ONE map (container idx 0): the join emits
        // two rows with the same container_idx.
        let raw = vec![
            rec(0, "com/foo/Cache", "map", 0, "java/util/HashMap", 42),
            rec(0, "com/foo/Cache", "map", 0, "java/util/HashMap", 42),
        ];
        let retained = vec![9000u64];
        let ca = aggregate_collection_attribution(&raw, &retained, false, &no_holders(), 8);
        assert_eq!(ca.most_overall.len(), 1);
        let row = &ca.most_overall[0];
        assert_eq!(row.container_count, 1, "shared container counted once");
        assert_eq!(row.total_elements, 42, "elements not double-counted");
        assert_eq!(row.total_retained, 9000, "retained not double-counted");
    }

    /// Mixed kind: two DISTINCT containers of different kinds under one key
    /// yield container_kind == "mixed".
    #[test]
    fn test_mixed_kind() {
        // com/foo/Holder#data points at a collection (idx 0) and an object
        // array (idx 1) — distinct containers, different kinds.
        let raw = vec![
            rec(0, "com/foo/Holder", "data", 0, "java/util/ArrayList", 5),
            rec(1, "com/foo/Holder", "data", 6, "[Ljava/lang/Object;", 7),
        ];
        let retained = vec![100u64, 200u64];
        let ca = aggregate_collection_attribution(&raw, &retained, false, &no_holders(), 8);
        assert_eq!(ca.most_overall.len(), 1);
        assert_eq!(ca.most_overall[0].container_kind, "mixed");
        assert_eq!(ca.most_overall[0].container_count, 2);
        assert_eq!(ca.most_overall[0].total_elements, 12);
        assert_eq!(ca.most_overall[0].total_retained, 300);
    }

    /// Single-kind key keeps its own label (regression: not "mixed").
    #[test]
    fn test_single_kind_label() {
        let raw = vec![rec(0, "com/foo/H", "arr", 7, "[I", 3)];
        let retained = vec![64u64];
        let ca = aggregate_collection_attribution(&raw, &retained, true, &no_holders(), 8);
        assert_eq!(ca.most_overall[0].container_kind, "primitive array");
        assert!(ca.truncated);
    }

    /// Retained lookup is defensive: an out-of-range container_idx contributes 0.
    #[test]
    fn test_out_of_range_retained_is_zero() {
        let raw = vec![rec(99, "com/foo/H", "f", 0, "java/util/ArrayList", 1)];
        let retained = vec![10u64]; // idx 99 is out of range
        let ca = aggregate_collection_attribution(&raw, &retained, false, &no_holders(), 8);
        assert_eq!(ca.most_overall[0].total_retained, 0);
        assert_eq!(ca.biggest_single[0].retained, 0);
    }
}

#[cfg(test)]
mod dom_subtree_tests {
    use super::*;

    #[test]
    fn obj_graph_flat_node_has_dom_subtree_count() {
        let n = ObjGraphFlatNode {
            display_class: "Foo".to_string(),
            shallow: 0,
            retained: 0,
            edges_unknown: false,
            edges_truncated: false,
            idom: None,
            dom_subtree_count: 1,
            subtree_classes: Vec::new(),
        };
        assert_eq!(n.dom_subtree_count, 1);
    }
}

// ── Field statistics ─────────────────────────────────────────────────────────

/// Compute per-class reference-field statistics for the top-50 most common
/// classes by instance count. For each class, counts total outbound reference
/// edges (non-null refs in the CSR forward graph) and sums the retained sizes
/// of their targets. Field names are empty strings because the CSR does not
/// carry field names unless `--ref-paths` was used.
pub fn build_field_stats(g: &Graph) -> FieldStats {
    // Count instances per class histogram row index
    let mut row_counts: Vec<u64> = vec![0u64; g.class_names.len()];
    for &ci in &g.class_idx {
        if (ci as usize) < row_counts.len() {
            row_counts[ci as usize] += 1;
        }
    }

    // Top-50 classes by instance count
    let mut ranked: Vec<(usize, u64)> = row_counts
        .iter()
        .enumerate()
        .filter(|(_, c)| **c > 0)
        .map(|(i, &c)| (i, c))
        .collect();
    ranked.sort_unstable_by_key(|r: &(usize, u64)| std::cmp::Reverse(r.1));
    ranked.truncate(50);

    let target_rows: std::collections::HashSet<usize> = ranked.iter().map(|(i, _)| *i).collect();
    let retained_len = g.retained.len();

    // Per-class, per-field accumulators: (non_null_counts, retained_sums)
    use std::collections::HashMap;
    let mut acc_map: HashMap<usize, (Vec<u64>, Vec<u64>)> = HashMap::new();
    for &(ci, _) in &ranked {
        let n_fields = g
            .class_ref_field_names
            .get(ci)
            .map(|v| v.len())
            .unwrap_or(0);
        acc_map.insert(ci, (vec![0u64; n_fields], vec![0u64; n_fields]));
    }

    for (obj, &ci_u32) in g.class_idx.iter().enumerate() {
        let ci = ci_u32 as usize;
        if !target_rows.contains(&ci) {
            continue;
        }
        let (nn, rt) = match acc_map.get_mut(&ci) {
            Some(v) => v,
            None => continue,
        };
        if obj + 1 >= g.fwd_offsets.len() {
            continue;
        }
        let start = g.fwd_offsets[obj] as usize;
        let end = g.fwd_offsets[obj + 1] as usize;
        // Skip pos start+0 (class-object edge); field slots start at start+1
        for pos in (start + 1)..end {
            let slot = pos - (start + 1);
            if slot >= nn.len() {
                break;
            }
            // g.fwd_targets is ChunkU32; use .get(pos) to index
            let tgt = g.fwd_targets.get(pos) as usize;
            if tgt < retained_len {
                nn[slot] += 1;
                rt[slot] += g.retained[tgt];
            }
        }
    }

    let classes = ranked
        .into_iter()
        .map(|(ci, instance_count)| {
            let class_name = g.class_names[ci].clone();
            let names = g.class_ref_field_names.get(ci).cloned().unwrap_or_default();
            let (nn, rt) = acc_map.remove(&ci).unwrap_or_default();

            let ref_fields = if names.is_empty() {
                // No reference field schema for this class — report no field data
                vec![FieldRefStat {
                    field_name: String::new(),
                    null_count: 0,
                    non_null_count: 0,
                    total_retained: 0,
                }]
            } else {
                names
                    .iter()
                    .enumerate()
                    .map(|(slot, name)| {
                        let nonnull = nn.get(slot).copied().unwrap_or(0);
                        FieldRefStat {
                            field_name: name.clone(),
                            null_count: instance_count.saturating_sub(nonnull),
                            non_null_count: nonnull,
                            total_retained: rt.get(slot).copied().unwrap_or(0),
                        }
                    })
                    .collect()
            };
            ClassFieldStats {
                class_name,
                instance_count,
                ref_fields,
            }
        })
        .collect();

    FieldStats { classes }
}

#[cfg(test)]
mod leak_indicator_tests {
    use super::*;

    #[test]
    fn anonymous_class_patterns() {
        // These should match:
        assert!(is_anonymous_class("com/example/Foo$1")); // anon inner
        assert!(is_anonymous_class("com/example/Foo$$Lambda$42/0x1234")); // lambda
        assert!(is_anonymous_class("com/example/Foo$Proxy1")); // proxy
        assert!(is_anonymous_class("com/example/$$Anon")); // anon
        // These should NOT match:
        assert!(!is_anonymous_class("com/example/Foo$Bar")); // named inner
        assert!(!is_anonymous_class("java/lang/String")); // plain class
    }
}

#[cfg(test)]
mod culprit_resolution_tests {
    use super::*;

    #[test]
    fn stdlib_class_prefixes() {
        // Should match (stdlib — not actionable to name as "the" culprit):
        assert!(is_stdlib_class("java.lang.Object[]"));
        assert!(is_stdlib_class("java.util.HashMap"));
        assert!(is_stdlib_class("javax.swing.JPanel"));
        assert!(is_stdlib_class(
            "jdk.internal.loader.ClassLoaders$AppClassLoader"
        ));
        assert!(is_stdlib_class("sun.security.util.KnownOIDs"));
        assert!(is_stdlib_class("com.sun.proxy.Proxy"));
        assert!(is_stdlib_class("scala.collection.immutable.$colon$colon"));
        assert!(is_stdlib_class("kotlin.collections.ArrayDeque"));
        assert!(is_stdlib_class("byte[]"));
        assert!(is_stdlib_class("int[]"));
        // Should NOT match (application/third-party code):
        assert!(!is_stdlib_class("com.example.Node"));
        assert!(!is_stdlib_class("org.apache.commons.lang3.StringUtils"));
        assert!(!is_stdlib_class(
            "cafesat.asts.core.Trees$ConnectiveApplication"
        ));
        // A class merely CONTAINING "java." mid-string must not match the prefix check.
        assert!(!is_stdlib_class("com.example.javatools.Helper"));
    }

    #[test]
    fn jdk_collection_internal_excludes_containers_and_backing_structures() {
        let containers = jdk_container_class_names();
        // Generic containers themselves.
        assert!(is_jdk_collection_internal(
            "java.util.ArrayList",
            &containers
        ));
        assert!(is_jdk_collection_internal("java.util.HashMap", &containers));
        // Backing arrays / internal node types.
        assert!(is_jdk_collection_internal(
            "java.lang.Object[]",
            &containers
        ));
        assert!(is_jdk_collection_internal("java.lang.Object", &containers));
        assert!(is_jdk_collection_internal(
            "java.util.HashMap$Node",
            &containers
        ));
        assert!(is_jdk_collection_internal("byte[]", &containers));
        // A real GC-root-held class (e.g. Thread) is NOT excluded — naming
        // it as a culprit IS actionable ("investigate this thread's locals").
        assert!(!is_jdk_collection_internal("java.lang.Thread", &containers));
        // Application classes are never excluded.
        assert!(!is_jdk_collection_internal("com.example.Node", &containers));
    }
}

#[cfg(test)]
mod resource_and_root_type_tests {
    use super::*;
    use crate::report::ResourceKind;
    use crate::types::heap;

    #[test]
    fn resource_handle_kind_jdk_file_and_socket() {
        for c in [
            "java.io.FileInputStream",
            "java.io.FileOutputStream",
            "java.io.RandomAccessFile",
            "sun.nio.ch.FileChannelImpl",
            "java.io.FileDescriptor",
        ] {
            assert_eq!(resource_handle_kind(c), Some(ResourceKind::File), "{c}");
        }
        for c in [
            "java.net.Socket",
            "java.net.ServerSocket",
            "java.net.SocketImpl",
            "sun.nio.ch.SocketChannelImpl",
            "sun.nio.ch.ServerSocketChannelImpl",
            "sun.nio.ch.DatagramChannelImpl",
            "java.net.PlainSocketImpl",
        ] {
            assert_eq!(resource_handle_kind(c), Some(ResourceKind::Socket), "{c}");
        }
    }

    #[test]
    fn resource_handle_kind_jdk_non_handles() {
        for c in [
            "java.io.File",
            "java.util.HashMap",
            "java.io.FileReader",
            "java.sql.Connection",
            "java.net.URL",
        ] {
            assert_eq!(resource_handle_kind(c), None, "{c}");
        }
        // Non-JDK package with a JDK-looking simple name is not a JDK handle.
        assert_eq!(resource_handle_kind("com.example.FileInputStream"), None);
        assert_eq!(resource_handle_kind("com.example.net.Socket"), None);
    }

    #[test]
    fn resource_handle_kind_jdbc_drivers_and_pools() {
        for c in [
            "com.mysql.cj.jdbc.ConnectionImpl",
            "org.postgresql.jdbc.PgConnection",
            "oracle.jdbc.driver.T4CConnection",
            "com.zaxxer.hikari.pool.HikariProxyConnection",
            "org.apache.commons.dbcp2.PoolableConnection",
            "com.mchange.v2.c3p0.impl.NewProxyConnection",
        ] {
            assert_eq!(
                resource_handle_kind(c),
                Some(ResourceKind::JdbcConnection),
                "{c}"
            );
        }
        for c in [
            "com.mysql.cj.jdbc.ClientPreparedStatement",
            "com.zaxxer.hikari.pool.HikariProxyPreparedStatement",
            "oracle.jdbc.driver.OracleStatement",
            "com.mysql.cj.jdbc.result.ResultSetImpl",
            "com.ibm.db2.jcc.am.ResultSet",
        ] {
            assert_eq!(
                resource_handle_kind(c),
                Some(ResourceKind::JdbcStatement),
                "{c}"
            );
        }
    }

    #[test]
    fn resource_handle_kind_false_positives() {
        for c in [
            "org.apache.ibatis.mapping.MappedStatement",
            "gudusoft.gsqlparser.ESqlStatementType",
            "gudusoft.gsqlparser.stmt.TSelectSqlStatement",
            "com.dynatrace.agent.util.jdbc.connectiondata.ConnectionData",
            "com.example.Connection",
            "com.example.ConnectionPool",
            "Connection",
        ] {
            assert_eq!(resource_handle_kind(c), None, "{c}");
        }
    }

    #[test]
    fn resource_handle_kind_arrays_are_never_handles() {
        for c in [
            "java.net.Socket[]",
            "java.io.FileInputStream[]",
            "com.mysql.cj.jdbc.ConnectionImpl[]",
            "com.zaxxer.hikari.pool.HikariProxyConnection[]",
        ] {
            assert_eq!(resource_handle_kind(c), None, "{c}");
        }
    }

    #[test]
    fn root_type_rank_order() {
        let order = [
            "Thread",
            "Java Frame",
            "JNI Local",
            "Native Stack",
            "Thread Block",
            "Busy Monitor",
            "System Class",
            "Interned String",
            "JNI Global",
            "something else",
        ];
        for w in order.windows(2) {
            assert!(
                root_type_rank(w[0]) < root_type_rank(w[1]),
                "{} should outrank {}",
                w[0],
                w[1]
            );
        }
        assert_eq!(
            root_type_rank("Busy Monitor"),
            root_type_rank("JNI Monitor")
        );
        assert_eq!(
            root_type_rank("System Class"),
            root_type_rank("Sticky Class")
        );
    }

    #[test]
    fn preferred_root_type_thread_beats_jni_global_both_orders() {
        assert_eq!(
            preferred_root_type(heap::ROOT_JNI_GLOBAL, heap::ROOT_THREAD_OBJ),
            heap::ROOT_THREAD_OBJ
        );
        assert_eq!(
            preferred_root_type(heap::ROOT_THREAD_OBJ, heap::ROOT_JNI_GLOBAL),
            heap::ROOT_THREAD_OBJ
        );
    }

    #[test]
    fn preferred_root_type_jni_global_beats_unknown_both_orders() {
        let unknown = 0x7Fu8;
        assert!(gc_root_type_label_opt(unknown).is_none());
        assert_eq!(
            preferred_root_type(unknown, heap::ROOT_JNI_GLOBAL),
            heap::ROOT_JNI_GLOBAL
        );
        assert_eq!(
            preferred_root_type(heap::ROOT_JNI_GLOBAL, unknown),
            heap::ROOT_JNI_GLOBAL
        );
        // Same tag is a fixed point.
        assert_eq!(
            preferred_root_type(heap::ROOT_THREAD_OBJ, heap::ROOT_THREAD_OBJ),
            heap::ROOT_THREAD_OBJ
        );
        // Java Frame beats Sticky Class.
        assert_eq!(
            preferred_root_type(heap::ROOT_STICKY_CLASS, heap::ROOT_JAVA_FRAME),
            heap::ROOT_JAVA_FRAME
        );
    }
}

/// Name the static field holding each treeified map (`Owner.field`), which the
/// field-decode scan cannot see (it only records instance-field owners).
/// `g.static_owners` is the same pointee → (class row, field-name idx) map the
/// leak-suspect builder uses.
fn with_treeified_static_holders(
    mut c: crate::report::CollectionsAnalysis,
    g: &Graph,
) -> crate::report::CollectionsAnalysis {
    for m in &mut c.treeified_bins.maps {
        let Some(idx) = m.object_index.and_then(|i| u32::try_from(i).ok()) else {
            continue;
        };
        let Some(&(class_row, name_idx)) = g.static_owners.get(&idx) else {
            continue;
        };
        let Some(cls) = g.class_names.get(class_row as usize) else {
            continue;
        };
        let cls = pretty_class_name(cls);
        // Same source as the leak suspects' `owner_static_field`: pass 1 keeps
        // the static field names (the forward-graph name pool is empty unless
        // --ref-paths is on).
        let field = g
            .static_field_names
            .get(name_idx as usize)
            .filter(|f| !f.is_empty());
        m.holder = Some(cls);
        m.holder_static = true;
        m.holder_static_field = field.cloned().unwrap_or_default();
    }
    c
}

#[cfg(test)]
mod anonymous_inner_tests {
    use super::is_anonymous_inner_of;

    #[test]
    fn anonymous_inner_classes_reach_their_outer_through_this0() {
        assert!(is_anonymous_inner_of(
            "com.x.UserProfile$1",
            "com.x.UserProfile"
        ));
        assert!(is_anonymous_inner_of(
            "com.x.UserProfile$1Local",
            "com.x.UserProfile"
        ));
        // Named nested classes and unrelated classes: no claim.
        assert!(!is_anonymous_inner_of(
            "com.x.UserProfile$Builder",
            "com.x.UserProfile"
        ));
        assert!(!is_anonymous_inner_of("com.x.Other$1", "com.x.UserProfile"));
        assert!(!is_anonymous_inner_of(
            "com.x.UserProfile",
            "com.x.UserProfile"
        ));
    }
}

#[cfg(test)]
mod thread_culprit_tests {
    use super::resolve_primary_culprits;
    use crate::report::model::{LeakSuspects, PathStep, Suspect};

    fn step(class: &str, retained: u64) -> PathStep {
        PathStep {
            depth: 0,
            obj_index_1based: 1,
            object_index: 0,
            display_class: class.into(),
            retained,
            is_class_mirror: false,
        }
    }

    fn thread_suspect(path: Vec<PathStep>) -> LeakSuspects {
        LeakSuspects {
            total_shallow: 72_000_000,
            suspects: vec![Suspect {
                is_single: true,
                pretty_class: "java.lang.Thread".into(),
                instance_count: 1,
                retained: 68_871_792,
                root_type_label: "Thread".into(),
                path,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn a_thread_is_never_the_culprit_when_one_collection_below_it_holds_everything() {
        // swiss-cheese dumped mid-grow: Thread → ArrayList → Object[].
        let leaks = thread_suspect(vec![
            step("java.lang.Thread", 68_871_792),
            step("java.util.ArrayList", 68_749_984),
            step("java.lang.Object[]", 68_749_960),
        ]);
        let c = resolve_primary_culprits(&leaks);
        assert_eq!(c[0].class_name, "java.util.ArrayList");
        assert_eq!(c[0].retained, 68_749_984);
    }

    #[test]
    fn a_thread_holding_only_an_internal_array_names_the_array() {
        // memo-cache dumped mid-resize: Thread → ConcurrentHashMap$Node[] (the table).
        let leaks = thread_suspect(vec![
            step("java.lang.Thread", 68_871_792),
            step("java.util.concurrent.ConcurrentHashMap$Node[]", 67_100_000),
        ]);
        let c = resolve_primary_culprits(&leaks);
        assert_eq!(
            c[0].class_name,
            "java.util.concurrent.ConcurrentHashMap$Node[]"
        );
    }

    #[test]
    fn a_thread_that_spreads_its_heap_stays_the_culprit() {
        // No single child holds (nearly) all of it: the thread is the answer.
        let leaks = thread_suspect(vec![
            step("java.lang.Thread", 68_871_792),
            step("java.util.ArrayList", 20_000_000),
        ]);
        let c = resolve_primary_culprits(&leaks);
        assert_eq!(c[0].class_name, "java.lang.Thread");
    }
}
