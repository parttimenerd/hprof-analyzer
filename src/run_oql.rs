//! Auto-escalated OQL execution path for cross-phase features.
//!
//! Shared between the CLI binary (`main.rs`) and the library crate (`lib.rs`).
//! Placed in its own module so `query/server.rs` can reference it as
//! `crate::run_oql::run_oql_escalated` regardless of which crate is being
//! compiled.

#[cfg(feature = "native")]
use std::collections::HashMap;
#[cfg(feature = "native")]
use std::io;

#[cfg(feature = "native")]
use crate::opts::AnalyzeOptions;
use crate::opts::DEFAULT_QUERY_PATH_DEPTH;
use crate::query;
#[cfg(feature = "native")]
use crate::{cvec, dominator, pass1, pass2, retained, rpo_dfs};

/// A `ClassIndexResolver` that resolves nothing — used when only the boolean
/// `RunFlags` (retain_inbound/retain_forward/outbounds_by_rescan) are needed and
/// the dense class universe is unavailable (row filtering is done post-pass2 by
/// class-name match).
pub struct NoClassIndex;
impl query::runflags::ClassIndexResolver for NoClassIndex {
    fn class_bits(&self, _pattern: &str, _instanceof: bool) -> Vec<usize> {
        Vec::new()
    }
    fn universe_len(&self) -> usize {
        0
    }
}

/// True if this query (or any UNION branch) uses an edge feature
/// (`@inbounds` / `@outbounds` / `path()`).
#[allow(dead_code)]
pub fn query_uses_edges(q: &query::ast::Query) -> bool {
    query::runflags::plan_run(
        std::slice::from_ref(q),
        &NoClassIndex,
        DEFAULT_QUERY_PATH_DEPTH,
    )
    .map(|f| f.retain_inbound || f.retain_forward || f.outbounds_by_rescan)
    .unwrap_or(false)
}

/// The two query-gated edge structures built at the forward-CSR hook: the
/// forward store (`@outbounds`/`path`) and a bounded inbound `(in_off, in_tgt)`
/// CSR (`@inbounds`). Both `None` on a no-edge run.
#[allow(dead_code)]
pub type RetainedEdgeStructs = (
    Option<crate::query::retained_edges::RetainedEdges>,
    Option<(Vec<u32>, Vec<u32>)>,
);

// Auto-escalated `query`-subcommand path for cross-phase OQL features
// (@retainedHeapSize, dominators()/AS RETAINED SET, @inbounds/@outbounds/path,
// @GCRoots/@GCRootInfo/@info, N-hop RefPath). Mirrors the `run()` analysis
// pipeline's call sequence (pass1 → pass2 → rpo → inbound → dominators →
// retained → resume) but SKIPS report generation, alloc-site aggregation,
// unreachable-retained, and all the RSS-tuning compress/restore dance. It uses
// `cvec::Codec::None` throughout so the dense arrays stay live — correctness
// over peak memory (the query subcommand has no RSS contract). Returns the same
// `Vec<QueryResult>` the fast path produces, so the caller's finalize/print loop
// is unchanged. `reachable_only` governs final row pruning (skipped under `--all`).

// Minimal `JsonifySession` for the `heap query` / MCP escalated path.
// Captures what we need from `Pass1` before it is consumed by `Pass2::build`,
// then borrows class-name / class-idx data from the `Pass2Graph` returned
// by the build step.  `addr_vec` is the dense-indexed address table built
// before pass2 consumes `id_map`; used for `index_of_addr` via binary search.
#[cfg(feature = "native")]
struct EscalatedJsonifySession<'a> {
    dump_path: std::path::PathBuf,
    class_map: HashMap<u64, crate::pass1::ClassInfo>,
    strings: HashMap<u64, String>,
    kind: Vec<u8>,
    id_size: usize,
    n: usize,
    addr_vec: &'a [u64],
    class_idx: &'a [u32],
    class_names: &'a [String],
    offsets: Vec<u64>,
}

