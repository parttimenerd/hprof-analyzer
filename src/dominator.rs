//! SEMI-NCA dominator-tree algorithm (Georgiadis & Tarjan).
//!
//! A single-pass O(m·α(n)) dominator algorithm — no fixed-point iteration.
//! This replaces the Cooper-Harvey-Kennedy iterative approach, which needs
//! O(chain-length) iterations on heap graphs with long dominator chains
//! (each backward-propagating fix advances only one node per pass).
//!
//! # Algorithm
//! Works in DFS **pre-order** index space (`vertex[i]` = node at pre-order `i`,
//! `dfn[v]` = pre-order number of node `v`; virtual root = pre-order 0).
//!
//! 1. Compute semidominators `semi[w]` for every vertex `w` (reverse pre-order),
//!    using an eval/link union-find with path compression over predecessors.
//! 2. Compute immediate dominators via nearest-common-ancestor in the
//!    semidominator forest (forward pre-order).
//!
//! # Indexing convention
//! Objects are 0..n-1; the virtual root is index `n`.
//! Returns `idom: Vec<u32>` of length `n+1`.
//! `idom[n] = n` (virtual root dominates itself).
//! `idom[v] = n` when the virtual root is the immediate dominator of `v`.
//! Unreachable nodes retain `UNDEFINED`.

use crate::{rpo_dfs::RpoResult, vbyte};

const UNDEFINED: u32 = u32::MAX;

/// Read access to `parent_pre` / `vertex` during phase 1: the dense arrays, or
/// block-compressed copies read through descending cursors.
enum PreOrderArrays<'a> {
    Dense {
        parent: &'a [u32],
        vertex: &'a [u32],
    },
    Blocked {
        parent: crate::blockvec::BlockCursor<'a>,
        vertex: crate::blockvec::BlockCursor<'a>,
    },
}

impl PreOrderArrays<'_> {
    #[inline]
    fn parent(&mut self, i: usize) -> u32 {
        match self {
            PreOrderArrays::Dense { parent, .. } => parent[i],
            PreOrderArrays::Blocked { parent, .. } => parent.get(i),
        }
    }
    #[inline]
    fn vertex(&mut self, i: usize) -> u32 {
        match self {
            PreOrderArrays::Dense { vertex, .. } => vertex[i],
            PreOrderArrays::Blocked { vertex, .. } => vertex.get(i),
        }
    }
}

