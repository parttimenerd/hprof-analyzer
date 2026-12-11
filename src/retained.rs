//! Retained-size accumulation over the dominator tree.
//!
//! After the dominator tree is built, each object's retained size is the sum of
//! shallow sizes of every object it dominates. This module folds those sums up
//! the tree in a single post-order DFS, fused with the `hasSameClassAncestor`
//! bitset and a dominator-depth histogram so all three fall out of one traversal
//! (avoiding extra ~2GB per-object passes at the inbound+dominator RSS peak).

/// The dominator-children CSR: for each node `v` (0..n, plus the virtual root
/// at `n`), its dominator-tree children are `targets()[start(v)..end(v)]`.
///
/// `Dense` is the CSR from [`build_dom_children_csr`] as-is (one offset per
/// node). `Compact` keeps offsets only for nodes that have children, plus a
/// bitset with a rank index (~12 bytes per 64 nodes): most heap objects
/// dominate nothing, and the dense offsets array (4 bytes × n, ~2 GB at 514 M
/// objects) sat in the binding RSS window of basic analysis (retained sizes →
/// build_model). The CLI pipeline uses `Compact`; cache-backed paths keep
/// `Dense` (the on-disk arrays are dense).
pub enum DomChildren {
    Dense { off: Vec<u32>, tgt: Vec<u32> },
    Compact(CompactChildren),
}

pub struct CompactChildren {
    /// Bit v set = node v has at least one child.
    has: Vec<u64>,
    /// rank[w] = number of set bits in has[..w].
    rank: Vec<u32>,
    /// Child start per node-with-children, in node order, plus a final sentinel.
    off: Vec<u32>,
    tgt: Vec<u32>,
    /// Number of nodes (rows), i.e. dense `off.len() - 1`.
    rows: usize,
}

impl DomChildren {
    /// Convert a dense CSR to the compact form (frees the dense offsets).
    pub fn compact(off: Vec<u32>, tgt: Vec<u32>) -> Self {
        let rows = off.len().saturating_sub(1);
        let words = rows.div_ceil(64);
        let mut has = vec![0u64; words];
        let mut starts = Vec::new();
        for v in 0..rows {
            if off[v + 1] > off[v] {
                has[v >> 6] |= 1u64 << (v & 63);
                starts.push(off[v]);
            }
        }
        starts.push(off.last().copied().unwrap_or(0));
        drop(off);
        let mut rank = Vec::with_capacity(words);
        let mut acc = 0u32;
        for &w in &has {
            rank.push(acc);
            acc += w.count_ones();
        }
        starts.shrink_to_fit();
        DomChildren::Compact(CompactChildren {
            has,
            rank,
            off: starts,
            tgt,
            rows,
        })
    }

    /// Start of `v`'s children in `targets()` (empty range for no children or
    /// an out-of-range `v`).
    #[inline]
    pub fn start(&self, v: usize) -> u32 {
        self.range(v).0
    }

    /// End (exclusive) of `v`'s children in `targets()`.
    #[inline]
    pub fn end(&self, v: usize) -> u32 {
        self.range(v).1
    }

    #[inline]
    pub fn range(&self, v: usize) -> (u32, u32) {
        match self {
            DomChildren::Dense { off, .. } => {
                if v + 1 < off.len() {
                    (off[v], off[v + 1])
                } else {
                    (0, 0)
                }
            }
            DomChildren::Compact(c) => {
                if v >= c.rows {
                    return (0, 0);
                }
                let w = c.has[v >> 6];
                let bit = 1u64 << (v & 63);
                if w & bit == 0 {
                    return (0, 0);
                }
                let r = c.rank[v >> 6] as usize + (w & (bit - 1)).count_ones() as usize;
                (c.off[r], c.off[r + 1])
            }
        }
    }

    /// The children of `v` (empty for none / out of range).
    #[inline]
    pub fn children(&self, v: usize) -> &[u32] {
        let (s, e) = self.range(v);
        &self.targets()[s as usize..e as usize]
    }