#[cfg(feature = "native")]
impl crate::query::jsonify::JsonifySession for EscalatedJsonifySession<'_> {
    fn dump_path(&self) -> &std::path::Path {
        &self.dump_path
    }
    fn class_map(&self) -> &HashMap<u64, crate::pass1::ClassInfo> {
        &self.class_map
    }
    fn strings(&self) -> &HashMap<u64, String> {
        &self.strings
    }
    fn id_size(&self) -> usize {
        self.id_size
    }
    fn object_count(&self) -> usize {
        self.n
    }
    fn kind_of(&self, idx: usize) -> u8 {
        self.kind.get(idx).copied().unwrap_or(0)
    }
    fn index_of_addr(&self, addr: u64) -> Option<usize> {
        self.addr_vec.binary_search(&addr).ok()
    }
    fn class_name_of_index(&self, idx: usize) -> Option<String> {
        let ci = *self.class_idx.get(idx)?;
        self.class_names.get(ci as usize).cloned()
    }
    fn offsets_in_memory(&self) -> Option<&[u64]> {
        if self.offsets.is_empty() {
            None
        } else {
            Some(&self.offsets)
        }
    }
}

#[cfg(feature = "native")]
pub fn run_oql_escalated(
    input: &str,
    flat: &[(query::ast::Query, query::plan::QueryPlan)],
    union_groups: &[query::run::UnionGroup],
    reachable_only: bool,
    opts: &AnalyzeOptions,
) -> io::Result<Vec<query::model::QueryResult>> {
    // B1 (library half): batches with FROM-/IN-/EXISTS-subqueries need the
    // two-phase inner-then-outer pipeline. This entry used to run a single
    // pass2 scan instead, where CountFromSubquery slots arm no executor,
    // leaving the flat results SHORT and panicking collapse_union_results
    // ("flat results shorter than groups describe") — reachable from
    // `heap query` (run_oql_query) while the MCP tool had its own routing.
    // Route here once, for every caller.
    let uses_subqueries = flat.iter().any(|(_, p)| p.uses_subqueries());
    if uses_subqueries {
        let _ = (union_groups, opts); // groups are rebuilt inside; opts carry
        // reachable_only into the scan (AnalyzeOptions::default() there only
        // arms the standard executors, identical to what this path used).
        return query::run::run_single_dump(input, flat, reachable_only);
    }
    let source = crate::source::HprofSource::from(input);
    // Array subscripts / slices (`a.data[1]`, `a.data[1:3]`) seek to the array's
    // record: when no cached offsets exist, this pass 1 captures them, so the
    // scan answers exactly what the cached path answers instead of NULL.
    let want_offsets = flat.iter().any(|(_, p)| p.needs.array_index);
    #[cfg_attr(not(feature = "native"), allow(unused_mut))]
    let mut p1 = pass1::Pass1::run(&source, want_offsets)?;
    // Reference-typed fields used as sort / grouping keys or in MIN / MAX read as text (the
    // class definitions are known only now); changed queries are planned again.
    let mut flat_owned: Vec<(query::ast::Query, query::plan::QueryPlan)> = flat.to_vec();
    query::run::refine_flat_with_field_types(&mut flat_owned, &p1.class_map, &p1.strings);
    let flat: &[(query::ast::Query, query::plan::QueryPlan)] = &flat_owned;
    let id_size = p1.id_size as usize;
    // Read offsets.bin from cache dir if available (written by `heap load`).
    // Otherwise (array subscripts only) the offsets pass 1 just captured.
    // If absent, array subscript and jsonify return their "no offsets" note.
    #[cfg(feature = "native")]
    let disk_offsets: Vec<u64> = crate::cache::CacheDir::for_dump(std::path::Path::new(input))
        .ok()
        .and_then(|cd| cd.read_hprof_offsets().ok().flatten())
        .filter(|o| !o.is_empty())
        .unwrap_or_else(|| std::mem::take(&mut p1.hprof_offsets));
    #[cfg(not(feature = "native"))]
    let disk_offsets: Vec<u64> = Vec::new();
    // Clone pass1 fields needed by EscalatedJsonifySession before p1 is consumed.
    // Only used by jsonify on the native path; cloned early so the original
    // fields remain intact for Pass2::build.
    #[cfg(feature = "native")]
    let p1_class_map = p1.class_map.clone();
    #[cfg(feature = "native")]
    let p1_strings = p1.strings.clone();
    #[cfg(feature = "native")]
    let p1_kind = p1.kind.clone();
    #[cfg(feature = "native")]
    let p1_n = p1.id_map.len();
    if p1.class_ids.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "dump has {} objects, exceeding the {} (u32::MAX) limit of the \
                 analyzer's index scheme; cannot analyze",
                p1.class_ids.len(),
                u32::MAX
            ),
        ));
    }

    // Boolean edge-retention flags (purely query-inspection; a trivial resolver
    // suffices — see run()'s note). Escalation cannot fail on planning here since
    // the queries already planned in `parse_plan_queries`; map the error anyway.
    let run_flags = {
        let queries: Vec<query::ast::Query> = flat.iter().map(|(q, _)| q.clone()).collect();
        query::runflags::plan_run(&queries, &NoClassIndex, opts.query_path_depth).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("OQL edge planning error: {}", e.0),
            )
        })?
    };

    // No compression: dense arrays stay live so no restore dance is needed.
    // NOTE: pass2 leaves g.shallow / g.class_idx DENSE under Codec::None (it only
    // empties them when compress != None), so we read them directly below.
    let compress = cvec::Codec::None;
    let needs_sv = flat.iter().any(|(_, p)| p.needs.string_values);
    // Populate the dense-address table whenever any late-phase query needs it.
    // This covers the string-values path (needs_sv) AND any query that SELECT-projects
    // @objectAddress in a retained/refwalk/cross-phase context. Without this, late-window
    // @objectAddress would read from an empty id_map and return 0 for every object.
    // Also needed for jsonify (EscalatedJsonifySession.index_of_addr binary-searches it).
    let has_jsonify = flat.iter().any(|(q, _)| {
        q.select
            .iter()
            .any(|it| matches!(it, query::ast::SelectItem::Jsonify { .. }))
    });
    let needs_addr = needs_sv
        || has_jsonify
        || flat
            .iter()
            .any(|(_, p)| p.finalize_at != crate::query::plan::Phase::P1);
    let addr_vec = if needs_addr {
        query::run::id_map_to_addrs(&p1.id_map)
    } else {
        Vec::new()
    };
    let mut no_in_sets = std::collections::HashMap::new();
    let mut no_exists_bools = std::collections::HashMap::new();
    let (
        mut g,
        inbound,
        _shallow_c,
        _class_idx_c,
        _alloc_serial_c,
        mut query_state,
        refwalk_csr,
        string_values,
        string_values_truncated,
    ) = pass2::Pass2::build(
        &source,
        p1,
        compress,
        opts,
        flat,
        &mut no_in_sets,
        &mut no_exists_bools,
    )?;

    // Convert raw JVM slash-form class names to dotted display form so the late
    // window produces classof values consistent with the scan-time path.
    for name in &mut g.class_names {
        *name = crate::report::format::pretty_class_name(name);
    }

    // Per-slot source-index sidecar captured during the scan (armed only when
    // `reachable_only`, via `opts.reachable_only` inside pass2). Taken BEFORE the
    // state is consumed by `resume`, so reachable-only pruning keys off the EXACT
    // source dense index rather than re-reading it from a (possibly `@objectAddress`)
    // projected row value. Empty map on `--all`.
    let row_src_by_slot = query_state.take_row_src_by_slot();

    let rpo = rpo_dfs::rpo_dfs(g.n, &g.gc_root_indices, &g.fwd_offsets, &g.fwd_targets);
    // Snapshot dfn for reachability pruning BEFORE rpo is consumed by dominators.
    let reach_dfn: Option<Vec<u32>> = if reachable_only {
        Some(rpo.dfn.clone())
    } else {
        None
    };

    // Cross-phase (carry) pruning: a carry result's rows are projected from the
    // carried dense indices, so prune the SEEDS before `resume` runs the late
    // stage. A post-hoc row filter could not stay aligned once the late stage
    // applies a deferred WHERE / ORDER BY / LIMIT. Row-expanding late ops
    // (dominators / AS RETAINED SET / edges) are left untouched, matching the
    // row-mode rule below.
    if let Some(dfn) = &reach_dfn {
        query_state.prune_cross_phase_reachable(dfn);
    }

    // HistogramOnly queries are skipped inside Pass2 when reachable_only is set
    // (to avoid producing all-objects counts). Re-run them here with a reachable
    // class histogram so they count only GC-reachable objects (OQL-1 fix mirror).
    if reachable_only {
        if let Some(dfn) = reach_dfn.as_deref() {
            let reachable_summaries = query::histogram::build_reachable_summaries(
                &g.class_idx,
                dfn,
                Some(&g.shallow),
                &g.class_names,
            );
            for (slot, r) in query::histogram::run_histogram_batch(flat, &reachable_summaries) {
                query_state.push_finished(slot, r);
            }
        }
    }

    // Edge-retention hook (mirrors run()): build the query-gated forward store
    // and bounded inbound CSR from the LIVE forward CSR. Under Codec::None
    // g.class_idx is dense, so borrow it in place (no restore).
    let want_forward = run_flags.retain_forward || run_flags.outbounds_by_rescan;
    let want_inbound = run_flags.retain_inbound;
    let (retained_edges, retained_inbound): RetainedEdgeStructs = if want_forward || want_inbound {
        let edge_froms: Vec<(String, bool)> = flat
            .iter()
            .filter(|(q, _)| query_uses_edges(q))
            .map(|(q, _)| (q.from.class_name().to_string(), q.from.instanceof()))
            .collect();
        let class_idx_ref: &[u32] = g.class_idx.as_slice();
        let node_matches = |s: usize| -> bool {
            let cn = &g.class_names[class_idx_ref[s] as usize];
            edge_froms
                .iter()
                .any(|(pat, _inst)| query::execute::class_name_matches(cn, pat))
        };

        let n = g.n;
        let fwd_off = &g.fwd_offsets;
        let fwd_tgt = &g.fwd_targets;

        let retained_edges = if want_forward {
            let mut builder = crate::query::retained_edges::RetainedEdgesBuilder::new();
            let mut scratch: Vec<u32> = Vec::new();
            for s in 0..n {
                if !node_matches(s) {
                    continue;
                }
                let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
                fwd_tgt.copy_range(lo, hi, &mut scratch);
                scratch.sort_unstable();
                builder.push_row(s as u32, &scratch);
            }
            Some(builder.finish())
        } else {
            None
        };

        let retained_inbound = if want_inbound {
            let mut in_off = vec![0u32; n + 1];
            let mut row: Vec<u32> = Vec::new();
            for s in 0..n {
                let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
                fwd_tgt.copy_range(lo, hi, &mut row);
                for &t in &row {
                    if node_matches(t as usize) {
                        in_off[t as usize + 1] += 1;
                    }
                }
            }
            for i in 0..n {
                in_off[i + 1] += in_off[i];
            }
            let total = in_off[n] as usize;
            let mut in_tgt = vec![0u32; total];
            let mut cursor = in_off.clone();
            for s in 0..n {
                let (lo, hi) = (fwd_off[s] as usize, fwd_off[s + 1] as usize);
                fwd_tgt.copy_range(lo, hi, &mut row);
                for &t in &row {
                    if node_matches(t as usize) {
                        let slot = &mut cursor[t as usize];
                        in_tgt[*slot as usize] = s as u32;
                        *slot += 1;
                    }
                }
            }
            Some((in_off, in_tgt))
        } else {
            None
        };

        (retained_edges, retained_inbound)
    } else {
        (None, None)
    };

    // Only the dominator/retained late ops actually consume the dominator tree
    // and retained-size array (`JoinRetained`/`DominatorChildren`/`DominatorOf`/
    // `RetainedSet`, surfaced as `needs.retained` / `needs.dominator_children`).
    // RefWalk, edge (`@inbounds`/`@outbounds`/path), gc-root, and string-value
    // ops escalate for their OWN structures and never read dominators. When no
    // planned query needs dominators, SKIP the inbound-transpose +
    // compute_dominators + build_dom_children_csr + compute_retained chain
    // entirely — on a large heap those dominate escalation cost. `g.idom` /
    // `g.retained` / dc_off / dc_tgt then stay empty and the LateCtx borrows
    // empty slices (the ops that would read them do not run).
    let needs_dominators = flat
        .iter()
        .any(|(_, p)| p.needs.retained || p.needs.dominator_children);

    let (dc_off, dc_tgt): (Vec<u32>, Vec<u32>) = if needs_dominators {
        // Transpose the forward CSR into the inbound CSR (consumes fwd CSR).
        let (inb_block_off, inb_data) = inbound.build_from_fwd(
            std::mem::take(&mut g.fwd_offsets),
            std::mem::take(&mut g.fwd_targets),
            &rpo.dfn,
        )?;

        // Rebuild vertex from dfn, then free dfn; parent_pre stays live (never
        // compressed under Codec::None) so compute_dominators reads it directly.
        let mut rpo = rpo;
        let count = rpo.parent_pre.len();
        rpo.vertex = rpo_dfs::rebuild_vertex(&rpo.dfn, count);
        rpo.dfn = Vec::new();

        g.idom =
            dominator::compute_dominators(g.n, rpo, &g.gc_root_indices, &inb_block_off, &inb_data)?;
        drop(inb_block_off);
        drop(inb_data);

        let (dc_off, dc_tgt) = retained::build_dom_children_csr(g.n, &g.idom);
        let dc = retained::DomChildren::Dense {
            off: dc_off,
            tgt: dc_tgt,
        };

        // g.shallow / g.class_idx are dense under Codec::None — no restore needed.
        let class_count = g.class_names.len();
        let (retained, has_same, _depth_counts) = retained::compute_retained(
            g.n,
            &g.shallow,
            &g.class_idx,
            class_count,
            &g.class_obj_class_idx,
            g.jlc_idx,
            &dc,
        );
        g.retained = retained;
        g.has_same_class_ancestor = has_same;
        dc.into_dense().expect("built dense above")
    } else {
        // `rpo` and the forward CSR are simply dropped unused here — no dominator
        // tree, no retained sizes. Empty dc_off/dc_tgt back the (unused) LateCtx
        // dominator-children fields.
        (Vec::new(), Vec::new())
    };

    // Build the LateCtx exactly as run() does and resume the queries.
    let query_asts: Vec<query::ast::Query> = flat.iter().map(|(q, _)| q.clone()).collect();
    let empty_id_map = query::stage_runner::IdMap::new(&[]);
    let real_id_map;
    let id_map: &query::stage_runner::IdMap<'_> = if addr_vec.is_empty() {
        &empty_id_map
    } else {
        real_id_map = query::stage_runner::IdMap::new(&addr_vec);
        &real_id_map
    };
    let rw_off: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_off);
    let rw_tgt: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_tgt);
    let rw_field: &[u32] = refwalk_csr.as_ref().map_or(&[], |c| &c.fwd_field);
    let rw_names: &[String] = refwalk_csr.as_ref().map_or(&[], |c| &c.field_names);
    let rw_tails = refwalk_csr
        .as_ref()
        .map_or(&*query::stage_runner::EMPTY_REFWALK_TAILS, |c| &c.tails);
    let rw_trunc = refwalk_csr.as_ref().is_some_and(|c| c.truncated);
    let in_off: &[u32] = retained_inbound.as_ref().map_or(&[], |(o, _)| o);
    let in_tgt: &[u32] = retained_inbound.as_ref().map_or(&[], |(_, t)| t);
    let sv_ref: &std::collections::HashMap<u32, String> = if string_values.is_empty() {
        &query::stage_runner::EMPTY_STRING_VALUES
    } else {
        &string_values
    };
    let gc_root_tags: std::collections::HashMap<u32, u8> =
        if flat.iter().any(|(_, p)| p.needs.gc_roots) {
            g.gc_root_indices
                .iter()
                .zip(g.gc_root_types.iter())
                .map(|(&idx, &ty)| (idx, ty))
                .collect()
        } else {
            std::collections::HashMap::new()
        };
    let gc_root_tags_ref: &std::collections::HashMap<u32, u8> = if gc_root_tags.is_empty() {
        &query::stage_runner::EMPTY_GC_ROOT_TAGS
    } else {
        &gc_root_tags
    };
    // Build category slice for @category OQL attribute
    let classifier = crate::classify::build_classifier(opts.categories.clone());
    let class_categories: Vec<String> = g
        .class_names
        .iter()
        .map(|n| {
            classifier
                .classify(&crate::report::format::pretty_class_name(n))
                .to_string()
        })
        .collect();
    let flat_results = query::stage_runner::resume(
        query_state,
        &query_asts,
        &query::stage_runner::LateCtx {
            retained: &g.retained,
            idom: &g.idom,
            dc_off: &dc_off,
            dc_tgt: &dc_tgt,
            shallow: &g.shallow,
            id_map,
            fwd_off: rw_off,
            fwd_tgt: rw_tgt,
            fwd_field: rw_field,
            field_names: rw_names,
            refwalk_tails: rw_tails,
            refwalk_truncated: rw_trunc,
            in_off,
            in_tgt,
            retained_edges: retained_edges.as_ref(),
            string_values: sv_ref,
            string_values_truncated,
            gc_root_tags: gc_root_tags_ref,
            class_idx: &g.class_idx,
            class_names: &g.class_names,
            class_categories: &class_categories,
            class_super_idx: &g.class_super_idx,
            coll_sizes: &g.coll_sizes,
            coll_descs: &opts.coll_descs,
            dump_path: Some(std::path::PathBuf::from(input)),
            offsets: &disk_offsets,
            id_size,
        },
    );

    // Reachable-only pruning (the query-subcommand default; skipped under --all).
    // `stage_runner::resume` returns results in slot order (1:1 with `flat`), so
    // `flat_results[i]` corresponds to slot `i`. Prune each slot's rows by its
    // captured SOURCE dense index BEFORE UNION-collapse, exactly as the fast path
    // does — this handles a projected `@objectAddress` (a raw heap address) which a
    // value-sniffing prune would mis-read as a dense index and wrongly drop.
    //
    // Row-EXPANDING late ops (dominators / AS RETAINED SET / edges) emit rows that
    // are NOT the original matched objects (they are dominators / retained members /
    // referrers), so the source sidecar no longer aligns 1:1 with the output rows
    // and "was the SOURCE object reachable?" is not the right question for them.
    // Those slots are left unpruned (their captured src, if any, is skipped).
    let mut flat_results = flat_results;
    if let Some(dfn) = &reach_dfn {
        for (slot, r) in flat_results.iter_mut().enumerate() {
            let row_expanding = flat.get(slot).is_some_and(|(_, p)| {
                p.late_ops.iter().any(|op| {
                    matches!(
                        op,
                        query::plan::StageOp::RetainedSet { .. }
                            | query::plan::StageOp::DominatorChildren { .. }
                            | query::plan::StageOp::DominatorOf
                            | query::plan::StageOp::EdgeLookup { .. }
                            | query::plan::StageOp::BoundedPath { .. }
                    )
                })
            });
            if row_expanding {
                continue;
            }
            if let Some(src) = row_src_by_slot.get(&slot) {
                // A pure aggregate (no GROUP BY, every SELECT item an aggregate)
                // yields ONE summary row built from every scanned object, so the
                // per-row filter below cannot prune it: re-aggregate over the
                // reachable subset instead (as `resume_with_string_values` does).
                let pure_agg = flat.get(slot).is_some_and(|(q, _)| {
                    q.group_by.is_empty()
                        && !q.select.is_empty()
                        && q.select
                            .iter()
                            .all(|it| matches!(it, query::ast::SelectItem::Aggregate { .. }))
                });
                if pure_agg {
                    if let Some((q, _)) = flat.get(slot) {
                        let pruned: Vec<u32> = src
                            .iter()
                            .copied()
                            .filter(|&i| dfn.get(i as usize).is_some_and(|&d| d != u32::MAX))
                            .collect();
                        if let Some(new_r) =
                            query::execute::recompute_agg_from_reachable(r, q, &pruned, &g.shallow)
                        {
                            *r = new_r;
                        }
                    }
                    continue;
                }
                query::run::filter_result_by_src(r, src, dfn);
                // The scan deferred this row-mode result's window functions (they
                // must rank over the reachable rows only): fill them in now,
                // BEFORE the LIMIT (a window ranks the whole result).
                if let Some((q, _)) = flat.get(slot) {
                    query::run::apply_deferred_windows(r, q);
                }
                // Re-apply per-query LIMIT after reachability pruning (mirrors the
                // fast path in run_single_dump). When a sibling query forces
                // escalation the scan could not early-stop, so the result may
                // exceed plan.limit after pruning (OQL-22).
                let is_subquery_outer = flat
                    .get(slot)
                    .map(|(q, _)| q.from.as_subquery().is_some())
                    .unwrap_or(false);
                if !is_subquery_outer {
                    if let Some(limit) = flat.get(slot).and_then(|(_, p)| p.limit) {
                        let lim = limit as usize;
                        if r.rows.len() > lim {
                            r.rows.truncate(lim);
                            r.row_count = lim as u64;
                            // LIMIT 0 asks for nothing: nothing is cut.
                            if lim > 0 {
                                r.truncated = true;
                            }
                        }
                    }
                }
            }
        }
    }

    // Reference cells read during the scan carry class `?`; name them from the class tables.
    query::run::resolve_unknown_classes(&mut flat_results, &g.class_idx, &g.class_names);

    // Expand jsonify() placeholders now that we have pass1 + pass2 data.
    // Uses disk offsets (from offsets.bin) when available; otherwise the
    // session returns NO_OFFSETS_NOTE for jsonify cells.
    #[cfg(feature = "native")]
    {
        if has_jsonify {
            let ej_sess = EscalatedJsonifySession {
                dump_path: std::path::PathBuf::from(input),
                class_map: p1_class_map,
                strings: p1_strings,
                kind: p1_kind,
                id_size,
                n: p1_n,
                addr_vec: &addr_vec,
                class_idx: &g.class_idx,
                class_names: &g.class_names,
                offsets: disk_offsets,
            };
            crate::query::jsonify::expand_results(
                &mut flat_results,
                flat,
                Some(&ej_sess as &dyn crate::query::jsonify::JsonifySession),
            );
        }
    }

    // Apply JOIN clauses (INNER JOIN / LEFT JOIN) to each flat result, then
    // re-project to the query's SELECT list. The scan path cannot do this inline
    // since the RHS (VALUES / virtual-table) is evaluated post-scan.
    let flat_results: Vec<_> = flat_results
        .into_iter()
        .enumerate()
        .map(|(slot, result)| {
            if let Some((q, plan)) = flat.get(slot) {
                // A `FROM (VALUES ...)` slot has no heap rows: the scan above only
                // produced placeholders for it. Run it as rows (its JOINs run
                // inside); the group head leaves LIMIT / OFFSET to the collapse.
                if matches!(q.from, query::ast::FromSource::Values { .. }) {
                    let mut vq = q.clone();
                    if union_groups.iter().any(|g| g.head == slot) {
                        vq.limit = None;
                        vq.offset = None;
                    }
                    return query::run::execute_values_query(&vq, plan);
                }
                if !plan.join_plans.is_empty() {
                    return query::run::apply_joins_and_project(
                        result,
                        q,
                        &plan.join_plans,
                        Some(&g),
                    );
                }
            }
            result
        })
        .collect();

    let results = query::run::collapse_union_results(flat_results, union_groups);

    Ok(results)
}