/// Compute immediate dominators for all reachable nodes using SEMI-NCA.
pub fn compute_dominators(
    n: usize,
    rpo: RpoResult,
    gc_root_indices: &[u32],
    inb_block_off: &[u64], // blocked byte offsets: one per INB_BLOCK nodes + sentinel
    inb_data: &[u8],
) -> std::io::Result<Vec<u32>> {
    if n > u32::MAX as usize - 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "heap too large for dominator tree: {n} objects exceeds u32 limit ({})",
                u32::MAX as usize - 1
            ),
        ));
    }
    let vroot = n as u32;

    // Number of reachable vertices (including virtual root at pre-order 0).
    // Read from parent_pre (lockstep with vertex); vertex must have been
    // rebuilt by the caller via rpo_dfs::rebuild_vertex before this call.
    let count = rpo.parent_pre.len();
    debug_assert_eq!(
        rpo.vertex.len(),
        count,
        "vertex must be rebuilt (rebuild_vertex) before compute_dominators"
    );

    // ── Work arrays in pre-order index space (0..count) ──────────────────
    // parent info is read directly from rpo.parent_pre (no local copy)
    // semi[i]    = pre-order number of semidominator of vertex[i]
    // ancestor/label = union-find with path compression (dead after Phase 1)
    // idom_pre[i]= pre-order number of immediate dominator of vertex[i]; not
    //              allocated separately — reuses the `ancestor` buffer after
    //              Phase 1 (see rebind below), saving one count-length u32 array.
    // Phase 1 reads parent_pre[i] and vertex[i] (and vertex[i - PREFETCH_DIST])
    // in DESCENDING i only, so both are held block-compressed through it and
    // decoded a block at a time: they are 2 × count × 4 bytes (~4 GB at 514M
    // objects) that would otherwise sit next to semi/ancestor/label — the
    // dominator window was the binding RSS peak of basic analysis on the 34 GB
    // reference dump. They are restored dense once label (then semi) is freed.
    // The HPROF_DBG_* diagnostics read them at random: keep them dense then.
    let debug_random_access = std::env::var_os("HPROF_DBG_GRAPH").is_some()
        || std::env::var_os("HPROF_DBG_EXACT_OFF").is_some();
    let mut rpo = rpo;
    let blocked: Option<(crate::blockvec::BlockU32, crate::blockvec::BlockU32)> =
        // HPROF_DOM_BLOCKED=1 forces the blocked path on small dumps (tests).
        if debug_random_access
            || (count < (1 << 20) && std::env::var_os("HPROF_DOM_BLOCKED").is_none())
        {
            None
        } else {
            let pp = crate::blockvec::BlockU32::from_slice(&rpo.parent_pre)?;
            crate::trace::drop_vec(std::mem::take(&mut rpo.parent_pre));
            let vx = crate::blockvec::BlockU32::from_slice(&rpo.vertex)?;
            crate::trace::drop_vec(std::mem::take(&mut rpo.vertex));
            crate::trace::trim();
            crate::trace::probe("dominator: after block-compressing parent_pre+vertex");
            Some((pp, vx))
        };

    let mut semi = vec![0u32; count];
    let mut ancestor = vec![UNDEFINED; count]; // u32::MAX = no ancestor (unlinked); 0 is a real link to vroot
    let mut label = vec![0u32; count];
    crate::trace::probe("dominator: after semi/ancestor/label alloc");

    // Initialize: semi[i] = i, label[i] = i, parent[i] = parent_pre[i]
    for i in 0..count {
        semi[i] = i as u32;
        label[i] = i as u32;
        ancestor[i] = UNDEFINED;
    }
    crate::trace::probe("dominator: after init loop (semi/ancestor/label resident)");

    // ── Diagnostic (HPROF_DBG_GRAPH=1): DFS spanning-tree sanity.
    // In a DFS pre-order a node's parent always has a strictly smaller
    // pre-order number, so parent_pre[i] >= i would mean the numbering is
    // broken. parent_pre[i] == 0 means the node is a direct child of the
    // virtual root in the DFS tree (should be ~= the GC-root count).
    if std::env::var_os("HPROF_DBG_GRAPH").is_some() {
        let mut bad = 0u64;
        let mut at_vroot = 0u64;
        for i in 1..count {
            let p = rpo.parent_pre[i];
            if p as usize >= i {
                bad += 1;
            }
            if p == 0 {
                at_vroot += 1;
            }
        }
        eprintln!(
            "[dbg] rpo tree: count={} parent_pre>=self={} parent_pre==vroot={} ({:.2}%)",
            count,
            bad,
            at_vroot,
            at_vroot as f64 * 100.0 / count as f64
        );
    }

    // vr_adjacent: which nodes have an implicit virtual-root predecessor (GC roots).
    // For these, the virtual root is always a predecessor in the eval step.
    let mut vr_adjacent = crate::bitset::Bitset::with_len(n + 1);
    for &r in gc_root_indices {
        vr_adjacent.set(r as usize);
    }

    // ── Phase 1 with a three-tier recovery ladder ─────────────────
    // The blocked CSR decode is the sole source of predecessor lists here. If a
    // framing desync ever slips past the u32-offset fix (e.g. transient memory
    // corruption, or a latent logic bug on some future dump), a garbage
    // `pred_pre >= count` would index the work arrays out of bounds and panic.
    // Instead we bounds-check the decode and recover:
    //   Tier 0 (normal): blocked decode — fast, seeks to the block start and
    //                     scan-skips preceding nodes.
    //   Tier 1: re-run Phase 1 with the same blocked decode. Recovers transient
    //           (non-deterministic) corruption at no memory cost.
    //   Tier 2: rebuild an exact per-node offset index by a single sequential
    //           scan of inb_data (independent of inb_block_off), then re-run
    //           Phase 1 with O(1) lookups. Recovers a systematic block-offset
    //           desync. Costs one (count+1)*8-byte index during the retry only.
    //   Exhausted: return an io::Error so the caller exits cleanly with a clear
    //              message rather than emitting a silently-wrong dominator tree.
    let mut recovered_index: Option<Vec<u64>> = None;
    // Diagnostic (HPROF_DBG_EXACT_OFF=1): force the Tier-2 exact per-node offset
    // index so the blocked seek/skip framing is bypassed entirely. Lets us A/B
    // "blocked decode is wrong" against "the algorithm is wrong". No behaviour
    // change when the variable is unset.
    if std::env::var_os("HPROF_DBG_EXACT_OFF").is_some() {
        eprintln!("[dominator] forcing exact per-node offset index (HPROF_DBG_EXACT_OFF)");
        recovered_index = Some(build_exact_offsets(n, inb_data)?);
    }
    let mut attempt = 0u32;
    loop {
        // Reset the union-find work arrays for this attempt.
        for i in 0..count {
            semi[i] = i as u32;
            label[i] = i as u32;
            ancestor[i] = UNDEFINED;
        }
        let mut pre = match &blocked {
            Some((pp, vx)) => PreOrderArrays::Blocked {
                parent: pp.cursor(),
                vertex: vx.cursor(),
            },
            None => PreOrderArrays::Dense {
                parent: &rpo.parent_pre,
                vertex: &rpo.vertex,
            },
        };
        let res = phase1(
            count,
            &mut pre,
            &vr_adjacent,
            inb_block_off,
            inb_data,
            recovered_index.as_deref(),
            &mut semi,
            &mut ancestor,
            &mut label,
        );
        match res {
            Ok(()) => {
                // Diagnostic (HPROF_DBG_GRAPH=1): how many nodes already got the
                // virtual root as semidominator in Phase 1. If this is huge, the
                // semidominator pass is where the tree collapses; if it is small
                // while idom==vroot is huge, the NCA pass is at fault.
                if std::env::var_os("HPROF_DBG_GRAPH").is_some() {
                    let zero = semi.iter().filter(|&&s| s == 0).count();
                    // LT invariant: semi[w] <= preorder(parent[w]) must always hold.
                    let bad = (1..count)
                        .filter(|&i| (semi[i] as usize) > (rpo.parent_pre[i] as usize))
                        .count();
                    // For sampled violators of semi<=parent_pre, decode the node's
                    // predecessor list and check whether the DFS parent edge is in it.
                    // If it is missing, the DFS tree (built from the forward CSR) and
                    // the predecessor lists (built by a separate inbound rescan)
                    // disagree about where the edges are attached.
                    let mut viol_sampled = 0u64;
                    let mut missing_parent_edge = 0u64;
                    let mut zero_preds = 0u64;
                    let vstep = (count / 20_000).max(1);
                    for vi in (1..count).step_by(vstep) {
                        if (semi[vi] as usize) <= (rpo.parent_pre[vi] as usize) {
                            continue;
                        }
                        viol_sampled += 1;
                        let w_node = rpo.vertex[vi] as usize;
                        let block = w_node / crate::pass2::INB_BLOCK;
                        if block >= inb_block_off.len() {
                            continue;
                        }
                        let mut p = inb_block_off[block] as usize;
                        let mut ok = true;
                        for _ in (block * crate::pass2::INB_BLOCK)..w_node {
                            if p < inb_data.len() && inb_data[p] == 0 {
                                p += 1;
                                continue;
                            }
                            match decode_checked(inb_data, p) {
                                Some((cnt, c0)) => {
                                    p += c0;
                                    match skip_vbytes(inb_data, p, cnt) {
                                        Some(np) => p = np,
                                        None => {
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                None => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if !ok {
                            continue;
                        }
                        let (cnt_w, c0) = match decode_checked(inb_data, p) {
                            Some(x) => x,
                            None => continue,
                        };
                        p += c0;
                        if cnt_w == 0 {
                            zero_preds += 1;
                            continue;
                        }
                        let want = rpo.parent_pre[vi];
                        let mut prev = 0u32;
                        let mut found = false;
                        for _ in 0..cnt_w {
                            match decode_checked(inb_data, p) {
                                Some((d, c)) => {
                                    p += c;
                                    let pv = prev.wrapping_add(d);
                                    prev = pv;
                                    if pv == want {
                                        found = true;
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                        if !found {
                            missing_parent_edge += 1;
                        }
                    }
                    eprintln!(
                        "[dbg] parent-edge: violators_sampled={} missing_dfs_parent_edge={} zero_preds={}",
                        viol_sampled, missing_parent_edge, zero_preds
                    );
                    eprintln!(
                        "[dbg] phase1 done: count={} semi==vroot={} ({:.2}%)  semi>parent_pre={} ({:.3}%)",
                        count,
                        zero,
                        zero as f64 * 100.0 / count as f64,
                        bad,
                        bad as f64 * 100.0 / count as f64
                    );
                }

                break;
            }
            Err(desync) => {
                attempt += 1;
                if attempt == 1 {
                    eprintln!(
                        "[dominator] inbound CSR decode desync at pre-order {} ({}); \
                         retrying (tier 1)",
                        desync.at, desync.why
                    );
                    // Tier 1: retry the blocked decode as-is (handles transient
                    // corruption). recovered_index stays None.
                    continue;
                } else if attempt == 2 {
                    eprintln!(
                        "[dominator] desync persisted at pre-order {} ({}); rebuilding \
                         exact offset index and retrying (tier 2)",
                        desync.at, desync.why
                    );
                    // Tier 2: sequential scan builds an exact per-node byte
                    // offset for every reachable node, bypassing inb_block_off.
                    recovered_index = Some(build_exact_offsets(n, inb_data)?);
                    continue;
                } else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "inbound CSR decode desync at pre-order {} ({}); recovery \
                             exhausted, cannot compute a valid dominator tree",
                            desync.at, desync.why
                        ),
                    ));
                }
            }
        }
    }
    drop(recovered_index);

    // ── Production guard: the Lengauer-Tarjan invariant ──────────────────────
    // A node's DFS parent is always one of its predecessors (the DFS tree is
    // built from the graph's own out-edges) and `semi[w]` is the minimum over
    // predecessors, so `semi[w] <= preorder(parent[w])` is a theorem, not a
    // heuristic — it needs no external oracle to check. A violation PROVES the
    // predecessor lists and the DFS tree disagree about where the edges are
    // attached, hence that any dominator tree built from them is wrong. That is
    // the silent-wrong-answer failure mode the recovery ladder above exists to
    // prevent — and note the ladder cannot catch it, because it only fires on a
    // decode that runs out of bounds, while this disagreement stays in bounds.
    // So check it here and fail loudly rather than emit the tree. One O(count)
    // integer scan, no allocation; never fires for a consistent graph.
    //
    // Runs after the loop (i.e. after the HPROF_DBG_GRAPH=1 diagnostic block, so
    // a debug run still gets its full violator breakdown before failing).
    // label is dead after phase 1: free it, then restore parent_pre dense
    // (same size) for the invariant check and phase 2.
    let label = label;
    crate::trace::drop_vec(label);
    if let Some((pp, _)) = &blocked {
        rpo.parent_pre = pp.to_vec()?;
    }
    let semi_bad_count = (1..count)
        .filter(|&i| (semi[i] as usize) > (rpo.parent_pre[i] as usize))
        .count();
    if semi_bad_count > 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "dominator: the Lengauer-Tarjan invariant semi[w] <= preorder(parent[w]) \
                 is violated by {} of {} reachable nodes ({:.3}%). The predecessor lists \
                 disagree with the DFS tree, so the dominator tree — and every retained \
                 size derived from it — would be wrong. This means the inbound CSR was \
                 not built from the same edge set as the graph; compare the transpose \
                 path against the rescan path (HPROF_FORCE_RESCAN_INBOUND=1 reproduces \
                 inbound-path divergence on a small dump).",
                semi_bad_count,
                count,
                semi_bad_count as f64 * 100.0 / count as f64
            ),
        ));
    }

    // Phase 1 done: `ancestor` and `label` are dead. Reuse `ancestor`'s
    // buffer as `idom_pre` (no new allocation) and free `label`.
    let mut idom_pre = ancestor;

    // ── Phase 2: compute immediate dominators (forward pre-order) ────────
    // SEMI-NCA: idom[w] = nearest ancestor of parent[w] on the DFS path
    // whose pre-order <= semi[w].
    idom_pre[0] = 0;
    for i in 1..count {
        let mut d = rpo.parent_pre[i];
        while d > semi[i] {
            d = idom_pre[d as usize];
        }
        idom_pre[i] = d;
    }

    // `semi` is dead after the SEMI-NCA loop above (its last read is the
    // `d > semi[i]` guard). Free it before allocating `idom` so the ~2GB
    // (count*4 @514M) region can back the new (n+1)*4 `idom` array in place,
    // rather than adding a fresh 2GB on top of the dominator-window peak.
    crate::trace::drop_vec(semi);
    if let Some((_, vx)) = blocked {
        // parent_pre is only read again by the HPROF_DBG_GRAPH check, which
        // never takes this blocked path.
        crate::trace::drop_vec(std::mem::take(&mut rpo.parent_pre));
        rpo.vertex = vx.to_vec()?;
    }
    crate::trace::probe("dominator: after drop(semi), before idom alloc");

    // ── Translate pre-order idom back to node-index space ────────────────
    let mut idom = vec![UNDEFINED; n + 1];
    crate::trace::probe("dominator: after idom alloc");
    idom[n] = vroot; // virtual root dominates itself
    for i in 1..count {
        let node = rpo.vertex[i] as usize;
        let dom_pre = idom_pre[i];
        let dom_node = rpo.vertex[dom_pre as usize];
        // If the dominator is the virtual root (pre-order 0), store vroot (= n)
        idom[node] = if dom_pre == 0 { vroot } else { dom_node };
    }

    // ── Diagnostic (HPROF_DBG_GRAPH=1): provable-invariant checks.
    // These need no external oracle: violating either means the tree is wrong.
    if std::env::var_os("HPROF_DBG_GRAPH").is_some() {
        // Dominator-definition invariant: idom[w] must be an ancestor of w in the
        // DFS tree. Walk up parent_pre from w and look for idom[w].
        let mut idom_not_ancestor = 0u64;
        let mut checked = 0u64;
        // Sample: the full check is O(n * depth).
        let step = (count / 200_000).max(1);
        for i in (1..count).step_by(step) {
            checked += 1;
            let want = idom_pre[i];
            let mut d = i as u32;
            let mut hops = 0u32;
            let mut found = want == 0; // pre-order 0 == virtual root, always an ancestor
            while !found && d != 0 && hops < 1_000_000 {
                d = rpo.parent_pre[d as usize];
                hops += 1;
                if d == want {
                    found = true;
                }
            }
            if !found {
                idom_not_ancestor += 1;
            }
        }
        eprintln!(
            "[dbg] invariants: semi>parent_pre={} ({:.3}%)  sampled={} idom_not_dfs_ancestor={}",
            semi_bad_count,
            semi_bad_count as f64 * 100.0 / count as f64,
            checked,
            idom_not_ancestor
        );
    }
    Ok(idom)
}