    pub fn targets(&self) -> &[u32] {
        match self {
            DomChildren::Dense { tgt, .. } => tgt,
            DomChildren::Compact(c) => &c.tgt,
        }
    }

    /// The dense CSR, if this is the `Dense` form.
    pub fn into_dense(self) -> Option<(Vec<u32>, Vec<u32>)> {
        match self {
            DomChildren::Dense { off, tgt } => Some((off, tgt)),
            DomChildren::Compact(_) => None,
        }
    }

    /// The dense `(offsets, targets)` slices, or empty slices for `Compact`
    /// (callers that need the dense CSR — OQL dominator queries, MAT — keep
    /// the `Dense` form).
    pub fn dense_parts(&self) -> (&[u32], &[u32]) {
        match self {
            DomChildren::Dense { off, tgt } => (off, tgt),
            DomChildren::Compact(_) => (&[], &[]),
        }
    }

    /// Number of rows (nodes incl. the virtual root): dense `off.len() - 1`.
    pub fn rows(&self) -> usize {
        match self {
            DomChildren::Dense { off, .. } => off.len().saturating_sub(1),
            DomChildren::Compact(c) => c.rows,
        }
    }
}

/// Build the dominator-children CSR from `idom`.
///
/// Returns `(child_off, child_tgt)` where `child_off` has length `n+2` (so
/// `child_off[node]..child_off[node+1]` bounds node's children, and
/// `child_off[n+1]` bounds vroot's children) and `child_tgt` lists child node
/// indices grouped by parent. Built once and shared by compute_retained's
/// hasSame DFS and report::leak_suspects (both previously rebuilt it).
pub fn build_dom_children_csr(n: usize, idom: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let undef = u32::MAX;
    // Single offsets array of length n+2 (no separate child_deg ~2GB @514M).
    // Step 1: count each parent's degree into child_off[p+1] (shifted by one).
    let mut child_off: Vec<u32> = vec![0u32; n + 2];
    for u in 0..n {
        let p = idom[u];
        if p == undef || p == u as u32 || p as usize > n {
            continue;
        }
        child_off[p as usize + 1] += 1;
    }
    // Step 2: prefix-sum in place -> child_off[i] is node i's children START.
    // Each of the n nodes contributes at most one edge (to a parent <= n,
    // enforced above), so the sum is <= n and cannot overflow u32.
    for i in 0..=n {
        child_off[i + 1] += child_off[i];
    }
    let total_children = child_off[n + 1] as usize;
    let mut child_tgt: Vec<u32> = vec![u32::MAX; total_children];
    // Step 3: in-place CSR fill: advance child_off[p] itself as the write cursor
    // (no ~n-length cursor clone). After the fill, child_off[d] has walked forward
    // to d's END index, so right-shift by one to restore the canonical offsets.
    // Range MUST be 1..=n+1 so child_off[n+1] (vroot's child end) is preserved.
    for u in 0..n {
        let p = idom[u];
        if p == undef || p == u as u32 || p as usize > n {
            continue;
        }
        child_tgt[child_off[p as usize] as usize] = u as u32;
        child_off[p as usize] += 1;
    }
    for i in (1..=n + 1).rev() {
        child_off[i] = child_off[i - 1];
    }
    child_off[0] = 0;
    (child_off, child_tgt)
}