// ── Warm path: answer queries from the on-disk cache, without scanning ──────

/// A session assembled from the disk cache, plus the retained-size array
/// (read on the first query that needs it: 8 bytes per object).
#[cfg(feature = "native")]
pub struct WarmSession {
    pub cache: query::run::ReplCache,
    retained: std::sync::OnceLock<Option<Vec<u64>>>,
}

#[cfg(feature = "native")]
impl WarmSession {
    fn retained(&self) -> Option<&[u64]> {
        self.retained
            .get_or_init(|| {
                let cd = crate::cache::CacheDir::existing_for_dump(std::path::Path::new(
                    self.cache.source.file_path(),
                ))?;
                cd.read_retained().ok().flatten()
            })
            .as_deref()
    }
}

/// Process-wide warm session: the last `(dump path, reachable_only)` assembled
/// from the disk cache. A long-lived process (MCP server, REPL, HTTP server)
/// pays the load (seconds, not a dump scan) once; later queries reuse it.
#[cfg(feature = "native")]
static WARM_SESSION: std::sync::Mutex<Option<(String, bool, std::sync::Arc<WarmSession>)>> =
    std::sync::Mutex::new(None);

/// Why [`run_oql_warm`] could not serve a batch (used for the one-line hint).
#[cfg(feature = "native")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarmMiss {
    /// No usable query cache for this dump (reason: one line).
    NoCache(String),
    /// The cache is fine but this query shape needs a scan.
    QueryShape,
    /// The warm path was not attempted (VALUES-only or subquery batches).
    Skipped,
}