/// A decode desync detected during Phase 1: `pos` walked past the end of
/// `inb_data`, or a decoded predecessor pre-order was >= count (out of range).
struct DesyncErr {
    at: usize, // pre-order index i being processed when the desync was seen
    why: &'static str,
}

/// Bounds-checked vbyte decode: returns Err if the value would read past the
/// end of `buf`. Used only inside Phase 1 recovery-aware decode.
#[inline]
fn decode_checked(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
    if pos >= buf.len() {
        return None;
    }
    let (v, c) = vbyte::decode_one(&buf[pos..]);
    // decode_one returns consumed == buf.len()-pos with the high bit still set
    // when it ran off the end without a terminator; detect that.
    if pos + c > buf.len() {
        return None;
    }
    Some((v, c))
}

/// Run Phase 1 (semidominator computation) over the reverse pre-order.
/// Decodes each node's predecessor list from the blocked CSR (or, when
/// `exact_offsets` is Some, from an exact per-node byte-offset table that
/// bypasses `inb_block_off`). Returns Err(DesyncErr) on any decode
/// inconsistency instead of panicking, so the caller can recover.
#[allow(clippy::too_many_arguments)]
fn phase1(
    count: usize,
    pre: &mut PreOrderArrays<'_>,
    vr_adjacent: &crate::bitset::Bitset,
    inb_block_off: &[u64],
    inb_data: &[u8],
    exact_offsets: Option<&[u64]>,
    semi: &mut [u32],
    ancestor: &mut [u32],
    label: &mut [u32],
) -> Result<(), DesyncErr> {
    let cnt_u32 = count as u32;
    // Reused scratch buffer for path compression in eval/compress.
    // Avoids a per-call Vec allocation in the hot loop (514M+ iterations on large dumps).
    let mut chain: Vec<u32> = Vec::new();
    // Software prefetch distance: issue a prefetch for inb_data PREFETCH_DIST iterations
    // ahead.  Phase 1 is memory-latency bound (~100 ns/cache miss at 2 GB inb_data);
    // prefetching the next node's block start hides most of that latency.
    // 32 iterations × ~10 cycles/iter @ 3 GHz ≈ 107 ns — tuned to match DRAM latency.
    // Gated on x86_64 only; other targets compile away the intrinsic call silently.
    #[cfg(target_arch = "x86_64")]
    const PREFETCH_DIST: usize = 32;
    for i in (1..count).rev() {
        // Issue a prefetch for the inb_data block that will be needed PREFETCH_DIST
        // iterations from now (i.e. for pre-order i - PREFETCH_DIST).
        #[cfg(target_arch = "x86_64")]
        if i > PREFETCH_DIST && exact_offsets.is_none() {
            let future_i = i - PREFETCH_DIST;
            let future_node = pre.vertex(future_i) as usize;
            let future_block = future_node / crate::pass2::INB_BLOCK;
            if future_block < inb_block_off.len() {
                let future_pos = inb_block_off[future_block] as usize;
                if future_pos < inb_data.len() {
                    unsafe {
                        std::arch::x86_64::_mm_prefetch(
                            inb_data.as_ptr().add(future_pos) as *const i8,
                            std::arch::x86_64::_MM_HINT_T0,
                        );
                    }
                }
            }
        }
        let w_node = pre.vertex(i) as usize;

        // Implicit virtual-root predecessor for GC roots
        if vr_adjacent.get(w_node) {
            let u = eval(0, ancestor, label, semi, &mut chain);
            if semi[u as usize] < semi[i] {
                semi[i] = semi[u as usize];
            }
        }

        // Seek to w's slice. Either directly (exact per-node offsets) or by
        // seeking to the block start and scan-skipping preceding nodes.
        let mut pos = if let Some(off) = exact_offsets {
            off[w_node] as usize
        } else {
            let block = w_node / crate::pass2::INB_BLOCK;
            let mut p = inb_block_off[block] as usize;
            for _ in (block * crate::pass2::INB_BLOCK)..w_node {
                // Fast-path: most nodes have 0 predecessors (single 0x00 byte).
                if p < inb_data.len() && inb_data[p] == 0 {
                    p += 1;
                    continue;
                }
                let (cnt, c0) = decode_checked(inb_data, p).ok_or(DesyncErr {
                    at: i,
                    why: "skip count ran off end",
                })?;
                p += c0;
                // Skip cnt vbyte-encoded delta values without decoding them.
                p = skip_vbytes(inb_data, p, cnt).ok_or(DesyncErr {
                    at: i,
                    why: "skip delta ran off end",
                })?;
            }
            p
        };

        let (cnt_w, c0) = decode_checked(inb_data, pos).ok_or(DesyncErr {
            at: i,
            why: "count ran off end",
        })?;
        pos += c0;
        let mut prev: u32 = 0;
        for _ in 0..cnt_w {
            let (delta, consumed) = decode_checked(inb_data, pos).ok_or(DesyncErr {
                at: i,
                why: "delta ran off end",
            })?;
            pos += consumed;
            let pv = match prev.checked_add(delta) {
                Some(v) => v,
                None => {
                    return Err(DesyncErr {
                        at: i,
                        why: "predecessor delta overflow",
                    });
                }
            };
            prev = pv;
            // Guard: a valid predecessor pre-order is < count.
            if pv >= cnt_u32 {
                return Err(DesyncErr {
                    at: i,
                    why: "predecessor pre-order out of range",
                });
            }
            let u = eval(pv, ancestor, label, semi, &mut chain);
            if semi[u as usize] < semi[i] {
                semi[i] = semi[u as usize];
            }
        }

        link(i as u32, pre.parent(i), ancestor);
    }
    Ok(())
}