/// Compute retained sizes, the hasSameClassAncestor bitset, and depth histogram.
///
/// # Arguments
/// * `n`                   - number of real objects (vroot has index n)
/// * `shallow`             - shallow size per object, len = n
/// * `class_idx`           - class index per object, len = n
/// * `class_count`         - number of distinct classes (bounds class-indexed scratch)
/// * `class_obj_class_idx` - which class each class-obj represents (sparse map; absent key = not a class obj)
/// * `child_off`/`child_tgt` - dominator-children CSR from `build_dom_children_csr`
///
/// # Returns
/// `(retained, has_same_class_ancestor, depth_counts)`; `retained` and the
/// bitset have length n, `depth_counts[d-1]` counts reachable nodes at dom depth d.
pub fn compute_retained(
    n: usize,
    shallow: &[u32],
    class_idx: &[u32],
    class_count: usize,
    class_obj_class_idx: &std::collections::HashMap<u32, u32>,
    jlc_idx: u32,
    dc: &DomChildren,
) -> (Vec<u64>, crate::bitset::Bitset, Vec<u64>) {
    let child_tgt = dc.targets();
    let vroot = n as u32;
    let undef = u32::MAX;

    // B2 dominator-depth histogram, tallied for free during the DFS below.
    // depth_counts[d-1] = # reachable objects at dominator depth d (1 = directly
    // under vroot). This replaces a separate ~2GB per-object `memo` scan in
    // report::build_system_overview: the DFS already visits every reachable node
    // once with its stack depth in hand, so the histogram costs only this small
    // depth-indexed Vec (bounded by the longest dominator chain).
    let mut depth_counts: Vec<u64> = Vec::new();

    // ── Retained size: dom-tree post-order fold (fused into the hasSame DFS) ─
    // Initialize retained[v] = shallow[v] for all real objects. The subtree
    // rollup (retained[idom[v]] += retained[v]) happens on the DFS pop branch
    // below — a valid post-order over the dominator tree, bit-exact to the old
    // reverse-RPO loop (u64 add; each child finalized before flowing to parent).
    // This removes the ~2GB rpo_order array from the inbound+dominator peaks.
    let mut retained: Vec<u64> = shallow.iter().map(|&s| s as u64).collect();

    // ── hasSameClassAncestor + size rollup: post-order DFS of dominator tree ─
    // The dominator-children CSR (child_off/child_tgt) is built ONCE by
    // build_dom_children_csr and shared with report::leak_suspects.
    crate::trace::probe("retained: before hasSame DFS");
    // Iterative DFS over the dominator tree starting from vroot.
    let mut has_same = crate::bitset::Bitset::with_len(n);

    // class_to_last_depth[c] = stack depth (sp) when class c was last pushed (0 = not on stack)
    // class_obj_depth[c]     = stack depth when class-object for class c was pushed (0 = not on stack)
    let mut class_to_last_depth: Vec<u32> = vec![0u32; class_count];
    let mut class_obj_depth: Vec<u32> = vec![0u32; class_count];

    // Fused DFS stack: all 6 per-frame fields in one struct so the hot-path
    // push/pop touches one contiguous memory region instead of 6 separate Vecs.
    // 24 bytes per frame; the top frame and a few neighbours fit in one cache line.
    struct StackFrame {
        node: u32,
        child_idx: u32,
        saved_depth: u32,
        saved_obj_depth: u32,
        cls: u32,
        ci: u32,
    }
    let mut stk: Vec<StackFrame> = Vec::new();

    // Push virtual root (index n) to seed the DFS.
    stk.push(StackFrame {
        node: vroot,
        child_idx: dc.start(n),
        saved_depth: 0,
        saved_obj_depth: 0,
        cls: undef,
        ci: undef,
    });

    while !stk.is_empty() {
        let top = stk.len() - 1;
        let (v, next_child_pos) = {
            let f = &stk[top];
            (f.node, f.child_idx)
        };
        let end_child = dc.end(v as usize);

        if next_child_pos < end_child {
            // Advance child iterator on the current frame.
            let child = child_tgt[next_child_pos as usize];
            stk[top].child_idx = next_child_pos + 1;

            let cls = if (child as usize) < n {
                class_idx[child as usize]
            } else {
                undef
            };
            let ci = if (child as usize) < n && class_idx[child as usize] == jlc_idx {
                class_obj_class_idx.get(&child).copied().unwrap_or(undef)
            } else {
                undef
            };

            // sp_new = depth the child will have on the stack (1-based, vroot is depth 1).
            let sp_new = (stk.len() + 1).min(u32::MAX as usize) as u32;

            // B2 tally: the child's dominator depth (vroot's direct children = 1)
            // is sp_new - 1. Every reachable node is pushed exactly once here, so
            // this reproduces the old per-object memo histogram bit-for-bit.
            let b2_depth = (sp_new - 1) as usize;
            if b2_depth > depth_counts.len() {
                depth_counts.resize(b2_depth, 0);
            }
            depth_counts[b2_depth - 1] += 1;

            // Check and update class_to_last_depth for the child's own class.
            let saved_depth = if cls != undef && (cls as usize) < class_count {
                if class_to_last_depth[cls as usize] > 0 || class_obj_depth[cls as usize] > 0 {
                    has_same.set(child as usize);
                }
                let sd = class_to_last_depth[cls as usize];
                class_to_last_depth[cls as usize] = sp_new;
                sd
            } else {
                0u32
            };

            // Check and update class_obj_depth for the class this object represents.
            let saved_obj_depth = if ci != undef && (ci as usize) < class_count {
                let sod = class_obj_depth[ci as usize];
                class_obj_depth[ci as usize] = sp_new;
                sod
            } else {
                0u32
            };

            // Push child frame.
            stk.push(StackFrame {
                node: child,
                child_idx: dc.start(child as usize),
                saved_depth,
                saved_obj_depth,
                cls,
                ci,
            });
        } else {
            // All children of v processed — roll up retained size into parent
            // (subtree total now final), then restore saved state and pop.
            // Parent is stk[top-1].node: the node that pushed v in this DFS
            // over the dominator tree, which is exactly idom[v]. This avoids
            // keeping the ~2 GB idom array live during compute_retained.
            if top > 0 {
                let parent = stk[top - 1].node;
                if parent != vroot {
                    retained[parent as usize] += retained[v as usize];
                }
            }
            let cls = stk[top].cls;
            let ci = stk[top].ci;
            if cls != undef && (cls as usize) < class_count {
                class_to_last_depth[cls as usize] = stk[top].saved_depth;
            }
            if ci != undef && (ci as usize) < class_count {
                class_obj_depth[ci as usize] = stk[top].saved_obj_depth;
            }
            stk.pop();
        }
    }
    crate::trace::probe("retained: after hasSame DFS");

    (retained, has_same, depth_counts)
}