/// Serve `queries` from the on-disk cache when possible.
///
/// `Ok(Ok(results))` when answered without parsing the dump (reading nothing,
/// or only the matching objects' records), `Ok(Err(miss))` when the caller must
/// fall back to the scanning pipeline. Uses the same executors the scan feeds,
/// over the same objects in the same order; `@retainedHeapSize` comes from the
/// cached retained sizes instead of a dominator build.
#[cfg(feature = "native")]
pub fn run_oql_warm(
    dump: &str,
    queries: &[(query::ast::Query, query::plan::QueryPlan)],
    reachable_only: bool,
) -> io::Result<Result<Vec<query::model::QueryResult>, WarmMiss>> {
    use query::run::{
        ReplCache, batch_has_late_stage, batch_needs_retained, cache_eligible, cache_eligible_with,
        late_targetable, retained_resident, run_resident_only, run_resident_with_retained,
        run_targeted, run_targeted_late, targeted_candidates,
    };
    if queries.is_empty() {
        return Ok(Err(WarmMiss::QueryShape));
    }
    // A batch no cached path can serve (toString, reference paths, retained size
    // next to field reads, dominators, ...) must not load the cache first: the
    // loaded session would sit in memory for the whole fallback parse.
    let may_warm = queries.iter().all(|(q, p)| {
        cache_eligible_with(q, p, true)
            || (p.finalize_at == query::plan::Phase::P1
                && !p.needs.string_values
                && !p.needs.ref_walk
                && !p.needs.retained)
            || late_targetable(p)
    });
    if !may_warm {
        return Ok(Err(WarmMiss::QueryShape));
    }
    let session = {
        let mut slot = WARM_SESSION.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some((p, r, c)) if p == dump && *r == reachable_only => Ok(c.clone()),
            _ => {
                let source = crate::source::HprofSource::from(dump);
                match ReplCache::from_disk(&source, reachable_only)? {
                    Ok(cache) => {
                        let c = std::sync::Arc::new(WarmSession {
                            cache,
                            retained: std::sync::OnceLock::new(),
                        });
                        *slot = Some((dump.to_string(), reachable_only, c.clone()));
                        Ok(c)
                    }
                    Err(why) => Err(why),
                }
            }
        }
    };
    let session = match session {
        Ok(s) => s,
        Err(why) => return Ok(Err(WarmMiss::NoCache(why))),
    };
    let cache = &session.cache;
    // A reference-typed field used as a sort / grouping key or in MIN / MAX reads as text,
    // which the resident walk (no object bytes, no decoded Strings) cannot answer: such a
    // batch goes to the scan, which applies the same refinement.
    {
        let mut refined: Vec<(query::ast::Query, query::plan::QueryPlan)> = queries.to_vec();
        query::run::refine_flat_with_field_types(
            &mut refined,
            &cache.p1.class_map,
            &cache.p1.strings,
        );
        if refined.iter().zip(queries).any(|(a, b)| a.0 != b.0) {
            return Ok(Err(WarmMiss::QueryShape));
        }
    }
    if queries.iter().all(|(q, p)| cache_eligible(q, p)) {
        return Ok(Ok(run_resident_only(cache, queries, reachable_only)?));
    }
    // Class-metadata queries beyond the REPL's resident shapes: `@displayName`
    // plans, and plans that also read @retainedHeapSize, for which the cached
    // retained sizes replace the dominator-tree build the scan would run.
    if queries.iter().all(|(q, p)| cache_eligible_with(q, p, true)) {
        if queries.iter().any(|(q, p)| retained_resident(q, p)) {
            if let Some(ret) = session.retained() {
                return Ok(Ok(run_resident_with_retained(
                    cache,
                    queries,
                    reachable_only,
                    ret,
                )?));
            }
        } else {
            return Ok(Ok(run_resident_only(cache, queries, reachable_only)?));
        }
    }
    // Reference paths, `toString` and retained sizes next to field reads: the
    // FROM-class instances are read by seek, later hops and String arrays by
    // further seeks, retained sizes come from the cache.
    let retained = if batch_needs_retained(queries) {
        session.retained()
    } else {
        None
    };
    let retained_ok = retained.is_some() || !batch_needs_retained(queries);
    let cands = targeted_candidates(cache, queries, reachable_only, retained_ok);
    if cands.is_none() {
        query::run::warm_trace(&format!(
            "no targeted plan (retained available: {retained_ok}; shape, class size guard or offsets)"
        ));
    }
    if let Some(cands) = cands {
        if batch_has_late_stage(queries) {
            if let Some(r) = run_targeted_late(cache, queries, reachable_only, &cands, retained)? {
                return Ok(Ok(r));
            }
        } else if let Some(r) = run_targeted(cache, queries, reachable_only, &cands)? {
            return Ok(Ok(r));
        }
    }
    Ok(Err(WarmMiss::QueryShape))
}