/// Tier-2 recovery: rebuild an exact per-node byte-offset index by a single
/// sequential scan of `inb_data`, using only the self-delimiting count-prefix
/// framing (independent of the possibly-corrupt `inb_block_off`). Returns a
/// Vec of length n+1: offsets[node] = byte offset of that node's slice, with a
/// trailing sentinel. Costs (n+1)*8 bytes for the duration of the retry only.
fn build_exact_offsets(n: usize, inb_data: &[u8]) -> std::io::Result<Vec<u64>> {
    let mut offsets = Vec::with_capacity(n + 1);
    let mut pos = 0usize;
    for node in 0..n {
        offsets.push(pos as u64);
        let (cnt, c0) = decode_checked(inb_data, pos).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("CSR rebuild: count ran off end at node {node}"),
            )
        })?;
        pos += c0;
        for _ in 0..cnt {
            let (_, c1) = decode_checked(inb_data, pos).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("CSR rebuild: delta ran off end at node {node}"),
                )
            })?;
            pos += c1;
        }
    }
    offsets.push(pos as u64); // trailing sentinel = total bytes consumed
    if pos != inb_data.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "CSR rebuild consumed {} of {} bytes; framing is corrupt",
                pos,
                inb_data.len()
            ),
        ));
    }
    Ok(offsets)
}