#[cfg(test)]
mod tests {
    /// compute_retained over the dense AND the compact children CSR; both
    /// must agree. Returns the dense result.
    #[allow(clippy::too_many_arguments)]
    fn cr(
        n: usize,
        shallow: &[u32],
        class_idx: &[u32],
        class_count: usize,
        class_obj_class_idx: &std::collections::HashMap<u32, u32>,
        jlc_idx: u32,
        co: &[u32],
        ct: &[u32],
    ) -> (Vec<u64>, crate::bitset::Bitset, Vec<u64>) {
        let dense = DomChildren::Dense {
            off: co.to_vec(),
            tgt: ct.to_vec(),
        };
        let compact = DomChildren::compact(co.to_vec(), ct.to_vec());
        for v in 0..dense.rows() {
            assert_eq!(dense.children(v), compact.children(v), "children of {v}");
        }
        let d = compute_retained(
            n,
            shallow,
            class_idx,
            class_count,
            class_obj_class_idx,
            jlc_idx,
            &dense,
        );
        let c = compute_retained(
            n,
            shallow,
            class_idx,
            class_count,
            class_obj_class_idx,
            jlc_idx,
            &compact,
        );
        assert_eq!(d.0, c.0, "retained: dense vs compact");
        assert_eq!(d.2, c.2, "depth counts: dense vs compact");
        for i in 0..n {
            assert_eq!(d.1.get(i), c.1.get(i), "has_same[{i}]");
        }
        d
    }

    use super::*;

    // Chain: vroot(3) → 0 → 1 → 2, shallow = [10, 20, 30]
    // idom = [3, 0, 1, 3]  (idom[3]=3 means vroot self-loop)
    #[test]
    fn chain_retained() {
        let n = 3;
        let idom = vec![3u32, 0, 1, 3];
        let shallow = vec![10u32, 20, 30];
        let class_idx = vec![0u32, 0, 0];
        let class_obj_class_idx = std::collections::HashMap::<u32, u32>::new();
        let (retained, _has_same, _depth) = {
            let (co, ct) = build_dom_children_csr(n, &idom);
            cr(
                n,
                &shallow,
                &class_idx,
                1,
                &class_obj_class_idx,
                u32::MAX,
                &co,
                &ct,
            )
        };
        assert_eq!(retained[0], 60, "0 retains all 3");
        assert_eq!(retained[1], 50, "1 retains 1+2");
        assert_eq!(retained[2], 30, "2 retains itself");
    }