/// Serve each query of a batch from the cache on its own: `slots[i]` is the
/// result of query `i` when the cache answered it, `None` when it must be run
/// by the scanning pipeline (VALUES-only and subquery queries, shapes the cache
/// cannot serve, or no usable cache). The second value is why the first miss
/// happened. Splitting keeps one scan-only query from forcing a scan of the
/// whole batch.
#[cfg(feature = "native")]
#[allow(clippy::type_complexity)]
pub fn warm_split(
    dump: &str,
    queries: &[(query::ast::Query, query::plan::QueryPlan)],
    reachable_only: bool,
) -> io::Result<(Vec<Option<query::model::QueryResult>>, Option<WarmMiss>)> {
    let mut slots: Vec<Option<query::model::QueryResult>> =
        (0..queries.len()).map(|_| None).collect();
    let mut miss = None;
    for (i, pair) in queries.iter().enumerate() {
        let (q, p) = pair;
        let no_warm_shape =
            p.uses_subqueries() || matches!(q.from, query::ast::FromSource::Values { .. });
        if no_warm_shape {
            continue;
        }
        match run_oql_warm(dump, std::slice::from_ref(pair), reachable_only)? {
            Ok(mut r) if r.len() == 1 => slots[i] = r.pop(),
            Ok(_) => {}
            Err(WarmMiss::NoCache(why)) => {
                // No usable cache: nothing can be warm, do not retry per query.
                return Ok((slots, Some(WarmMiss::NoCache(why))));
            }
            Err(m) => {
                miss.get_or_insert(m);
            }
        }
    }
    Ok((slots, miss))
}