/// Advance `pos` past `count` vbyte-encoded values in `data` without decoding them.
/// Returns the new position, or None on out-of-bounds.
#[inline]
fn skip_vbytes(data: &[u8], mut pos: usize, count: u32) -> Option<usize> {
    for _ in 0..count {
        if pos >= data.len() {
            return None;
        }
        while data[pos] & 0x80 != 0 {
            pos += 1;
            if pos >= data.len() {
                return None;
            }
        }
        pos += 1;
    }
    Some(pos)
}

/// eval(v): find the vertex on the path v..root (in the union-find forest)
/// with the minimum semi value, applying path compression.
/// Returns the label (pre-order index) of that minimum-semi vertex.
fn eval(
    v: u32,
    ancestor: &mut [u32],
    label: &mut [u32],
    semi: &[u32],
    chain: &mut Vec<u32>,
) -> u32 {
    if ancestor[v as usize] == UNDEFINED {
        return label[v as usize];
    }
    compress(v, ancestor, label, semi, chain);
    label[v as usize]
}

/// Iterative path compression: collect the path to the root, then update
/// labels/ancestors from the top down.  No recursion (heaps have millions of nodes).
/// `chain` is a reused scratch buffer to avoid repeated allocations.
fn compress(v: u32, ancestor: &mut [u32], label: &mut [u32], semi: &[u32], chain: &mut Vec<u32>) {
    // Collect chain v → ancestor[v] → ... while ancestor != UNDEFINED
    chain.clear();
    let mut x = v;
    while ancestor[x as usize] != UNDEFINED && ancestor[ancestor[x as usize] as usize] != UNDEFINED
    {
        chain.push(x);
        x = ancestor[x as usize];
    }
    // Now ancestor[ancestor[x]] == UNDEFINED, i.e. ancestor[x] is a forest root.
    // Process the chain from the one closest to root downward.
    // For each node in reverse: update label to the min-semi of itself vs its ancestor's label.
    for &node in chain.iter().rev() {
        let anc = ancestor[node as usize];
        if semi[label[anc as usize] as usize] < semi[label[node as usize] as usize] {
            label[node as usize] = label[anc as usize];
        }
        ancestor[node as usize] = ancestor[anc as usize];
    }
}