    // Diamond: vroot(4) → 0, 0 → {1, 2}, 1 → 3, 2 → 3; idom[3] = 0
    #[test]
    fn diamond_retained() {
        let n = 4;
        let idom = vec![4u32, 0, 0, 0, 4]; // idom[4]=4 vroot self-loop
        let shallow = vec![1u32, 2, 3, 4];
        let class_idx = vec![0u32, 0, 0, 0];
        let class_obj_class_idx = std::collections::HashMap::<u32, u32>::new();
        let (retained, _, _) = {
            let (co, ct) = build_dom_children_csr(n, &idom);
            cr(
                n,
                &shallow,
                &class_idx,
                1,
                &class_obj_class_idx,
                u32::MAX,
                &co,
                &ct,
            )
        };
        // 3 propagates to 0, 1 propagates to 0, 2 propagates to 0
        // retained[0] = 1 + 2 + 3 + 4 = 10
        assert_eq!(retained[0], 10);
        assert_eq!(retained[1], 2);
        assert_eq!(retained[2], 3);
        assert_eq!(retained[3], 4);
    }

    // hasSameClassAncestor: chain where node 0 and node 2 have same class
    #[test]
    fn has_same_class_ancestor() {
        let n = 3;
        let idom = vec![3u32, 0, 1, 3];
        let shallow = vec![10u32, 20, 30];
        // class 0: nodes 0 and 2; class 1: node 1
        let class_idx = vec![0u32, 1, 0];
        let class_obj_class_idx = std::collections::HashMap::<u32, u32>::new();
        let (_, has_same, _) = {
            let (co, ct) = build_dom_children_csr(n, &idom);
            cr(
                n,
                &shallow,
                &class_idx,
                2,
                &class_obj_class_idx,
                u32::MAX,
                &co,
                &ct,
            )
        };
        assert!(!has_same.get(0), "node 0 has no class-0 ancestor");
        assert!(!has_same.get(1), "node 1 has no class-1 ancestor");
        assert!(has_same.get(2), "node 2 has class-0 ancestor (node 0)");
    }

    // hasSameClassAncestor: class object is ancestor
    #[test]
    fn has_same_class_ancestor_via_class_obj() {
        // Objects:
        //   0: class object for class 1 (class_idx=0 = java/lang/Class, class_obj_class_idx=1)
        //   1: instance of class 1   (class_idx=1, class_obj_class_idx=MAX)
        //   2: instance of class 0   (class_idx=0, class_obj_class_idx=MAX)
        // Dominator tree: vroot(3) → 0 → 1 → 2
        let n = 3;
        let idom = vec![3u32, 0, 1, 3];
        let shallow = vec![10u32, 20, 30];
        let class_idx = vec![0u32, 1u32, 0u32];
        let mut class_obj_class_idx = std::collections::HashMap::<u32, u32>::new();
        class_obj_class_idx.insert(0u32, 1u32);
        let (_, has_same, _) = {
            let (co, ct) = build_dom_children_csr(n, &idom);
            cr(
                n,
                &shallow,
                &class_idx,
                2,
                &class_obj_class_idx,
                0u32,
                &co,
                &ct,
            )
        };
        assert!(
            !has_same.get(0),
            "node 0 has no ancestor of class 0 (nor class-obj for any class)"
        );
        // node 1 has class 1; its ancestor node 0 is the class-object FOR class 1
        assert!(
            has_same.get(1),
            "node 1 has class-object-for-class-1 as ancestor"
        );
        // node 2 has class 0; its ancestor node 0 also has class 0 → same class ancestor
        assert!(has_same.get(2), "node 2 has class-0 ancestor (node 0)");
    }
}