/// link(w, parent): attach w to parent in the union-find forest.
fn link(w: u32, parent: u32, ancestor: &mut [u32]) {
    ancestor[w as usize] = parent;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunkvec::ChunkU32;
    use crate::rpo_dfs::{rebuild_vertex, rpo_dfs};

    fn make_fwd_tgt(v: Vec<u32>) -> ChunkU32 {
        ChunkU32::from_vec(v)
    }

    // Build inbound CSR in the production BLOCKED format: predecessors in
    // PRE-ORDER space (node -> dfn, drop unreachable, sort+dedup), each node's
    // slice count-prefixed, one sampled byte-offset per INB_BLOCK nodes + a
    // trailing sentinel. Returns (inb_block_off, inb_data).
    fn build_inb(n: usize, preds: &[Vec<u32>], dfn: &[u32]) -> (Vec<u64>, Vec<u8>) {
        use crate::pass2::INB_BLOCK;
        let mut block_off = Vec::with_capacity(n / INB_BLOCK + 2);
        let mut data = Vec::new();
        for i in 0..n {
            let mut pre: Vec<u32> = preds
                .get(i)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|node| dfn[node as usize])
                .filter(|&p| p != u32::MAX)
                .collect();
            pre.sort_unstable();
            pre.dedup();
            if i % INB_BLOCK == 0 {
                block_off.push(data.len() as u64);
            }
            vbyte::encode(pre.len() as u32, &mut data);
            let mut prev = 0u32;
            for &v in &pre {
                vbyte::encode(v - prev, &mut data);
                prev = v;
            }
        }
        block_off.push(data.len() as u64);
        (block_off, data)
    }

    #[test]
    fn diamond_idom() {
        // vroot→0, 0→{1,2}, 1→3, 2→3
        let fwd_off = vec![0u32, 2, 3, 4, 4];
        let fwd_tgt = make_fwd_tgt(vec![1u32, 2, 3, 3]);
        let roots = vec![0u32];
        let mut rpo = rpo_dfs(4, &roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        // inbound: node1←[0], node2←[0], node3←[1,2]
        let preds = vec![vec![], vec![0u32], vec![0u32], vec![1u32, 2u32]];
        let (inb_offsets, inb_data) = build_inb(4, &preds, &rpo.dfn);
        let idom = compute_dominators(4, rpo, &roots, &inb_offsets, &inb_data).unwrap();
        assert_eq!(idom[0], 4, "idom[0]=vroot");
        assert_eq!(idom[1], 0, "idom[1]=0");
        assert_eq!(idom[2], 0, "idom[2]=0");
        assert_eq!(idom[3], 0, "idom[3]=0 (both paths through 0)");
    }

    #[test]
    fn chain_idom() {
        // vroot→0→1→2
        let fwd_off = vec![0u32, 1, 2, 2];
        let fwd_tgt = make_fwd_tgt(vec![1u32, 2u32]);
        let roots = vec![0u32];
        let mut rpo = rpo_dfs(3, &roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        let preds = vec![vec![], vec![0u32], vec![1u32]];
        let (inb_offsets, inb_data) = build_inb(3, &preds, &rpo.dfn);
        let idom = compute_dominators(3, rpo, &roots, &inb_offsets, &inb_data).unwrap();
        assert_eq!(idom[0], 3, "idom[0]=vroot");
        assert_eq!(idom[1], 0);
        assert_eq!(idom[2], 1);
    }

    /// Regression for the silent-wrong-tree failure mode: the inbound CSR must be
    /// the exact transpose of the forward CSR the DFS ran on. Building the two
    /// *inconsistently* — node 1's predecessor omitted even though the forward
    /// graph has the edge 0 -> 1 — used to produce a plausible but wrong tree
    /// with no error and no warning. The production invariant guard
    /// (`semi[w] <= preorder(parent[w])`) must refuse it instead.
    #[test]
    fn inconsistent_inbound_vs_forward_is_rejected() {
        let fwd_off = vec![0u32, 1, 2, 2];
        let fwd_tgt = make_fwd_tgt(vec![1u32, 2u32]);
        let roots = vec![0u32];

        let run = |preds: Vec<Vec<u32>>| {
            let mut rpo = rpo_dfs(3, &roots, &fwd_off, &fwd_tgt);
            rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
            let (o, d) = build_inb(3, &preds, &rpo.dfn);
            compute_dominators(3, rpo, &roots, &o, &d)
        };

        // Consistent: node 1's predecessor is 0; node 2's is 1.
        let consistent = run(vec![vec![], vec![0u32], vec![1u32]]).expect("consistent pair");
        assert_eq!(consistent[1], 0, "consistent: 1 dominated by 0");

        // Inconsistent: node 1's predecessor is missing although fwd has 0 -> 1,
        // so node 1's decoded predecessor list is empty even though its DFS
        // parent is node 0. semi[1] therefore stays 1, above preorder(parent[1]).
        let err = run(vec![vec![], vec![], vec![1u32]])
            .expect_err("inconsistent inbound must be rejected, not silently used");
        let msg = err.to_string();
        assert!(
            msg.contains("Lengauer-Tarjan invariant"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn two_roots_no_shared_path() {
        // vroot→{0,1}
        let fwd_off = vec![0u32, 0, 0];
        let fwd_tgt = make_fwd_tgt(vec![]);
        let roots = vec![0u32, 1u32];
        let mut rpo = rpo_dfs(2, &roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        let preds = vec![vec![], vec![]];
        let (inb_offsets, inb_data) = build_inb(2, &preds, &rpo.dfn);
        let idom = compute_dominators(2, rpo, &roots, &inb_offsets, &inb_data).unwrap();
        let vroot = 2u32;
        assert_eq!(idom[0], vroot);
        assert_eq!(idom[1], vroot);
    }

    #[test]
    fn reconvergent_diamond_with_bypass() {
        // vroot→0, 0→{1,2}, 1→2, 2→3, 1→3
        // node 3 reachable from both 1 and 2; node 2 reachable from 0 and 1.
        // idom[2]=0 (0→2 direct and 0→1→2), idom[3]=0 (0→1→3 and 0→..→2→3)
        let fwd_off = vec![0u32, 2, 4, 5, 5];
        let fwd_tgt = make_fwd_tgt(vec![1u32, 2, 2, 3, 3]);
        let roots = vec![0u32];
        let mut rpo = rpo_dfs(4, &roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        // inbound: 1←[0], 2←[0,1], 3←[1,2]
        let preds = vec![vec![], vec![0u32], vec![0u32, 1u32], vec![1u32, 2u32]];
        let (inb_offsets, inb_data) = build_inb(4, &preds, &rpo.dfn);
        let idom = compute_dominators(4, rpo, &roots, &inb_offsets, &inb_data).unwrap();
        assert_eq!(idom[0], 4);
        assert_eq!(idom[1], 0);
        assert_eq!(idom[2], 0, "2 dominated by 0 (direct edge bypasses 1)");
        assert_eq!(idom[3], 0, "3 dominated by 0 (paths via 1 and via 2)");
    }

    // A chain long enough to span several INB_BLOCK blocks. Corrupting a
    // non-zero block offset forces a decode desync that the recovery ladder
    // must catch and repair (tier 2 rebuild), still producing the correct
    // dominator tree (in a chain, idom[i] = i-1).
    #[test]
    fn recovers_from_corrupt_block_offset() {
        use crate::pass2::INB_BLOCK;
        let n = INB_BLOCK * 3 + 5; // spans 4 blocks
        // Forward chain vroot->0->1->...->n-1
        let mut fwd_off = vec![0u32; n + 1];
        let mut fwd_tgt_raw = Vec::new();
        for i in 0..n {
            fwd_off[i] = fwd_tgt_raw.len() as u32;
            if i + 1 < n {
                fwd_tgt_raw.push((i + 1) as u32);
            }
        }
        fwd_off[n] = fwd_tgt_raw.len() as u32;
        let fwd_tgt = make_fwd_tgt(fwd_tgt_raw.clone());
        let roots = vec![0u32];
        let mut rpo = rpo_dfs(n, &roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        // inbound: node i (i>=1) has predecessor i-1
        let mut preds = vec![Vec::new(); n];
        for i in 1..n {
            preds[i] = vec![(i - 1) as u32];
        }
        let (good_off, inb_data) = build_inb(n, &preds, &rpo.dfn);

        // Sanity: uncorrupted run is correct.
        let fwd_tgt2 = make_fwd_tgt(fwd_tgt_raw.clone());
        let mut rpo2 = rpo_dfs(n, &roots, &fwd_off, &fwd_tgt2);
        rpo2.vertex = rebuild_vertex(&rpo2.dfn, rpo2.parent_pre.len());
        let idom_good = compute_dominators(n, rpo2, &roots, &good_off, &inb_data).unwrap();
        for i in 1..n {
            assert_eq!(idom_good[i], (i - 1) as u32, "good chain idom[{i}]");
        }

        // Corrupt block offset 1 (a non-zero block start) to a wrong value.
        let mut bad_off = good_off.clone();
        bad_off[1] = bad_off[1].wrapping_add(1); // shift into the middle of a vbyte
        let fwd_tgt3 = make_fwd_tgt(fwd_tgt_raw);
        let mut rpo3 = rpo_dfs(n, &roots, &fwd_off, &fwd_tgt3);
        rpo3.vertex = rebuild_vertex(&rpo3.dfn, rpo3.parent_pre.len());
        let idom_rec = compute_dominators(n, rpo3, &roots, &bad_off, &inb_data).unwrap();
        for i in 1..n {
            assert_eq!(idom_rec[i], (i - 1) as u32, "recovered chain idom[{i}]");
        }
        assert_eq!(idom_rec, idom_good, "recovery reproduces the correct tree");
    }

    // Regression for the union-find sentinel collision: a node S reachable both
    // via a gc-rooted subtree (vroot→A→S) AND an alternate path that reconverges
    // below another gc-root child of vroot (vroot→C→D→S). Both A and C are GC
    // roots, so link(A, vroot=preorder 0) and link(C, 0) set ancestor=0. With the
    // old `0 = unlinked` sentinel, eval() returned early for these and misassigned
    // S's idom to A instead of vroot. With u32::MAX as the unlinked sentinel,
    // "linked to vroot" (ancestor=0) is distinct from "unlinked", so idom(S)=vroot.
    #[test]
    fn reconverge_below_gcroot_child_gets_vroot_idom() {
        // Nodes: A=0, C=1, S=2, D=3.
        // Forward edges: A→S, C→D, D→S. A and C are GC roots (vroot→A, vroot→C).
        let fwd_off = vec![0u32, 1, 2, 2, 3];
        let fwd_tgt = make_fwd_tgt(vec![2u32, 3u32, 2u32]); // A→S, C→D, D→S
        let roots = vec![0u32, 1u32]; // A and C are GC roots
        let mut rpo = rpo_dfs(4, &roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        // inbound: S←[A, D], D←[C]
        let preds = vec![vec![], vec![], vec![0u32, 3u32], vec![1u32]];
        let (inb_offsets, inb_data) = build_inb(4, &preds, &rpo.dfn);
        let idom = compute_dominators(4, rpo, &roots, &inb_offsets, &inb_data).unwrap();
        let vroot = 4u32;
        assert_eq!(idom[0], vroot, "idom(A)=vroot");
        assert_eq!(idom[1], vroot, "idom(C)=vroot");
        assert_eq!(idom[3], 1, "idom(D)=C");
        // S is reachable two independent ways (via A and via D), so its only
        // common dominator is the virtual root.
        assert_eq!(
            idom[2], vroot,
            "idom(S)=vroot (reconverges below two gc roots)"
        );
    }

    // ── Naive reference-dominator oracle (P1 item 8: correctness oracle) ──────
    //
    // A brute-force O(n * (n + m)) reference implementation of dominators,
    // using only the textbook definition ("u dominates v iff every path from
    // the virtual root to v passes through u"), independent of SEMI-NCA's
    // semidominator/union-find machinery. Cross-checking SEMI-NCA against this
    // on small random graphs catches bugs the hand-crafted example tests above
    // might not happen to hit (unusual reconvergence shapes, self-loops, multi-
    // edges, disconnected components, ...) — this testing layer did not exist
    // before. Deliberately kept OUT of the production `compute_dominators` path
    // (it would be O(n^2) on multi-million-node heaps): test-only, small-n.

    /// BFS reachability from the virtual root (`n`) over `adj` (successor
    /// lists, node space `0..n`, virtual root's children given by `roots`),
    /// skipping any traversal through `excluded` (`None` = full graph).
    /// Returns a `bool` vec of length `n` (virtual root itself is not a
    /// "node" in this space and is always implicitly the start).
    fn naive_reachable(
        n: usize,
        roots: &[u32],
        adj: &[Vec<u32>],
        excluded: Option<u32>,
    ) -> Vec<bool> {
        let mut seen = vec![false; n];
        let mut stack: Vec<u32> = Vec::new();
        for &r in roots {
            if (r as usize) < n && Some(r) != excluded && !seen[r as usize] {
                seen[r as usize] = true;
                stack.push(r);
            }
        }
        while let Some(v) = stack.pop() {
            for &w in &adj[v as usize] {
                if (w as usize) < n && Some(w) != excluded && !seen[w as usize] {
                    seen[w as usize] = true;
                    stack.push(w);
                }
            }
        }
        seen
    }

    /// Brute-force idom array (length `n + 1`, vroot = `n`, `UNDEFINED` for
    /// unreachable nodes) via the textbook dominance definition. See module
    /// docs above for the algorithm and complexity.
    fn naive_dominators(n: usize, roots: &[u32], adj: &[Vec<u32>]) -> Vec<u32> {
        let vroot = n as u32;
        let full = naive_reachable(n, roots, adj, None);

        // dom_sets[v] = every node (in 0..n) that dominates v, NOT including v
        // itself and NOT including the virtual root (both handled separately
        // below — v trivially dominates itself, and vroot dominates every
        // reachable node without needing a "removal" check).
        let mut dom_sets: Vec<Vec<u32>> = vec![Vec::new(); n];
        for v in 0..n {
            if !full[v] {
                continue;
            }
            for u in 0..n {
                if u == v || !full[u] {
                    continue;
                }
                let reach_without_u = naive_reachable(n, roots, adj, Some(u as u32));
                if !reach_without_u[v] {
                    dom_sets[v].push(u as u32);
                }
            }
        }

        let mut idom = vec![UNDEFINED; n + 1];
        idom[n] = vroot;
        for v in 0..n {
            if !full[v] {
                continue;
            }
            if dom_sets[v].is_empty() {
                // Only the virtual root dominates v (v is a direct root child
                // with no other dominator) — idom(v) = vroot.
                idom[v] = vroot;
                continue;
            }
            // The proper dominators of v (dom_sets[v] ∪ {vroot}) form a chain
            // under the dominance partial order (a property of the dominator
            // TREE) — idom(v) is the one closest to v, i.e. the one with the
            // LARGEST dominator set of its own (ties are impossible on a
            // correct chain; `max_by_key` picks the first on a genuine tie,
            // which would indicate a malformed/non-chain input graph, not a
            // valid heap-shaped one).
            let best = dom_sets[v]
                .iter()
                .copied()
                .max_by_key(|&u| dom_sets[u as usize].len())
                .expect("non-empty dom_sets[v] checked above");
            idom[v] = best;
        }
        idom
    }

    /// Convert `adj` (successor lists) into the production forward CSR
    /// (`fwd_off`, `fwd_tgt`) format `rpo_dfs`/`compute_dominators` expect.
    fn adj_to_fwd_csr(n: usize, adj: &[Vec<u32>]) -> (Vec<u32>, ChunkU32) {
        let mut fwd_off = vec![0u32; n + 1];
        let mut fwd_tgt_raw = Vec::new();
        for v in 0..n {
            fwd_off[v] = fwd_tgt_raw.len() as u32;
            fwd_tgt_raw.extend_from_slice(&adj[v]);
        }
        fwd_off[n] = fwd_tgt_raw.len() as u32;
        (fwd_off, make_fwd_tgt(fwd_tgt_raw))
    }

    /// Run the production SEMI-NCA pipeline (rpo_dfs -> rebuild_vertex ->
    /// compute_dominators) on `(n, roots, adj)` exactly as `pass2`/`retained`
    /// do, returning the idom array.
    fn run_semi_nca(n: usize, roots: &[u32], adj: &[Vec<u32>]) -> Vec<u32> {
        let (fwd_off, fwd_tgt) = adj_to_fwd_csr(n, adj);
        let mut rpo = rpo_dfs(n, roots, &fwd_off, &fwd_tgt);
        rpo.vertex = rebuild_vertex(&rpo.dfn, rpo.parent_pre.len());
        // Build the inbound CSR as the exact transpose of `adj` (see
        // `build_inb` docs above) — predecessor lists keyed by pre-order.
        let mut preds: Vec<Vec<u32>> = vec![Vec::new(); n];
        for v in 0..n {
            for &w in &adj[v] {
                if (w as usize) < n {
                    preds[w as usize].push(v as u32);
                }
            }
        }
        let (inb_off, inb_data) = build_inb(n, &preds, &rpo.dfn);
        compute_dominators(n, rpo, roots, &inb_off, &inb_data)
            .expect("consistent fwd/inbound CSR must never be rejected")
    }

    #[test]
    fn naive_oracle_agrees_on_diamond() {
        // vroot -> 0, 0 -> {1, 2}, 1 -> 3, 2 -> 3 (the same shape as diamond_idom).
        let adj = vec![vec![1u32, 2], vec![3u32], vec![3u32], vec![]];
        let roots = vec![0u32];
        let naive = naive_dominators(4, &roots, &adj);
        let fast = run_semi_nca(4, &roots, &adj);
        assert_eq!(naive, fast, "naive oracle must agree with SEMI-NCA");
    }

    #[test]
    fn naive_oracle_agrees_on_self_loop() {
        // vroot -> 0 -> 0 (self-loop) -> 1. Self-loops are common in heaps
        // (a node referencing itself via a field) and must not confuse either
        // implementation's reachability/union-find bookkeeping.
        let adj = vec![vec![0u32, 1u32], vec![]];
        let roots = vec![0u32];
        let naive = naive_dominators(2, &roots, &adj);
        let fast = run_semi_nca(2, &roots, &adj);
        assert_eq!(naive, fast);
    }

    #[test]
    fn naive_oracle_agrees_on_disconnected_component() {
        // Node 2 has no path from vroot at all (no root points at it, nothing
        // reachable points at it) — must stay UNDEFINED in both.
        let adj = vec![vec![1u32], vec![], vec![1u32]];
        let roots = vec![0u32];
        let naive = naive_dominators(3, &roots, &adj);
        let fast = run_semi_nca(3, &roots, &adj);
        assert_eq!(naive, fast);
        assert_eq!(naive[2], UNDEFINED, "node 2 is genuinely unreachable");
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig { cases: 300, ..Default::default() })]
        // Property form of the differential oracle: on ANY small random
        // directed graph (with 1-3 GC roots, allowing self-loops, multi-edges,
        // disconnected nodes, and arbitrary reconvergence), SEMI-NCA's idom
        // array must exactly match the brute-force textbook-definition
        // dominator computation. n is kept small (<= 12) because the naive
        // oracle is O(n * (n + m)) and this runs 300 cases per `cargo test`.
        #[test]
        fn prop_semi_nca_matches_naive_oracle(
            n in 1usize..=12,
            edges in proptest::collection::vec((0u32..12, 0u32..12), 0..30),
            root_count in 1usize..=3,
            root_picks in proptest::collection::vec(0u32..12, 1..=3),
        ) {
            // Clamp edges/roots into 0..n and dedupe roots (empty roots list is
            // a degenerate case already covered by production call sites
            // always passing >= 1 root; skip it here rather than special-case).
            let mut adj: Vec<Vec<u32>> = vec![Vec::new(); n];
            for (a, b) in edges {
                let a = (a as usize % n) as u32;
                let b = (b as usize % n) as u32;
                adj[a as usize].push(b);
            }
            let mut roots: Vec<u32> = root_picks
                .into_iter()
                .take(root_count)
                .map(|r| r % n as u32)
                .collect();
            roots.sort_unstable();
            roots.dedup();
            if roots.is_empty() {
                roots.push(0);
            }

            let naive = naive_dominators(n, &roots, &adj);
            let fast = run_semi_nca(n, &roots, &adj);
            proptest::prop_assert_eq!(
                naive, fast,
                "SEMI-NCA disagrees with the naive oracle for n={} roots={:?} adj={:?}",
                n, roots, adj
            );
        }
    }
}
