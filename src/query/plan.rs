//! Needs analysis + planning for the supported OQL subset. Cost is per-need:
//! each flag arms exactly one piece of machinery. Deferred constructs are
//! rejected here (not in the parser) with a message naming the construct.

use crate::query::QueryError;
use crate::query::ast::{
    AggFunc, Attr, Expr, FromSource, Predicate, Query, RefRole, SelectItem, Value,
};
use crate::query::carry::CarryLayout;
use crate::query::runflags::EdgeDir;

/// Default cap on late-phase emitted rows (dominator children) and retained-set
/// closures, mirroring the scan-time `DEFAULT_CARRY_CAP`. Bounds late output so
/// a pathological query can't blow up memory in the retained-live window.
pub const DEFAULT_LATE_CAP: usize = 1_000_000;
pub const DEFAULT_RETAINED_CAP: usize = 1_000_000;

/// Per-need cost flags. Each flag independently arms exactly one piece of
/// machinery; an unset flag arms nothing. (Foundation subset — ref/retained/
/// dominator/edge needs are added in later slices.)
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct QueryNeeds {
    pub histogram: bool,
    pub instance_scalar: bool,
    pub instance_string: bool,
    pub runtime_type: bool,
    pub retained: bool,
    /// Arms the dominator-children CSR (dc_off/dc_tgt) in the late phase, for
    /// `dominators(x)` / `dominatorof(x)` / `AS RETAINED SET`.
    pub dominator_children: bool,
    /// Arms the forward-reference graph (fwd CSR + per-edge field ids) in the
    /// P2 late window, for N-hop `RefPath` resolution.
    pub ref_walk: bool,
    /// Arms the string-values side table in the P2 late window, for
    /// `toString(s)` SELECT and WHERE on `java.lang.String` FROM queries.
    pub string_values: bool,
    /// Arms GC-root descriptor resolution in the analyze late phase, for
    /// @GCRoots/@GCRootInfo/@info. Rejected in the query-only path.
    pub gc_roots: bool,
    /// Arms the P2 late-window `ResolveArrayIndex` op for `base[i]` /
    /// `base[start:end]` array index/slice expressions. Out-of-bounds or
    /// non-resolvable base → Null (not an error). Does NOT require the refwalk
    /// CSR; the P2 window resolves these as Null until a scan-capture pass is
    /// added for array element data.
    pub array_index: bool,
    /// Arms `@fillRatio`: resolves via the forward-reference graph (the backing
    /// array's fill) plus the collection descriptors. Needs the full pipeline
    /// (auto-escalates). Distinct from `ref_walk` so `eliminate_dead_needs` can
    /// preserve the forward CSR even though `@fillRatio` emits no late op.
    pub fill_ratio: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum StageKind {
    HistogramOnly,
    #[default]
    SingleScan,
    /// GROUP BY aggregation: rows are bucketed by the group-by key expressions
    /// during the scan and finalized after the full scan completes.
    GroupBy,
    /// `SELECT COUNT(*) FROM (<subquery>)` with no WHERE/HAVING/GROUP BY/ORDER BY.
    /// The outer scan is bypassed: the count is taken directly from the inner
    /// subquery's row count after the inner pass runs.
    CountFromSubquery,
    /// `FROM __classes__` / `FROM __gc_roots__` / `FROM __threads__`: rows are
    /// materialized post-scan from pipeline data (class histogram, GC roots,
    /// thread records) — no per-object heap scan. pass2 arms no executor for
    /// this kind and pushes the materialized result itself.
    VirtualTable,
}

/// Which pipeline phase finalizes a query's rows. See canonical vocabulary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Phase {
    #[default]
    P1,
    /// N-hop `RefPath` resolution: the forward-reference graph is live in the
    /// post-scan window before dominators/retained (P3) are computed.
    P2,
    P3,
}

/// A late-phase operation applied when resuming a cross-phase query.
/// (Extended with more variants in later phases.)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum StageOp {
    /// Join each carried dense index against `retained`, then apply retained
    /// WHERE terms, ORDER BY, and LIMIT.
    JoinRetained,
    /// Emit the dominator-tree children of each carried dense index (bounded by
    /// `cap`). Backs `dominators(x)`.
    DominatorChildren { cap: usize },
    /// Walk `idom[]` upward from each carried object and emit one row per hop.
    /// Backs `pathToRoot(x)`.
    PathToRoot,
    /// Emit the immediate dominator (idom) of each carried dense index — one row
    /// per input (the tree root has no idom and yields nothing). Backs
    /// `dominatorof(x)`.
    DominatorOf,
    /// Bounded DFS over the dominator-children CSR from each carried index,
    /// emitting the retained closure. Backs `SELECT ... AS RETAINED SET`.
    RetainedSet { cap: usize },
    /// Resolve one reference hop of an N-hop `RefPath` against the forward-ref
    /// graph in the P2 window. `hop` is the 0-based hop index within the path;
    /// `role` decides ordering relative to WHERE filtering (predicate-critical
    /// walks resolve before filtering, projection-only after); `carry` is the
    /// frontier layout while walking (`AddrFrontier`) or the tail scalar layout
    /// on the final hop. One op is emitted per hop.
    RefWalkResolve {
        hop: usize,
        role: RefRole,
        carry: CarryLayout,
    },
    /// Look up inbound (or outbound) neighbours of each carried dense index.
    /// `Inbound` reads the inbound CSR; `Outbound` reads the retained forward
    /// edge store (L3 rescan-backed). Backs `@inbounds`/`@outbounds`.
    EdgeLookup { dir: EdgeDir },
    /// Bounded forward BFS from each carried index toward a target class, at most
    /// `depth_cap` levels, frontier-capped at `PATH_FRONTIER_CAP`. Backs `path(a,b)`.
    BoundedPath { depth_cap: usize },
    /// Resolve `toString(s)` for each carried dense index by looking up the
    /// pre-built string-values map (dense_idx → String). Applied in the P2 window
    /// after the backing-array decode pass.
    ResolveStringValues,
    /// Gate for `base[index]` / `base[start:end]` array index/slice expressions.
    /// The presence of this op in `late_ops` tells `eliminate_dead_needs` to
    /// preserve `needs.array_index`. The actual resolution in `stage_runner`
    /// returns Null for all ArrayIndex/ArraySlice columns (array element data is
    /// not yet captured during the scan); out-of-bounds and non-resolvable bases
    /// are Null rather than errors, matching the AST contract.
    ResolveArrayIndex,
    /// Gate for `@category` / `@superclass` / `@collectionSize` attributes.
    /// Presence in `late_ops` ensures `needs_full` triggers the full pipeline in
    /// `main.rs` so the `LateCtx` that backs these attributes is built; the actual
    /// projection is handled per-attribute in `stage_runner::project_late_row`.
    ResolveClassMetadata,
    /// Gate for `@dominatorClass` / `@dominatorDepth` / `dominatorof(x)` in a
    /// mixed SELECT (alongside other attributes). Presence in `late_ops` keeps
    /// `needs.dominator_children` alive through `eliminate_dead_needs` so the
    /// dominator tree (idom[]) is built by the escalated pipeline. Actual
    /// projection is handled per-attribute in `stage_runner::project_late_row`.
    ResolveDominatorAttrs,
    /// Expand each carried collection-object dense index into its logical element
    /// references. `class` is the slashified class name (e.g.
    /// `java/util/ArrayList`). Each element ref is emitted as a new row; rows
    /// whose backing array or size field are missing are skipped silently.
    EntriesExpand { class: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum PredCost {
    Type,
    Scalar,
    Str,
    /// An N-hop reference-path predicate — the most expensive (walks the
    /// forward-ref graph), so it sorts last.
    Ref,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Conjunct {
    pub pred: Predicate,
    pub cost: PredCost,
}

/// A projection deferred past the scan-time filter (see `deferred_projections`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeferredProj {
    /// Index into the query's SELECT list of the deferred projected item.
    pub select_index: usize,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize)]
pub struct QueryPlan {
    pub kind: StageKind,
    pub needs: QueryNeeds,
    pub where_terms: Vec<Conjunct>,
    pub finalize_at: Phase,
    /// Scan-time carry layout for cross-phase queries. `IndexOnly` for the
    /// current retained/dominator stages (only dense indices are carried).
    pub carry: CarryLayout,
    pub late_ops: Vec<StageOp>,
    pub limit: Option<u64>,
    /// Physical early-stop bound set by the optimizer's `pushdown_limit` pass.
    /// When `Some(n)`, the executor may stop the heap scan as soon as `n`
    /// matches are found. `None` means no early-stop (full scan required).
    /// Initialized to `None` by the planner; the optimizer sets it later only
    /// when doing so is provably safe (see `optimize::pushdown_limit`).
    pub scan_limit: Option<u64>,
    /// True iff the query has an ORDER BY clause. Recorded at plan time so the
    /// optimizer's `pushdown_limit` pass can check safety without re-deriving it
    /// from the AST: an ORDER BY requires the full match set to be materialized
    /// and sorted before LIMIT applies, so the scan cannot be stopped early.
    pub order_sensitive: bool,
    /// Number of projected columns (`[Star]` counts as 1). Used to verify
    /// UNION branch homogeneity.
    pub select_arity: usize,
    /// Planned UNION tail branches (empty for a non-UNION query). Each branch
    /// plan itself has an empty `union_branches`.
    pub union_branches: Vec<QueryPlan>,
    /// Union-wide trailing LIMIT applied to the WHOLE concatenated UNION result
    /// (MAT gap #6). Propagated from the outer `Query.union_limit` by
    /// [`plan_query`]; `None` for single queries and unions with no trailing
    /// LIMIT. The executor caps the union result at `min(union_limit, safety cap)`.
    pub union_limit: Option<u64>,
    /// Plan for a `FROM (<subquery>)` inner query, if the FROM source is a
    /// subquery. The driver runs this inner plan as its own scan slot, then
    /// semi-joins the outer matches against the inner's dense indices. `None`
    /// for a plain `FROM <class>` source. The inner AST is carried alongside so
    /// the driver can execute it without re-deriving it from the outer query.
    pub from_subplan: Option<Box<QueryPlan>>,
    /// Inner plans for each `WHERE <attr> IN (<subquery>)` predicate in the
    /// WHERE tree (empty when there are none). Each entry pairs the outer LHS
    /// attribute with the inner plan+AST; the driver runs the inner first,
    /// builds an address membership set, and injects it into the outer scan.
    pub in_subplans: Vec<InSubplan>,
    /// Pre-evaluated EXISTS/NOT EXISTS subquery results (one per Exists predicate
    /// in the WHERE tree, in encounter order). The driver runs the inner scan
    /// before the outer, records whether ≥1 row was produced (negated if NOT
    /// EXISTS), and injects the Vec<bool> into the outer executor.
    pub exists_subplans: Vec<ExistsSubplan>,
    /// SELECT-item indices whose projection is deferred past WHERE filtering
    /// because the projection is expensive (an N-hop RefPath or retained-size
    /// lookup) and evaluating it only for surviving rows is cheaper. Populated by
    /// `optimize::defer_projections`; empty for a freshly-planned query.
    pub deferred_projections: Vec<DeferredProj>,
    /// GROUP BY expressions (copied from AST when kind == GroupBy; empty otherwise).
    pub group_by_exprs: Vec<Expr>,
    /// Post-aggregate filter terms (HAVING), empty when no HAVING clause.
    pub having_terms: Vec<Conjunct>,
    /// Planned INTERSECT branches (empty for a non-INTERSECT query). Each branch
    /// plan itself has empty intersect/except branches.
    pub intersect_branch_plans: Vec<QueryPlan>,
    /// Planned EXCEPT branches (empty for a non-EXCEPT query). Each branch plan
    /// itself has empty intersect/except branches.
    pub except_branch_plans: Vec<QueryPlan>,
    /// Planned JOIN clauses (empty when the query has no JOINs). Currently only
    /// VALUES and virtual-table RHS sources are supported; heap-class RHS sources
    /// are rejected at plan time.
    pub join_plans: Vec<JoinPlan>,
}

/// A planned `WHERE <lhs> IN (<subquery>)` predicate. `lhs` is the outer
/// attribute compared for membership (must be `@objectAddress`); `plan`/`inner`
/// are the inner subquery's plan and AST, run as their own scan slot before the
/// outer scan so the address set is ready when the outer predicate evaluates.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct InSubplan {
    pub lhs: Attr,
    pub plan: QueryPlan,
    pub inner: Query,
}

/// A planned EXISTS/NOT EXISTS subquery predicate.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ExistsSubplan {
    pub negated: bool,
    pub plan: QueryPlan,
    pub inner: Query,
}

/// A planned JOIN clause. Only VALUES/vtable RHS sources are executed; a
/// heap-class RHS is rejected at plan time with a clear error.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct JoinPlan {
    /// The kind (INNER or LEFT).
    pub kind: crate::query::ast::JoinKind,
    /// The RHS source as parsed.
    pub source: crate::query::ast::JoinSource,
    /// The ON condition as parsed.
    pub on: crate::query::ast::JoinOn,
}

/// Plan a query, including any homogeneous `UNION` tail. Each branch is planned
/// independently via [`plan_single`]; the branches must share the head's column
/// arity, and no branch may use `RETAINED SET` or aggregates (they change the
/// row shape / arity of a UNION arm).
///
/// `depth_cap` sets the BFS depth limit for `path(a, b)` operations in this
/// query and all its UNION branches. Pass `DEFAULT_PATH_DEPTH_CAP` for the
/// canonical default; CLI callers pass the user-supplied `--query-path-depth`
/// value so the flag actually controls path() BFS depth end-to-end.
pub fn plan_query(q: &Query, depth_cap: usize) -> Result<QueryPlan, QueryError> {
    let mut head = plan_single(q, depth_cap)?;
    let head_arity = head.select_arity;

    // Plan UNION branches (if any).
    if !q.union_branches.is_empty() {
        if head.select_arity == 0 {
            // unreachable: select_list requires >= 1 item, but guard defensively.
            return Err(QueryError("UNION head has no projected columns".into()));
        }
        let mut planned = Vec::with_capacity(q.union_branches.len());
        // Guard the head first: a UNION head may not use RETAINED SET or aggregates.
        if q.retained_set {
            return Err(QueryError(
                "RETAINED SET is not allowed in a UNION branch".into(),
            ));
        }
        if select_has_aggregate(&q.select) {
            return Err(QueryError(
                "aggregates are not allowed in a UNION branch".into(),
            ));
        }
        for (i, branch) in q.union_branches.iter().enumerate() {
            // Branches parse flat, but clear defensively so plan_single never
            // recurses into a branch's own (empty) union tail.
            let mut b = branch.clone();
            b.union_branches.clear();
            if b.retained_set {
                return Err(QueryError(
                    "RETAINED SET is not allowed in a UNION branch".into(),
                ));
            }
            if select_has_aggregate(&b.select) {
                return Err(QueryError(
                    "aggregates are not allowed in a UNION branch".into(),
                ));
            }
            let bp = plan_single(&b, depth_cap)?;
            if bp.select_arity != head_arity {
                return Err(QueryError(format!(
                    "UNION branches must project the same number of columns \
                     (branch 0 has {head_arity}, branch {} has {})",
                    i + 1,
                    bp.select_arity
                )));
            }
            planned.push(bp);
        }
        head.union_branches = planned;
        // Propagate the union-wide trailing LIMIT (MAT gap #6) onto the head plan so
        // the executor can cap the concatenated union result. `None` for unions with
        // no trailing LIMIT (the executor then applies only the safety cap).
        head.union_limit = q.union_limit;
    }

    // Plan INTERSECT branches with arity validation.
    let mut intersect_branch_plans = Vec::new();
    for (i, branch) in q.intersect_branches.iter().enumerate() {
        let bp = plan_single(branch, depth_cap)?;
        if bp.select_arity != head_arity {
            return Err(QueryError(format!(
                "INTERSECT branches must have the same column count \
                 (left has {head_arity}, INTERSECT branch {} has {})",
                i + 1,
                bp.select_arity
            )));
        }
        intersect_branch_plans.push(bp);
    }
    head.intersect_branch_plans = intersect_branch_plans;

    // Plan EXCEPT branches with arity validation.
    let mut except_branch_plans = Vec::new();
    for (i, branch) in q.except_branches.iter().enumerate() {
        let bp = plan_single(branch, depth_cap)?;
        if bp.select_arity != head_arity {
            return Err(QueryError(format!(
                "EXCEPT branches must have the same column count \
                 (left has {head_arity}, EXCEPT branch {} has {})",
                i + 1,
                bp.select_arity
            )));
        }
        except_branch_plans.push(bp);
    }
    head.except_branch_plans = except_branch_plans;

    Ok(head)
}

/// Like `plan_query` but also validates `get(n)` usage against `opts`.
/// `get(n)` requires `--collections` mode (it reads array element data, which
/// is only collected when collection analysis is enabled). Without it the method
/// is rejected with an actionable hint; with it the plan is identical to
/// `plan_query` — `get(n)` resolves via the array-index machinery at P2.
pub fn plan_query_with_opts(
    q: &Query,
    depth_cap: usize,
    opts: &crate::opts::AnalyzeOptions,
) -> Result<QueryPlan, QueryError> {
    if !opts.collections {
        reject_get_without_collections(q)?;
    }
    plan_query(q, depth_cap)
}

fn reject_get_without_collections(q: &Query) -> Result<(), QueryError> {
    fn expr_has_get(e: &Expr) -> bool {
        match e {
            Expr::Method {
                name,
                receiver,
                args,
            } => {
                if name == "get" {
                    return true;
                }
                expr_has_get(receiver) || args.iter().any(expr_has_get)
            }
            Expr::Attr(_) | Expr::Lit(_) => false,
            Expr::Binary { lhs, rhs, .. } => expr_has_get(lhs) || expr_has_get(rhs),
            Expr::Unary { arg, .. } => expr_has_get(arg),
            Expr::Aggregate { arg, .. } => {
                use crate::query::ast::SelectItem;
                if let SelectItem::Expr(e) = arg.as_ref() {
                    expr_has_get(e)
                } else {
                    false
                }
            }
            Expr::Case { branches, else_ } => {
                branches.iter().any(|(_, ex)| expr_has_get(ex))
                    || else_.as_deref().is_some_and(expr_has_get)
            }
            Expr::Coalesce(_) | Expr::NullIf { lhs: _, rhs: _ } => false,
            _ => false,
        }
    }
    fn item_has_get(item: &crate::query::ast::SelectItem) -> bool {
        match item {
            crate::query::ast::SelectItem::Expr(e) => expr_has_get(e),
            _ => false,
        }
    }
    if q.select.iter().any(item_has_get) || q.where_.as_ref().is_some_and(pred_has_get) {
        return Err(QueryError(
            "get(n) is only available in --collections mode; \
             re-run with --collections or dereference the backing array field directly"
                .into(),
        ));
    }
    Ok(())
}

fn pred_has_get(p: &crate::query::ast::Predicate) -> bool {
    use crate::query::ast::Predicate;
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => pred_has_get(a) || pred_has_get(b),
        Predicate::Not(a) => pred_has_get(a),
        Predicate::Compare { lhs, rhs, .. } => expr_pred_has_get(lhs) || expr_pred_has_get(rhs),
        _ => false,
    }
}

fn expr_pred_has_get(e: &Expr) -> bool {
    match e {
        Expr::Method {
            name,
            receiver,
            args,
        } => name == "get" || expr_pred_has_get(receiver) || args.iter().any(expr_pred_has_get),
        Expr::Binary { lhs, rhs, .. } => expr_pred_has_get(lhs) || expr_pred_has_get(rhs),
        Expr::Unary { arg, .. } => expr_pred_has_get(arg),
        _ => false,
    }
}

/// Scan-time row cap for a query with an optional OFFSET.
/// When OFFSET is present the scan must collect `limit + offset` rows so
/// the post-scan drain can skip the first `offset` rows and still deliver
/// `limit` results. Uses saturating_add to avoid overflow.
fn scan_limit(q: &Query) -> Option<u64> {
    match (q.limit, q.offset) {
        (Some(lim), Some(off)) => Some(lim.saturating_add(off)),
        (Some(lim), None) => Some(lim),
        (None, _) => None,
    }
}

/// True if any projected item is an aggregate (recursively, so `COUNT(SUM(x))`
/// counts). Used to reject aggregates inside UNION arms.
fn select_has_aggregate(select: &[SelectItem]) -> bool {
    select.iter().any(item_is_aggregate)
}
fn item_is_aggregate(it: &SelectItem) -> bool {
    matches!(it, SelectItem::Aggregate { .. })
}

/// Returns a human-readable display name for a SELECT item, used in GROUP BY
/// validation error messages to identify the offending column.
fn select_item_display_name(it: &SelectItem) -> String {
    match it {
        SelectItem::Attr(a) => attr_display_name(a),
        SelectItem::Expr(e) => expr_display_name(e),
        SelectItem::Star => "*".into(),
        SelectItem::Aggregate { func, .. } => format!("{func:?}(...)"),
        SelectItem::Path { .. } => "path(...)".into(),
        SelectItem::ToString(_) => "toString(...)".into(),
        SelectItem::Jsonify { .. } => "jsonify(...)".into(),
        SelectItem::Window { func, .. } => match func {
            crate::query::ast::WindowFunc::RowNumber => "ROW_NUMBER()".into(),
            crate::query::ast::WindowFunc::Rank => "RANK()".into(),
            crate::query::ast::WindowFunc::DenseRank => "DENSE_RANK()".into(),
            crate::query::ast::WindowFunc::Lag { .. } => "LAG(...)".into(),
            crate::query::ast::WindowFunc::Lead { .. } => "LEAD(...)".into(),
        },
    }
}

fn attr_display_name(a: &Attr) -> String {
    match a {
        Attr::ObjectId => "@objectId".into(),
        Attr::ObjectAddress => "@objectAddress".into(),
        Attr::UsedHeapSize => "@usedHeapSize".into(),
        Attr::RetainedHeapSize => "@retainedHeapSize".into(),
        Attr::DisplayName => "@displayName".into(),
        Attr::Length => "@length".into(),
        Attr::Inbounds => "@inbounds".into(),
        Attr::Outbounds => "@outbounds".into(),
        Attr::ClassOf => "classof(...)".into(),
        Attr::Field(name) => name.clone(),
        Attr::RefPath { hops, tail, .. } => {
            let mut s = hops.join(".");
            s.push('.');
            s.push_str(&attr_display_name(tail));
            s
        }
        _ => format!("{a:?}"),
    }
}

fn expr_display_name(e: &Expr) -> String {
    match e {
        Expr::Attr(a) => attr_display_name(a),
        Expr::Lit(v) => format!("{v:?}"),
        Expr::Binary { op, lhs, rhs } => {
            format!(
                "({} {:?} {})",
                expr_display_name(lhs),
                op,
                expr_display_name(rhs)
            )
        }
        Expr::Unary { op, arg } => format!("{op:?}({})", expr_display_name(arg)),
        Expr::Method { name, .. } => format!("{name}(...)"),
        Expr::Aggregate { func, .. } => format!("{func:?}(...)"),
        Expr::Case { .. } => "CASE".to_string(),
        Expr::Coalesce(_) => "COALESCE".to_string(),
        Expr::NullIf { .. } => "NULLIF".to_string(),
        Expr::Cast { target, .. } => format!("CAST(AS {target:?})"),
    }
}

/// Visit every `Attr` leaf in an `Expr` tree (in-order), calling `f` on each.
fn expr_for_each_attr(e: &Expr, f: &mut impl FnMut(&Attr)) {
    match e {
        Expr::Attr(a) => {
            f(a);
            // `toHex(inner)` carries a nested Expr whose attr leaves (e.g.
            // `@objectAddress` in `toHex(@objectAddress)`) must be discovered for
            // phase/field/need analysis, so recurse into it.
            if let Attr::ToHex(inner) = a {
                expr_for_each_attr(inner, f);
            }
            // `ArrayIndex`/`ArraySlice` carry index/start/end expressions that
            // may themselves reference attrs; recurse into them.
            if let Attr::ArrayIndex { base, index } = a {
                expr_for_each_attr(index, f);
                // Also visit the base attr itself.
                f(base);
            }
            if let Attr::ArraySlice { base, start, end } = a {
                if let Some(s) = start {
                    expr_for_each_attr(s, f);
                }
                if let Some(e) = end {
                    expr_for_each_attr(e, f);
                }
                f(base);
            }
        }
        Expr::Lit(_) => {}
        Expr::Binary { lhs, rhs, .. } => {
            expr_for_each_attr(lhs, f);
            expr_for_each_attr(rhs, f);
        }
        Expr::Unary { arg, .. } => expr_for_each_attr(arg, f),
        Expr::Method { receiver, args, .. } => {
            // D2 fills this
            expr_for_each_attr(receiver, f);
            for a in args {
                expr_for_each_attr(a, f);
            }
        }
        Expr::Aggregate { .. } => {} // no Attr leaves in aggregate position
        Expr::Case { branches, else_ } => {
            for (pred, then_expr) in branches {
                pred_for_each_attr(pred, f);
                expr_for_each_attr(then_expr, f);
            }
            if let Some(e) = else_ {
                expr_for_each_attr(e, f);
            }
        }
        Expr::Coalesce(args) => {
            for arg in args {
                expr_for_each_attr(arg, f);
            }
        }
        Expr::NullIf { lhs, rhs } => {
            expr_for_each_attr(lhs, f);
            expr_for_each_attr(rhs, f);
        }
        Expr::Cast { expr, .. } => {
            expr_for_each_attr(expr, f);
        }
    }
}
fn expr_any_attr(e: &Expr, pred: impl Fn(&Attr) -> bool) -> bool {
    let mut found = false;
    expr_for_each_attr(e, &mut |a| {
        if pred(a) {
            found = true;
        }
    });
    found
}

fn pred_any_attr(p: &Predicate, pred: impl Fn(&Attr) -> bool) -> bool {
    let mut found = false;
    pred_for_each_attr(p, &mut |a| {
        if pred(a) {
            found = true;
        }
    });
    found
}

/// Returns true if the expression tree contains an `Expr::Method` node whose
/// name is `"contains"` or `"toString"`. These methods require the string-values
/// side table (`needs.string_values`) to be armed so their string context is
/// available in the late (P2) window.
fn expr_has_string_method(e: &Expr) -> bool {
    match e {
        Expr::Method {
            name,
            receiver,
            args,
        } => {
            if name == "contains" || name == "toString" || name == "length" {
                return true;
            }
            if expr_has_string_method(receiver) {
                return true;
            }
            args.iter().any(expr_has_string_method)
        }
        Expr::Attr(_) | Expr::Lit(_) => false,
        Expr::Binary { lhs, rhs, .. } => expr_has_string_method(lhs) || expr_has_string_method(rhs),
        Expr::Unary { arg, .. } => expr_has_string_method(arg),
        Expr::Aggregate { .. } => false,
        Expr::Case { branches, else_ } => {
            branches.iter().any(|(_, ex)| expr_has_string_method(ex))
                || else_.as_ref().is_some_and(|e| expr_has_string_method(e))
        }
        Expr::Coalesce(args) => args.iter().any(expr_has_string_method),
        Expr::NullIf { lhs, rhs } => expr_has_string_method(lhs) || expr_has_string_method(rhs),
        Expr::Cast { expr, .. } => expr_has_string_method(expr),
    }
}

fn expr_has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Attr(_) | Expr::Lit(_) => false,
        Expr::Method { receiver, args, .. } => {
            expr_has_aggregate(receiver) || args.iter().any(expr_has_aggregate)
        }
        Expr::Binary { lhs, rhs, .. } => expr_has_aggregate(lhs) || expr_has_aggregate(rhs),
        Expr::Unary { arg, .. } => expr_has_aggregate(arg),
        Expr::Case { branches, else_ } => {
            branches.iter().any(|(_, ex)| expr_has_aggregate(ex))
                || else_.as_ref().is_some_and(|e| expr_has_aggregate(e))
        }
        Expr::Coalesce(args) => args.iter().any(expr_has_aggregate),
        Expr::NullIf { lhs, rhs } => expr_has_aggregate(lhs) || expr_has_aggregate(rhs),
        Expr::Cast { expr, .. } => expr_has_aggregate(expr),
    }
}

/// True if the expression tree contains any method call (`s.length()`, ...). The
/// scan cannot evaluate those (they need decoded values), so a NULL it computes
/// for such an expression is "not known yet", not a real NULL.
pub(crate) fn expr_has_method(e: &Expr) -> bool {
    match e {
        Expr::Method { .. } => true,
        Expr::Attr(_) | Expr::Lit(_) | Expr::Aggregate { .. } => false,
        Expr::Binary { lhs, rhs, .. } => expr_has_method(lhs) || expr_has_method(rhs),
        Expr::Unary { arg, .. } => expr_has_method(arg),
        Expr::Case { branches, else_ } => {
            branches.iter().any(|(_, ex)| expr_has_method(ex))
                || else_.as_ref().is_some_and(|e| expr_has_method(e))
        }
        Expr::Coalesce(args) => args.iter().any(expr_has_method),
        Expr::NullIf { lhs, rhs } => expr_has_method(lhs) || expr_has_method(rhs),
        Expr::Cast { expr, .. } => expr_has_method(expr),
    }
}

/// Returns true if the expression tree contains a `get(n)` method call.
/// Used to set `needs.array_index` so the P2 late window is armed.
fn expr_has_get_method(e: &Expr) -> bool {
    match e {
        Expr::Method {
            name,
            receiver,
            args,
        } => name == "get" || expr_has_get_method(receiver) || args.iter().any(expr_has_get_method),
        Expr::Attr(_) | Expr::Lit(_) => false,
        Expr::Binary { lhs, rhs, .. } => expr_has_get_method(lhs) || expr_has_get_method(rhs),
        Expr::Unary { arg, .. } => expr_has_get_method(arg),
        Expr::Aggregate { .. } => false,
        Expr::Case { branches, else_ } => {
            branches.iter().any(|(_, ex)| expr_has_get_method(ex))
                || else_.as_ref().is_some_and(|e| expr_has_get_method(e))
        }
        Expr::Coalesce(args) => args.iter().any(expr_has_get_method),
        Expr::NullIf { lhs, rhs } => expr_has_get_method(lhs) || expr_has_get_method(rhs),
        Expr::Cast { expr, .. } => expr_has_get_method(expr),
    }
}

/// Visit every `Attr` leaf reachable from a `Predicate` tree, calling `f` on
/// each. Used by `expr_for_each_attr`'s `Expr::Case` arm to recurse into WHEN
/// conditions.
fn pred_for_each_attr(p: &Predicate, f: &mut impl FnMut(&Attr)) {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_for_each_attr(a, f);
            pred_for_each_attr(b, f);
        }
        Predicate::Not(a) => pred_for_each_attr(a, f),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_for_each_attr(lhs, f);
            expr_for_each_attr(rhs, f);
        }
        Predicate::InstanceOf(_) => {}
        Predicate::InSubquery { lhs, .. } => f(lhs),
        // EXISTS inner is a standalone query; it carries no outer attrs to walk.
        Predicate::Exists { .. } => {}
        Predicate::Bool(_) => {}
    }
}

/// Reject any `receiver.method(args)` whose method name is not in
/// [`crate::query::parse::METHODS`]. A scan-time `QueryValue` cannot carry an
/// error, so unsupported/unknown method names must be caught here at plan time
/// with an actionable message. `get` is deliberately absent from `METHODS`, so
/// indexed object-array element access is rejected with an array-access hint.
fn reject_unsupported_methods(q: &Query) -> Result<(), QueryError> {
    let mut bad: Option<String> = None;
    let mut arity_err: Option<String> = None;
    let mut type_err: Option<String> = None;
    let mut check = |name: &str, receiver: &Expr, args: &[Expr]| {
        let arg_count = args.len();
        // A constant of the wrong type can never work (`upper(5)`,
        // `substr(s, "a")`): reject it instead of silently evaluating to NULL.
        if type_err.is_none() {
            let lit_kind = |e: &Expr| match e {
                Expr::Lit(Value::Int(_)) => Some("integer"),
                Expr::Lit(Value::Float(_)) => Some("float"),
                Expr::Lit(Value::Bool(_)) => Some("boolean"),
                Expr::Lit(Value::Str(_)) => Some("string"),
                _ => None,
            };
            let str_recv = matches!(
                name,
                "lower" | "upper" | "trim" | "ltrim" | "rtrim" | "strlen" | "substr" | "replace"
            );
            if str_recv {
                if let Some(k) = lit_kind(receiver).filter(|k| *k != "string") {
                    type_err = Some(format!(
                        "string function `{name}()` needs a string operand but got the {k} constant"
                    ));
                }
            }
            let want: Option<(&str, &[usize])> = match name {
                "substr" => Some(("integer", &[0usize, 1][..])),
                "replace" => Some(("string", &[0usize, 1][..])),
                _ => None,
            };
            if let Some((ty, positions)) = want {
                for &p in positions {
                    if let Some(k) = args.get(p).and_then(lit_kind).filter(|k| *k != ty) {
                        type_err = Some(format!(
                            "argument {} of `{name}()` must be {ty}, got the {k} constant",
                            p + 1
                        ));
                    }
                }
            }
        }
        if !crate::query::parse::METHODS.contains(&name) {
            if bad.is_none() {
                bad = Some(name.to_string());
            }
            return;
        }
        // Validate argument count (OQL-36).
        let expected: Option<std::ops::RangeInclusive<usize>> = match name {
            // Zero-argument methods:
            "length"
            | "size"
            | "toString"
            | "getName"
            | "getObjectAddress"
            | "getObjectId"
            | "getUsedHeapSize"
            | "getRetainedHeapSize"
            | "getClazz"
            | "intValue"
            | "longValue"
            | "shortValue"
            | "byteValue"
            | "floatValue"
            | "doubleValue"
            | "booleanValue"
            | "charValue"
            | "lower"
            | "upper"
            | "trim"
            | "ltrim"
            | "rtrim"
            | "strlen"
            | "getKey"
            | "getValue" => Some(0..=0),
            // One-argument methods:
            "equals" | "contains" | "get" | "startsWith" | "endsWith" => Some(1..=1),
            // substr: 1 or 2 args (start, optional length):
            "substr" => Some(1..=2),
            // concat/replace: 1+ or exactly 2 args respectively:
            "replace" => Some(2..=2),
            "concat" => Some(1..=usize::MAX),
            _ => None,
        };
        if let Some(range) = expected {
            if !range.contains(&arg_count) && arity_err.is_none() {
                let min = *range.start();
                let max = *range.end();
                if min == max {
                    arity_err = Some(format!(
                        "method `{name}()` expects {min} argument(s) but got {arg_count}"
                    ));
                } else if max == usize::MAX {
                    arity_err = Some(format!(
                        "method `{name}()` expects at least {min} argument(s) but got {arg_count}"
                    ));
                } else {
                    arity_err = Some(format!(
                        "method `{name}()` expects {min}–{max} argument(s) but got {arg_count}"
                    ));
                }
            }
        }
    };
    // We need the full Expr tree to check args. Walk manually.
    for item in &q.select {
        check_method_arity_in_select_item(item, &mut check);
    }
    if let Some(pred) = &q.where_ {
        check_method_arity_in_pred(pred, &mut check);
    }
    if let Some(ob) = &q.order_by {
        for (key, _dir) in &ob.keys {
            if let crate::query::ast::Expr::Attr(crate::query::ast::Attr::ToHex(inner)) = key {
                check_method_arity_in_expr(inner, &mut check);
            } else {
                check_method_arity_in_expr(key, &mut check);
            }
        }
    }
    if let Some(name) = bad {
        let supported = crate::query::parse::METHODS.join(", ");
        return Err(QueryError(format!(
            "method `{name}()` requires a live JVM and is not available in static \
             heap analysis. Supported methods: {supported}. For indexed array-element \
             access, dereference the backing field directly (e.g. `a.elementData` for \
             a list, then a field/scalar tail on that array)."
        )));
    }
    if let Some(msg) = arity_err {
        return Err(QueryError(msg));
    }
    if let Some(msg) = type_err {
        return Err(QueryError(msg));
    }
    Ok(())
}

fn check_method_arity_in_expr(e: &Expr, check: &mut impl FnMut(&str, &Expr, &[Expr])) {
    match e {
        Expr::Method {
            receiver,
            name,
            args,
        } => {
            check(name.as_str(), receiver, args.as_slice());
            check_method_arity_in_expr(receiver, check);
            for a in args {
                check_method_arity_in_expr(a, check);
            }
        }
        Expr::Binary { lhs, rhs, .. } => {
            check_method_arity_in_expr(lhs, check);
            check_method_arity_in_expr(rhs, check);
        }
        Expr::Unary { arg, .. } => check_method_arity_in_expr(arg, check),
        Expr::Case { branches, else_ } => {
            for (_, ex) in branches {
                check_method_arity_in_expr(ex, check);
            }
            if let Some(e) = else_ {
                check_method_arity_in_expr(e, check);
            }
        }
        Expr::Coalesce(args) => {
            for a in args {
                check_method_arity_in_expr(a, check);
            }
        }
        Expr::NullIf { lhs, rhs } => {
            check_method_arity_in_expr(lhs, check);
            check_method_arity_in_expr(rhs, check);
        }
        Expr::Cast { expr, .. } => check_method_arity_in_expr(expr, check),
        Expr::Attr(_) | Expr::Lit(_) | Expr::Aggregate { .. } => {}
    }
}

fn check_method_arity_in_select_item(
    item: &SelectItem,
    check: &mut impl FnMut(&str, &Expr, &[Expr]),
) {
    use crate::query::ast::SelectItem as SI;
    match item {
        SI::Expr(e) => check_method_arity_in_expr(e, check),
        SI::Attr(Attr::ToHex(e)) => check_method_arity_in_expr(e, check),
        SI::Aggregate { arg, filter, .. } => {
            check_method_arity_in_select_item(arg, check);
            if let Some(pred) = filter {
                check_method_arity_in_pred(pred, check);
            }
        }
        _ => {}
    }
}

fn check_method_arity_in_pred(pred: &Predicate, check: &mut impl FnMut(&str, &Expr, &[Expr])) {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            check_method_arity_in_pred(a, check);
            check_method_arity_in_pred(b, check);
        }
        Predicate::Not(a) => check_method_arity_in_pred(a, check),
        Predicate::Compare { lhs, rhs, .. } => {
            check_method_arity_in_expr(lhs, check);
            check_method_arity_in_expr(rhs, check);
        }
        Predicate::InstanceOf(_)
        | Predicate::InSubquery { .. }
        | Predicate::Exists { .. }
        | Predicate::Bool(_) => {}
    }
}

/// Rewrite `Attr::ValueArray` in an `Attr` node to a 1-hop `RefPath` that
/// follows the `value` field (projection-only role). This is the canonical
/// lowering: `@valueArray` means "the object's `.value` field" — a forward
/// reference to the backing byte/char array. The resulting `RefPath` is
/// handled by the RefWalk machinery in the P2 late window.
fn rewrite_value_array_attr(a: Attr) -> Attr {
    match a {
        Attr::ValueArray => Attr::RefPath {
            hops: vec!["value".to_string()],
            tail: Box::new(Attr::ObjectAddress),
            role: RefRole::ProjectionOnly,
        },
        Attr::RefPath { hops, tail, role } => Attr::RefPath {
            hops,
            tail: Box::new(rewrite_value_array_attr(*tail)),
            role,
        },
        Attr::ToHex(inner) => Attr::ToHex(Box::new(rewrite_value_array_expr(*inner))),
        Attr::ArrayIndex { base, index } => Attr::ArrayIndex {
            base: Box::new(rewrite_value_array_attr(*base)),
            index: Box::new(rewrite_value_array_expr(*index)),
        },
        Attr::ArraySlice { base, start, end } => Attr::ArraySlice {
            base: Box::new(rewrite_value_array_attr(*base)),
            start: start.map(|e| Box::new(rewrite_value_array_expr(*e))),
            end: end.map(|e| Box::new(rewrite_value_array_expr(*e))),
        },
        other => other,
    }
}

fn rewrite_value_array_expr(e: Expr) -> Expr {
    match e {
        Expr::Attr(a) => Expr::Attr(rewrite_value_array_attr(a)),
        Expr::Lit(_) => e,
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op,
            lhs: Box::new(rewrite_value_array_expr(*lhs)),
            rhs: Box::new(rewrite_value_array_expr(*rhs)),
        },
        Expr::Unary { op, arg } => Expr::Unary {
            op,
            arg: Box::new(rewrite_value_array_expr(*arg)),
        },
        Expr::Method {
            receiver,
            name,
            args,
        } => Expr::Method {
            receiver: Box::new(rewrite_value_array_expr(*receiver)),
            name,
            args: args.into_iter().map(rewrite_value_array_expr).collect(),
        },
        Expr::Aggregate { func, arg } => Expr::Aggregate { func, arg },
        Expr::Case { branches, else_ } => Expr::Case {
            branches: branches
                .into_iter()
                .map(|(p, ex)| (rewrite_value_array_pred(p), rewrite_value_array_expr(ex)))
                .collect(),
            else_: else_.map(|e| Box::new(rewrite_value_array_expr(*e))),
        },
        Expr::Coalesce(args) => {
            Expr::Coalesce(args.into_iter().map(rewrite_value_array_expr).collect())
        }
        Expr::NullIf { lhs, rhs } => Expr::NullIf {
            lhs: Box::new(rewrite_value_array_expr(*lhs)),
            rhs: Box::new(rewrite_value_array_expr(*rhs)),
        },
        Expr::Cast { expr, target } => Expr::Cast {
            expr: Box::new(rewrite_value_array_expr(*expr)),
            target,
        },
    }
}

fn rewrite_value_array_select_item(item: SelectItem) -> SelectItem {
    match item {
        SelectItem::Attr(a) => SelectItem::Attr(rewrite_value_array_attr(a)),
        SelectItem::Aggregate { func, arg, filter } => SelectItem::Aggregate {
            func,
            arg: Box::new(rewrite_value_array_select_item(*arg)),
            filter,
        },
        SelectItem::Expr(e) => SelectItem::Expr(Box::new(rewrite_value_array_expr(*e))),
        other => other,
    }
}

fn rewrite_value_array_pred(p: Predicate) -> Predicate {
    match p {
        Predicate::And(a, b) => Predicate::And(
            Box::new(rewrite_value_array_pred(*a)),
            Box::new(rewrite_value_array_pred(*b)),
        ),
        Predicate::Or(a, b) => Predicate::Or(
            Box::new(rewrite_value_array_pred(*a)),
            Box::new(rewrite_value_array_pred(*b)),
        ),
        Predicate::Not(a) => Predicate::Not(Box::new(rewrite_value_array_pred(*a))),
        Predicate::Compare { lhs, op, rhs } => Predicate::Compare {
            lhs: rewrite_value_array_expr(lhs),
            op,
            rhs: rewrite_value_array_expr(rhs),
        },
        other => other,
    }
}

/// Lower `@valueArray` in all SELECT items, WHERE predicates, and GROUP BY
/// expressions to a 1-hop `RefPath { hops: ["value"], tail: ObjectAddress,
/// role: ProjectionOnly }`. The RefWalk machinery in the P2 window then
/// resolves the hop transparently.
fn rewrite_value_array_in_query(mut q: Query) -> Query {
    q.select = q
        .select
        .into_iter()
        .map(rewrite_value_array_select_item)
        .collect();
    q.where_ = q.where_.map(rewrite_value_array_pred);
    q.group_by = q
        .group_by
        .into_iter()
        .map(rewrite_value_array_expr)
        .collect();
    q
}

/// Returns true if `Attr::ReferenceArray` appears anywhere in a `SelectItem`.
fn select_item_has_reference_array(item: &SelectItem) -> bool {
    match item {
        SelectItem::Attr(Attr::ReferenceArray) => true,
        SelectItem::Aggregate { arg, .. } => select_item_has_reference_array(arg),
        SelectItem::Expr(e) => expr_any_attr(e, |a| matches!(a, Attr::ReferenceArray)),
        _ => false,
    }
}

/// Returns true if `Attr::ReferenceArray` appears anywhere in a predicate tree.
fn pred_has_reference_array(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_has_reference_array(a) || pred_has_reference_array(b)
        }
        Predicate::Not(a) => pred_has_reference_array(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| matches!(a, Attr::ReferenceArray))
                || expr_any_attr(rhs, |a| matches!(a, Attr::ReferenceArray))
        }
        _ => false,
    }
}

/// Reject `@referenceArray` used against an instance-class FROM. Array types
/// have class names ending in `[]`; everything else is an instance. For regex /
/// glob FROM sources the concrete class is unknown at plan time so the check is
/// skipped (the executor will project Null, which is acceptable parity for now).
fn reject_reference_array_on_instance(q: &Query) -> Result<(), QueryError> {
    let class_name = q.from.class_name();
    // Skip check for: subqueries (empty class name), glob patterns, regex FROM
    // (is_regex), and known array types (ending in `[]`).
    if class_name.is_empty()
        || class_name.contains('*')
        || class_name.ends_with("[]")
        || q.from.class_spec().is_some_and(|s| s.is_regex)
    {
        return Ok(());
    }
    let has_ref_array = q.select.iter().any(select_item_has_reference_array)
        || q.where_.as_ref().is_some_and(pred_has_reference_array);
    if has_ref_array {
        return Err(QueryError(
            "@referenceArray on an instance object is not supported; \
             dereference the backing field directly \
             (e.g. x.elementData for ArrayList, x.value for String)"
                .into(),
        ));
    }
    Ok(())
}

/// Visit every `Attr` reachable from a query's own clauses (SELECT list incl.
/// aggregate arguments / FILTERs / window keys, WHERE, GROUP BY, HAVING, ORDER BY).
fn query_each_attr(q: &Query, f: &mut impl FnMut(&Attr)) {
    fn item(it: &SelectItem, f: &mut dyn FnMut(&Attr)) {
        match it {
            SelectItem::Attr(a) => f(a),
            SelectItem::Aggregate { arg, filter, .. } => {
                item(arg, f);
                if let Some(p) = filter {
                    pred_for_each_attr(p, &mut |a| f(a));
                }
            }
            SelectItem::Expr(e) => expr_for_each_attr(e, &mut |a| f(a)),
            SelectItem::Window { arg, over, .. } => {
                if let Some(e) = arg {
                    expr_for_each_attr(e, &mut |a| f(a));
                }
                for e in &over.partition_by {
                    expr_for_each_attr(e, &mut |a| f(a));
                }
                for (e, _) in &over.order_by {
                    expr_for_each_attr(e, &mut |a| f(a));
                }
            }
            _ => {}
        }
    }
    for it in &q.select {
        item(it, f);
    }
    if let Some(p) = &q.where_ {
        pred_for_each_attr(p, f);
    }
    for e in &q.group_by {
        expr_for_each_attr(e, f);
    }
    if let Some(p) = &q.having {
        pred_for_each_attr(p, f);
    }
    if let Some(ob) = &q.order_by {
        for (e, _) in &ob.keys {
            expr_for_each_attr(e, f);
        }
    }
}

/// A derived table (`(VALUES ..) AS v(a, b)` / `(SELECT a, b FROM ..) t`) has a
/// fixed column list: `v.foo` / `t.foo` for a column it does not declare used to
/// read silently as NULL. Reject it with the declared columns listed. Skipped
/// when JOINs add columns, or when the inner SELECT is `*` / has dotted names
/// (its shape is not known here).
fn validate_derived_columns(q: &Query) -> Result<(), QueryError> {
    if !q.joins.is_empty() {
        return Ok(());
    }
    let (cols, alias, what): (Vec<String>, String, &str) = match &q.from {
        FromSource::Values { columns, alias, .. } => (columns.clone(), alias.clone(), "VALUES"),
        FromSource::Subquery(inner) => {
            if !inner.union_branches.is_empty()
                || inner.select.iter().any(|s| {
                    matches!(
                        s,
                        SelectItem::Star | SelectItem::Path { .. } | SelectItem::Jsonify { .. }
                    )
                })
            {
                return Ok(());
            }
            let cols: Vec<String> = crate::query::execute::query_columns(inner)
                .into_iter()
                .map(|c| c.name)
                .collect();
            if cols.iter().any(|c| c.contains('.') || c.starts_with('@')) {
                return Ok(());
            }
            (cols, q.alias.clone().unwrap_or_default(), "subquery")
        }
        _ => return Ok(()),
    };
    let own_aliases: Vec<&str> = q
        .select_aliases
        .iter()
        .flatten()
        .map(|s| s.as_str())
        .collect();
    let known = |c: &str| {
        cols.iter().any(|x| x.eq_ignore_ascii_case(c))
            || own_aliases.iter().any(|x| x.eq_ignore_ascii_case(c))
            || c.starts_with('@')
            || crate::query::parse::is_hidden_key(c)
    };
    let mut bad: Option<String> = None;
    query_each_attr(q, &mut |a| {
        let col = match a {
            Attr::Field(n) if !n.contains('.') => Some(n.as_str()),
            Attr::RefPath { hops, tail, .. }
                if hops.len() == 1 && !alias.is_empty() && hops[0] == alias =>
            {
                match tail.as_ref() {
                    Attr::Field(n) => Some(n.as_str()),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(c) = col {
            if bad.is_none() && !known(c) {
                bad = Some(c.to_string());
            }
        }
    });
    match bad {
        Some(c) => Err(QueryError(format!(
            "unknown column `{c}` on {what} table{}; available columns: {}",
            if alias.is_empty() {
                String::new()
            } else {
                format!(" `{alias}`")
            },
            cols.join(", ")
        ))),
        None => Ok(()),
    }
}

fn plan_single(q: &Query, depth_cap: usize) -> Result<QueryPlan, QueryError> {
    // Lower @valueArray to a 1-hop RefPath before any planning so all
    // downstream logic (needs analysis, refwalk op emission) sees it as a
    // standard RefPath and handles it for free.
    let q_owned = rewrite_value_array_in_query(q.clone());
    let q = &q_owned;
    validate_derived_columns(q)?;

    // VALUES inline table: executed without any heap scan.
    // Return a stub plan; `run_single_dump` (and `run_oql_escalated`) short-circuit
    // on `FromSource::Values` before the scan even starts.
    if let FromSource::Values { columns, .. } = &q.from {
        let select_arity = if q.select.len() == 1 && matches!(q.select[0], SelectItem::Star) {
            columns.len()
        } else {
            q.select.len()
        };
        return Ok(QueryPlan {
            kind: StageKind::SingleScan,
            needs: QueryNeeds::default(),
            where_terms: Vec::new(),
            finalize_at: Phase::P1,
            carry: CarryLayout::IndexOnly,
            late_ops: Vec::new(),
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: plan_joins(q)?,
        });
    }

    // FROM virtual table (`__classes__` / `__gc_roots__` / `__threads__`):
    // rows are materialized post-scan from pipeline data — no per-object scan.
    // Returns a VirtualTable plan; pass2 arms no executor for it and pushes the
    // materialized result itself (see pass2's virtual-table push).
    if let FromSource::VirtualTable { name, .. } = &q.from {
        validate_virtual_table_query(q, name)?;
        let select_arity = if q.select.len() == 1 && matches!(q.select[0], SelectItem::Star) {
            crate::query::vtable::arity(name).unwrap_or(q.select.len())
        } else {
            q.select.len()
        };
        return Ok(QueryPlan {
            kind: StageKind::VirtualTable,
            needs: QueryNeeds::default(),
            where_terms: Vec::new(),
            finalize_at: Phase::P1,
            carry: CarryLayout::IndexOnly,
            late_ops: Vec::new(),
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: Vec::new(),
        });
    }

    // Subqueries (FROM (...) and WHERE ... IN (...)) must be non-correlated:
    // the inner query may not reference an alias bound by the outer query.
    let outer_aliases: Vec<String> = q.alias.iter().cloned().collect();
    if let Some(inner) = q.from.as_subquery() {
        reject_if_correlated(inner, &outer_aliases)?;
    }
    if let Some(pred) = &q.where_ {
        reject_in_subqueries_if_correlated(pred, &outer_aliases)?;
    }

    // Reject unsupported / non-emulable `receiver.method(args)` calls up front:
    // a scan-time value cannot return an error, so unknown method names are
    // caught here with an actionable message (before any heavy planning).
    reject_unsupported_methods(q)?;

    // Reject `@referenceArray` used on an instance-class FROM (not an array type).
    // `@referenceArray` is only meaningful on array objects (class name ends with
    // `[]`). On instances it has no defined semantics; tell the user to dereference
    // the backing field directly instead. Skip the check for regex/glob FROM sources
    // since the concrete class is unknown at plan time.
    reject_reference_array_on_instance(q)?;

    // Validate a quoted-regex FROM target once, at plan time, so a bad regex is
    // an ACTIONABLE error here rather than a silent no-match (or per-row panic)
    // during the scan. The compiled regex is discarded; the executor / histogram
    // recompile the (now known-good) pattern once per query, never per object.
    if let Some(spec) = q.from.class_spec() {
        crate::query::execute::compile_from_regex(spec)?;
    }

    // Validate every `LIKE`/`NOT LIKE` RHS regex once, at plan time, so a bad
    // pattern is an ACTIONABLE error here rather than a silent no-match (or
    // per-row panic) during the scan. The compiled map is discarded; the executor
    // recompiles the (now known-good) patterns once per query, never per object.
    crate::query::execute::compile_like_regexes(q)?;

    // Plan any subqueries. A FROM-subquery is semi-joined by object identity, so
    // its inner must project whole objects; an IN-subquery is matched by address,
    // so its inner must project a single `@objectAddress` column. Both are run as
    // their own scan slots by the driver (see run.rs) and applied to the outer.
    let from_subplan = match q.from.as_subquery() {
        Some(inner) => {
            enforce_from_subquery_projection(inner)?;
            let inner_plan = plan_query(inner, depth_cap)?;
            if plan_has_subqueries(&inner_plan) {
                return Err(QueryError(
                    "nested subqueries are not supported: the inner query of FROM (<subquery>) \
                     must not itself contain IN, EXISTS, or FROM (<subquery>) clauses"
                        .into(),
                ));
            }
            reject_virtual_table_inner(&inner_plan, "FROM (<subquery>)")?;
            Some(Box::new(inner_plan))
        }
        None => None,
    };
    let mut in_subplans = Vec::new();
    if let Some(pred) = &q.where_ {
        collect_in_subplans(pred, &mut in_subplans, depth_cap)?;
    }
    let mut exists_subplans = Vec::new();
    if let Some(pred) = &q.where_ {
        collect_exists_subplans(pred, &mut exists_subplans, depth_cap)?;
    }
    // HAVING subqueries are registered like WHERE ones so the plan reports "has
    // subqueries" (warm / cached routing must not answer such a query itself);
    // the driver resolves them to literals before the scan (`run::resolve_...`).
    if let Some(pred) = &q.having {
        collect_in_subplans(pred, &mut in_subplans, depth_cap)?;
        collect_exists_subplans(pred, &mut exists_subplans, depth_cap)?;
    }

    // Hidden key columns (see `parse::hoist_hidden_keys`) are not part of the shape.
    let select_arity = q
        .select_aliases
        .iter()
        .filter(|a| a.as_deref().is_some_and(crate::query::parse::is_hidden_key))
        .count();
    let select_arity = q.select.len().saturating_sub(select_arity);
    let mut needs = QueryNeeds::default();
    let mut is_aggregate = false;

    for item in &q.select {
        match item {
            SelectItem::Aggregate { arg, filter, .. } => {
                is_aggregate = true;
                note_attr_need(arg, &mut needs)?;
                // OQL-25: collect needs and subqueries from aggregate FILTER predicates.
                if let Some(pred) = filter {
                    // The scan sees no decoded text of a referenced object, so a
                    // FILTER on `toString(x.field)` silently counted every row (or
                    // none): refuse it instead of answering wrongly. The retained
                    // late path evaluates it, so a `@retainedHeapSize` aggregate
                    // keeps working.
                    let uses_retained = q.select.iter().any(|it| {
                        matches!(it, SelectItem::Aggregate { arg, .. }
                            if matches!(arg.as_ref(), SelectItem::Attr(Attr::RetainedHeapSize)))
                    });
                    if !uses_retained
                        && matches!(q.from, crate::query::ast::FromSource::Class(_))
                        && !is_string_class_name(q.from.class_name())
                        && filter_reads_decoded_text(pred, q.alias.as_deref())
                    {
                        return Err(QueryError(
                            "an aggregate FILTER (WHERE ...) over toString(<field>) is not \
                             supported: the text of a referenced object is not available while \
                             the aggregate folds. Move the condition to WHERE (it applies to \
                             every aggregate), or aggregate over a subquery."
                                .into(),
                        ));
                    }
                    collect_pred_needs(pred, &mut needs)?;
                    collect_in_subplans(pred, &mut in_subplans, depth_cap)?;
                    collect_exists_subplans(pred, &mut exists_subplans, depth_cap)?;
                }
            }
            SelectItem::Star => {}
            SelectItem::Attr(a) => note_attr_need_attr(a, &mut needs),
            // path(a, b): handled below as a lone-select special-case (mirroring
            // @inbounds/@outbounds). A lone path select returns early; a mixed
            // select is rejected with an actionable error after the scan loop.
            // We do NOT note any scalar needs here — path emits object-ref rows
            // from the forward-reference graph, not instance fields.
            SelectItem::Path { .. } => {}
            // toString(s) needs the string-values side table (built post-scan).
            SelectItem::ToString(_) => {
                needs.string_values = true;
            }
            // jsonify(s) needs nothing from the scan: it projects the object as
            // an `ObjRef` and is expanded afterwards from the dump + offsets.bin
            // (see `crate::query::jsonify`). Leaving every need flag false is
            // deliberate — it is what keeps a jsonify query resident-only, so
            // the server serves it from the warm cache instead of re-scanning.
            SelectItem::Jsonify { .. } => {}
            SelectItem::Expr(e) => {
                expr_for_each_attr(e, &mut |a| note_attr_need_attr(a, &mut needs));
                // `contains` and `toString` method calls require the string-values
                // side table (decoded String text) to be available in the late window.
                if expr_has_string_method(e) {
                    needs.string_values = true;
                }
                // `get(n)` reads array element data via the array-index machinery.
                if expr_has_get_method(e) {
                    needs.array_index = true;
                }
            }
            // Window functions are post-processing; no scan-time needs to note here.
            // OQL-41: reject non-attribute LAG/LEAD args — only bare @attr is
            // evaluated per-row in apply_window_functions; expressions silently
            // return NULL (the executor resolves only Expr::Attr to a column index).
            // OQL-42: reject non-literal LAG/LEAD defaults for the same reason.
            SelectItem::Window { func, arg, .. } => match func {
                crate::query::ast::WindowFunc::Lag { default_val, .. }
                | crate::query::ast::WindowFunc::Lead { default_val, .. } => {
                    if let Some(arg_expr) = arg {
                        if !matches!(arg_expr.as_ref(), Expr::Attr(_)) {
                            return Err(QueryError(
                                "LAG/LEAD argument must be a bare attribute (e.g. @objectId, \
                                     fieldName); expression arguments are not supported"
                                    .into(),
                            ));
                        }
                    }
                    if let Some(default_expr) = default_val {
                        if !matches!(default_expr.as_ref(), Expr::Lit(_)) {
                            return Err(QueryError(
                                "LAG/LEAD default must be a literal constant (e.g. 0, \
                                     \"none\"); expression defaults are not supported"
                                    .into(),
                            ));
                        }
                    }
                }
                _ => {}
            },
        }
    }

    // `SELECT COUNT(*) FROM (<subquery>)` with no WHERE/HAVING/GROUP BY/ORDER BY:
    // the outer count equals the inner row count. Return a CountFromSubquery plan
    // so run.rs can short-circuit the outer heap scan entirely.
    if is_aggregate && from_subplan.is_some() {
        let is_pure_count_star = q.select.len() == 1
            && matches!(
                &q.select[0],
                SelectItem::Aggregate {
                    func: AggFunc::Count,
                    arg,
                    filter: None,
                } if matches!(arg.as_ref(), SelectItem::Star)
            )
            && q.where_.is_none()
            && q.having.is_none()
            && q.group_by.is_empty()
            && q.joins.is_empty()
            && q.order_by.is_none();
        if !is_pure_count_star && !crate::query::run::can_run_from_subquery_projected_rows(q) {
            return Err(QueryError(
                "aggregates over a FROM-subquery are not supported: an aggregate folds \
                 during the scan, before the subquery semi-join is applied, so the result \
                 would not reflect the subquery. Use SELECT COUNT(*) FROM (<subquery>) \
                 for a pure row count, or aggregate the inner query directly."
                    .into(),
            ));
        }
        // Pure COUNT(*) — short-circuit: no outer scan needed.
        if is_pure_count_star {
            return Ok(QueryPlan {
                kind: StageKind::CountFromSubquery,
                needs: QueryNeeds::default(),
                where_terms: Vec::new(),
                finalize_at: Phase::P1,
                carry: CarryLayout::IndexOnly,
                late_ops: Vec::new(),
                limit: scan_limit(q),
                scan_limit: None,
                order_sensitive: false,
                select_arity: 1,
                union_branches: Vec::new(),
                union_limit: None,
                from_subplan,
                in_subplans: Vec::new(),
                exists_subplans: Vec::new(),
                deferred_projections: Vec::new(),
                group_by_exprs: Vec::new(),
                having_terms: Vec::new(),
                intersect_branch_plans: Vec::new(),
                except_branch_plans: Vec::new(),
                join_plans: Vec::new(),
            });
        }
    }
    let mut where_terms = Vec::new();
    if let Some(pred) = &q.where_ {
        collect_pred_needs(pred, &mut needs)?;
        flatten_and(pred.clone(), &mut where_terms);
    }

    // --- GROUP BY / HAVING validation ---
    let has_group_by = !q.group_by.is_empty();

    // SQL/OQL aggregate semantics: if any aggregate appears in SELECT and there
    // is no GROUP BY, every SELECT item must itself be an aggregate.
    if is_aggregate && !has_group_by {
        if let Some(item) = q.select.iter().find(|it| !item_is_aggregate(it)) {
            let col_name = select_item_display_name(item);
            return Err(QueryError(format!(
                "non-aggregate column '{col_name}' in SELECT with aggregates requires GROUP BY \
                 (add it to GROUP BY or remove aggregate functions)"
            )));
        }
    }

    // HAVING without GROUP BY is invalid.
    if q.having.is_some() && !has_group_by {
        return Err(QueryError(
            "HAVING requires a GROUP BY clause — use WHERE to filter before aggregation, \
             or add a GROUP BY key"
                .into(),
        ));
    }

    // Validate: every non-aggregate SELECT item must appear in GROUP BY.
    if has_group_by {
        // GROUP BY <alias> where the alias names an aggregate/window column is
        // meaningless (and would otherwise read a nonexistent field => null key).
        for ge in &q.group_by {
            if let Expr::Attr(Attr::Field(name)) = ge {
                for (i, item) in q.select.iter().enumerate() {
                    let is_alias = q
                        .select_aliases
                        .get(i)
                        .and_then(|a| a.as_deref())
                        .is_some_and(|a| a == name);
                    if is_alias
                        && (item_is_aggregate(item) || matches!(item, SelectItem::Window { .. }))
                    {
                        return Err(QueryError(format!(
                            "GROUP BY `{name}` refers to an aggregate SELECT column; \
                             GROUP BY keys must be non-aggregate expressions"
                        )));
                    }
                }
            }
        }
        for (i, item) in q.select.iter().enumerate() {
            if item_is_aggregate(item) {
                continue;
            }
            // OQL-51: SELECT * is not meaningful in a grouped query.
            if matches!(item, SelectItem::Star) {
                return Err(QueryError(
                    "SELECT * is not supported in a grouped query; list columns explicitly \
                     (only GROUP BY keys and aggregates are valid in a grouped SELECT)"
                        .into(),
                ));
            }
            let item_as_expr: Option<Expr> = match item {
                SelectItem::Attr(a) => Some(Expr::Attr(a.clone())),
                SelectItem::Expr(e) => Some((**e).clone()),
                _ => None,
            };
            if let Some(item_expr) = item_as_expr {
                let in_group_by = q.group_by.iter().any(|ge| ge == &item_expr);
                let grouped_by_alias = q
                    .select_aliases
                    .get(i)
                    .and_then(|a| a.as_ref())
                    .map(|alias| {
                        q.group_by
                            .iter()
                            .any(|ge| matches!(ge, Expr::Attr(Attr::Field(name)) if name == alias))
                    })
                    .unwrap_or(false);
                if !in_group_by && !grouped_by_alias {
                    let col_name = select_item_display_name(item);
                    return Err(QueryError(format!(
                        "non-aggregate column '{col_name}' must appear in GROUP BY \
                         (add it to the GROUP BY list or wrap it in an aggregate like COUNT(*))"
                    )));
                }
            }
        }
    }

    if let Some(w) = &q.where_ {
        reject_field_refpath_under_or_not(w)?;
    }

    // Collect HAVING needs and terms.
    let mut having_terms = Vec::new();
    if let Some(having) = &q.having {
        collect_pred_needs(having, &mut needs)?;
        flatten_and(having.clone(), &mut having_terms);
        // OQL-49: every aggregate in HAVING must also appear in SELECT so the
        // HAVING evaluator can look it up in the projected row. Reject early with
        // an actionable error rather than silently filtering every group.
        validate_having_aggregates_in_select(having, &q.select)?;
    }

    // Reject aggregate functions as ORDER BY keys (use a column alias instead).
    if let Some(ob) = &q.order_by {
        for (key, _) in &ob.keys {
            if expr_has_aggregate(key) {
                return Err(QueryError(
                    "aggregate functions are not valid ORDER BY keys; \
                     use a column alias instead (e.g. `COUNT(*) AS n … ORDER BY n DESC`)"
                        .into(),
                ));
            }
        }
    }

    // Register needs for GROUP BY key expressions.
    for ge in &q.group_by {
        expr_for_each_attr(ge, &mut |a| note_attr_need_attr(a, &mut needs));
    }
    // An ORDER BY key that is not a SELECT alias reads the object (`ORDER BY h.size` with
    // `SELECT @objectAddress`): the scan must see the field, or a warm cache with no blob
    // answers in input order.
    if let Some(ob) = &q.order_by {
        for (key, _) in &ob.keys {
            expr_for_each_attr(key, &mut |a| {
                if let Attr::Field(n) = a {
                    if q.select_aliases
                        .iter()
                        .any(|al| al.as_deref() == Some(n.as_str()))
                    {
                        return;
                    }
                }
                note_attr_need_attr(a, &mut needs)
            });
        }
    }
    // An ORDER BY key that decodes text (`ORDER BY length(toString(x.name))`) needs
    // the string-values table like a projected `toString`.
    if let Some(ob) = &q.order_by {
        for (key, _) in &ob.keys {
            let mut decodes = expr_has_string_method(key);
            expr_for_each_attr(key, &mut |a| match a {
                Attr::ToString(_) => decodes = true,
                Attr::RefPath { tail, .. } if matches!(tail.as_ref(), Attr::ToString(_)) => {
                    decodes = true
                }
                _ => {}
            });
            if decodes {
                needs.string_values = true;
            }
        }
    }

    // True when any aggregate arg is a compound SelectItem::Expr — i.e. the arg
    // is not a bare @attr or COUNT(*) and cannot be answered from class-summary
    // scalars. A bare @usedHeapSize arg folds to SelectItem::Attr (not Expr), so
    // this flag is false for the plain-aggregate histogram fast paths.
    let agg_over_expr = q.select.iter().any(|item| {
        matches!(
            item,
            SelectItem::Aggregate {
                arg,
                ..
            } if matches!(arg.as_ref(), SelectItem::Expr(_))
        )
    });

    // `FROM INSTANCEOF C` must NOT use the histogram fast path: a `ClassSummary`
    // carries only a class name (no super-chain), so the histogram cannot resolve
    // subclasses and would count only the exact class. Route instanceof aggregates
    // to SingleScan, where `class_matches` walks the hierarchy via `is_instance_of`.
    //
    // `FROM OBJECTS <address>` likewise must NOT use the histogram fast path: the
    // histogram counts by class name, but an Object source has no class name and
    // is restricted to a single dense index — a gate that lives only in the
    // SingleScan `visit_*` path. Route it to SingleScan so the aggregate folds
    // over at most the one matched object (COUNT(*) ≤ 1).
    let is_object_from = matches!(q.from, crate::query::ast::FromSource::Object { .. });
    let kind = if has_group_by {
        StageKind::GroupBy
    } else if is_aggregate
        && !needs.instance_scalar
        && !needs.instance_string
        && where_terms.is_empty()
        && !agg_over_expr
        && !q.from.instanceof()
        && !is_object_from
        && q.select.iter().all(agg_histogram_answerable)
    {
        needs.histogram = true;
        StageKind::HistogramOnly
    } else {
        StageKind::SingleScan
    };

    // `AS RETAINED SET`: expand each match to its dominator-retained closure.
    // Incompatible with aggregates (there is no closure of an aggregate scalar).
    if q.retained_set {
        if is_aggregate {
            return Err(QueryError(
                "RETAINED SET cannot be combined with aggregate functions; \
                 SELECT the objects (e.g. SELECT s AS RETAINED SET FROM ... s), \
                 not an aggregate over them"
                    .into(),
            ));
        }
        needs.dominator_children = true;
        return Ok(QueryPlan {
            kind: StageKind::SingleScan,
            needs,
            where_terms,
            finalize_at: Phase::P3,
            carry: CarryLayout::IndexOnly,
            late_ops: vec![StageOp::RetainedSet {
                cap: DEFAULT_RETAINED_CAP,
            }],
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            // RETAINED SET / dominator queries don't compose with subqueries in
            // this slice (their FROM binds a class alias and their SELECT is a
            // single graph op), so the subquery plans stay empty here.
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: Vec::new(),
        });
    }

    // `dominators(alias)`: dominator-tree children of each matched object. The
    // sole argument must name the FROM alias; anything else is a hard error.
    if let [SelectItem::Attr(Attr::Dominators(a) | Attr::DominatorOf(a))] = q.select.as_slice() {
        if Some(a.as_str()) != q.alias.as_deref() {
            return Err(QueryError(format!(
                "unknown alias '{a}'; the FROM clause binds {}",
                match &q.alias {
                    Some(al) => format!("alias '{al}'"),
                    None => "no alias".to_string(),
                }
            )));
        }
        needs.dominator_children = true;
        let op = match &q.select[0] {
            SelectItem::Attr(Attr::DominatorOf(_)) => StageOp::DominatorOf,
            _ => StageOp::DominatorChildren {
                cap: DEFAULT_LATE_CAP,
            },
        };
        return Ok(QueryPlan {
            kind: StageKind::SingleScan,
            needs,
            where_terms,
            finalize_at: Phase::P3,
            carry: CarryLayout::IndexOnly,
            late_ops: vec![op],
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: Vec::new(),
        });
    }

    // `pathToRoot(alias)`: walk idom[] upward from each matched object to the
    // GC root, emitting one row per hop. The sole argument must name the FROM alias.
    if let [SelectItem::Attr(Attr::PathToRoot(a))] = q.select.as_slice() {
        if Some(a.as_str()) != q.alias.as_deref() {
            return Err(QueryError(format!(
                "unknown alias '{a}'; the FROM clause binds {}",
                match &q.alias {
                    Some(al) => format!("alias '{al}'"),
                    None => "no alias".to_string(),
                }
            )));
        }
        needs.dominator_children = true;
        return Ok(QueryPlan {
            kind: StageKind::SingleScan,
            needs,
            where_terms,
            finalize_at: Phase::P3,
            carry: CarryLayout::IndexOnly,
            late_ops: vec![StageOp::PathToRoot],
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: Vec::new(),
        });
    }

    // `path(a, b)`: bounded forward-reachable subgraph from the FROM-alias seeds.
    // Only valid as a LONE select item (like @inbounds); mixed selects are
    // rejected below with an actionable error. Resolves in the P2 late window off
    // the retained forward-edge store — finalize_at P2, carry IndexOnly.
    // `target_rows` is `&[]` by design — `to`-operand early-stop deferred (parity-lite).
    if let [SelectItem::Path { .. }] = q.select.as_slice() {
        return Ok(QueryPlan {
            kind: StageKind::SingleScan,
            needs,
            where_terms,
            finalize_at: Phase::P2,
            carry: CarryLayout::IndexOnly,
            late_ops: vec![StageOp::BoundedPath { depth_cap }],
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: Vec::new(),
        });
    }
    // A mixed select containing path(a, b) alongside other items is not supported:
    // path emits a one-column object-ref subgraph, so combining it with other
    // projections is meaningless. Reject with an actionable error.
    if q.select
        .iter()
        .any(|it| matches!(it, SelectItem::Path { .. }))
    {
        return Err(QueryError(
            "path(a, b) must be the only select item \
             (e.g. SELECT path(a, b) FROM java.lang.Thread a)"
                .into(),
        ));
    }

    // `@inbounds` / `@outbounds`: the referrers / forward-targets of each matched
    // object, emitted one row per neighbour. Only valid as a LONE select item
    // (like path(a, b)); a mixed select is rejected with an actionable error.
    // Edges resolve in the P2 late window from the inbound CSR / retained edge
    // store, so we finalize at P2 and carry only the dense index frontier.
    if q.select
        .iter()
        .any(|it| matches!(it, SelectItem::Attr(Attr::Inbounds | Attr::Outbounds)))
        && q.select.len() > 1
    {
        return Err(QueryError(
            "@inbounds and @outbounds must be the only select item \
             (e.g. SELECT @inbounds FROM java.lang.ArrayList). \
             They expand to one row per reference object, not a scalar count."
                .into(),
        ));
    }
    if let [SelectItem::Attr(a @ (Attr::Inbounds | Attr::Outbounds))] = q.select.as_slice() {
        let dir = match a {
            Attr::Inbounds => EdgeDir::Inbound,
            Attr::Outbounds => EdgeDir::Outbound,
            _ => unreachable!("slice pattern already narrows to Inbounds|Outbounds"),
        };
        return Ok(QueryPlan {
            kind: StageKind::SingleScan,
            needs,
            where_terms,
            finalize_at: Phase::P2,
            carry: CarryLayout::IndexOnly,
            late_ops: vec![StageOp::EdgeLookup { dir }],
            limit: scan_limit(q),
            scan_limit: None,
            order_sensitive: q.order_by.is_some(),
            select_arity,
            union_branches: Vec::new(),
            union_limit: None,
            from_subplan: None,
            in_subplans: Vec::new(),
            exists_subplans: Vec::new(),
            deferred_projections: Vec::new(),
            group_by_exprs: Vec::new(),
            having_terms: Vec::new(),
            intersect_branch_plans: Vec::new(),
            except_branch_plans: Vec::new(),
            join_plans: Vec::new(),
        });
    }

    // `dominators(alias)` in a mixed SELECT: it expands to one row per dominator-tree
    // child, so it cannot be combined with other select items (the cardinality would differ).
    // Reject with an actionable error identical to the @inbounds/@outbounds guard above.
    if q.select
        .iter()
        .any(|it| matches!(it, SelectItem::Attr(Attr::Dominators(_))))
        && q.select.len() > 1
    {
        return Err(QueryError(
            "dominators(x) must be the only select item \
             (e.g. SELECT dominators(s) FROM java.lang.Thread s). \
             It expands to one row per dominator-tree child object, not a scalar count."
                .into(),
        ));
    }

    let cross_phase = uses_retained(q);
    if cross_phase {
        needs.retained = true;
        // PERCENTILE/MEDIAN without GROUP BY: the scan runs in index-only carry mode
        // with no per-value accumulator, so the values would never be gathered. Reject.
        // With GROUP BY, join_retained_group_by collects values in the late phase (OQL-54).
        if q.select.iter().any(select_uses_percentile) && q.group_by.is_empty() {
            return Err(QueryError(
                "PERCENTILE/MEDIAN cannot be combined with @retainedHeapSize without \
                 GROUP BY; retained size is computed in a later phase where per-value \
                 collection is unavailable. Add a GROUP BY clause, or compute the \
                 percentile over a scan-time attribute (e.g. @shallowHeapSize) instead"
                    .into(),
            ));
        }
    }
    let (mut finalize_at, mut late_ops) = if cross_phase {
        (Phase::P3, vec![StageOp::JoinRetained])
    } else {
        (Phase::P1, Vec::new())
    };

    // dominatorof(x) in a mixed SELECT or WHERE: arm the dominator tree so
    // idom[] is available in LateCtx, and upgrade to P3 if not already there.
    if uses_dominator_of(q) {
        needs.dominator_children = true;
        if finalize_at != Phase::P3 {
            finalize_at = Phase::P3;
            // JoinRetained is the established "enter P3" signal; it costs
            // nothing in the stage runner (the op body is empty).
            late_ops.push(StageOp::JoinRetained);
        }
        // Gate op: tells eliminate_dead_needs to preserve needs.dominator_children
        // so idom[] is built by the escalated pipeline. Without this, the optimizer
        // sees only JoinRetained in late_ops and clears dominator_children.
        if !late_ops.contains(&StageOp::ResolveDominatorAttrs) {
            late_ops.push(StageOp::ResolveDominatorAttrs);
        }
    }

    // @category / @superclass / @collectionSize require LateCtx which is only
    // available from P2 onwards. Without this guard, queries using only these
    // attrs would finalize at P1 (scan-only) and the late-phase code that fills
    // them would never run, returning null for every row.
    if uses_class_metadata(q) && finalize_at == Phase::P1 {
        finalize_at = Phase::P2;
        late_ops.push(StageOp::ResolveClassMetadata);
    }

    // GROUP BY @displayName uses the instance_string flag (same flag prevents
    // HistogramOnly). The grouping key is resolved at scan time from the class
    // name table, but the scan happens before DFN is computed in run_oql_escalated
    // (the only path for instance_string queries). Forcing P2 makes the executor
    // carry individual dense indices instead of accumulating a group map during the
    // scan; prune_cross_phase_reachable then removes unreachable indices before
    // join_retained_group_by re-computes the groups at the late stage where the full
    // LateCtx (including class_idx / class_names) is available.
    //
    // GROUP BY classof(x) (runtime_type) needs the same P2 treatment: `classof`
    // resolves to the RUNTIME class (via class_idx), not the scan-time static
    // class_id, so the key cannot be computed correctly during the scan. Forcing
    // P2 also routes the group through prune_cross_phase_reachable so the counts
    // reflect the reachable-only population, matching plain COUNT(*).
    if kind == StageKind::GroupBy
        && (needs.instance_string || needs.runtime_type)
        && finalize_at == Phase::P1
    {
        finalize_at = Phase::P2;
        // No extra late op: join_retained / join_retained_group_by is always called
        // at the end of run_entry when the op list is exhausted.
    }

    // @inbounds / @outbounds in WHERE: the scalar count (number of in/out refs)
    // is resolved post-scan from the edge CSR. Upgrade to P2 so the late window
    // runs and deferred_where_passes can evaluate these predicates.
    let edge_in_where = q.where_.as_ref().map(pred_uses_edge).unwrap_or(false);
    if edge_in_where && finalize_at == Phase::P1 {
        finalize_at = Phase::P2;
        late_ops.push(StageOp::ResolveClassMetadata);
    }

    // N-hop RefWalk: a predicate-critical path (in WHERE) must resolve before
    // row filtering; a projection-only path (SELECT only) resolves after. The
    // hop count is the number of reference edges to follow; we emit one
    // `RefWalkResolve` per hop (the final hop carries the tail scalar, earlier
    // hops carry the address frontier). We take the max hop count of each role
    // so a single walk of the deepest path subsumes shorter co-prefixed ones.
    let where_hops = q.where_.as_ref().map(pred_refpath_hops).unwrap_or(0);
    // `v.lab` naming a JOIN-source column is a row column, not a heap path.
    let join_aliases: Vec<&str> = q.joins.iter().map(|j| j.source.alias()).collect();
    // ORDER BY keys walk paths exactly like projected columns (resolved late,
    // after the walk), so their hops count toward the projection-only walk.
    let order_hops = q
        .order_by
        .iter()
        .flat_map(|ob| ob.keys.iter().map(|(e, _)| e))
        .map(|e| {
            let mut max = 0usize;
            expr_for_each_attr(e, &mut |a| {
                if let Attr::RefPath { hops, role, .. } = a {
                    if !hops.is_empty()
                        && *role != RefRole::ForeignHead
                        && !join_aliases.contains(&hops[0].as_str())
                    {
                        max = max.max(hops.len());
                    }
                }
            });
            max
        })
        .max()
        .unwrap_or(0);
    let select_hops = q
        .select
        .iter()
        .map(|it| select_refpath_hops_excl(it, &join_aliases))
        .max()
        .unwrap_or(0)
        .max(order_hops);
    // GROUP BY expressions may contain RefPath hops (e.g. GROUP BY s.value.@objectAddress).
    // These can't be resolved at scan time (the ref graph doesn't exist yet), so we treat
    // them as projection-only RefPaths and force carry mode + P2 finalization so the
    // late-phase GROUP BY aggregator (join_retained_group_by) can call eval_late_gb_key.
    let group_by_hops = q
        .group_by
        .iter()
        .map(|e| {
            let mut max = 0usize;
            expr_for_each_attr(e, &mut |a| {
                if let Attr::RefPath { hops, .. } = a {
                    max = max.max(hops.len());
                }
                if matches!(a, Attr::ValueArray) {
                    max = max.max(1);
                }
            });
            max
        })
        .max()
        .unwrap_or(0);
    // JOIN keys (`ON toString(t.name) = v.txt`) are evaluated per row in the late
    // phase like a projection: they need the same string table / edges.
    let mut join_hops = 0usize;
    for j in &q.joins {
        let e = if crate::query::run::expr_references_alias(&j.on.lhs, j.source.alias()) {
            &j.on.rhs
        } else {
            &j.on.lhs
        };
        let ne = norm_window_expr(q, e);
        expr_for_each_attr(&ne, &mut |a| {
            note_attr_need_attr(a, &mut needs);
            if let Attr::RefPath { hops, .. } = a {
                join_hops = join_hops.max(hops.len());
            }
        });
    }
    // Window keys/arguments (`OVER (ORDER BY LENGTH(toString(n.name)))`) are
    // evaluated per row in the late phase too.
    for it in &q.select {
        if let SelectItem::Window { arg, over, .. } = it {
            let keys = arg
                .iter()
                .map(|a| a.as_ref())
                .chain(over.partition_by.iter())
                .chain(over.order_by.iter().map(|(e, _)| e));
            for e in keys {
                let ne = norm_window_expr(q, e);
                expr_for_each_attr(&ne, &mut |a| {
                    note_attr_need_attr(a, &mut needs);
                    if let Attr::RefPath { hops, .. } = a {
                        join_hops = join_hops.max(hops.len());
                    }
                });
            }
        }
    }
    let group_by_hops = group_by_hops.max(join_hops);
    if where_hops > 0 || select_hops > 0 || group_by_hops > 0 {
        needs.ref_walk = true;
        // A predicate-critical walk must complete before filtering, so its ops
        // come first and set the role; otherwise the walk is projection-only.
        let mut push_hops = |count: usize, role: RefRole| {
            for hop in 0..count {
                let carry = if hop + 1 == count {
                    CarryLayout::IndexOnly
                } else {
                    CarryLayout::AddrFrontier
                };
                late_ops.push(StageOp::RefWalkResolve { hop, role, carry });
            }
        };
        if where_hops > 0 {
            push_hops(where_hops, RefRole::PredicateCritical);
        }
        // Projection-only: SELECT hops and GROUP BY hops both resolve after filtering.
        let projection_hops = select_hops.max(group_by_hops);
        if projection_hops > 0 {
            push_hops(projection_hops, RefRole::ProjectionOnly);
        }
        // RefWalk finalizes at P2; a later phase (P3 retained/dominators) wins.
        if finalize_at == Phase::P1 {
            finalize_at = Phase::P2;
        }
    }

    // Array index/slice: if `array_index` was set by ArrayIndex/ArraySlice, emit a
    // `ResolveArrayIndex` late op and advance finalize_at to P2 so the late window
    // runs. The op is a gate that keeps `eliminate_dead_needs` from clearing
    // `needs.array_index`; actual resolution happens in `stage_runner::array_index_rows`.
    if needs.array_index {
        // `h.data[1]`: the base array is reached through a reference field, which the late
        // window walks along the forward-reference graph (a bare FROM-alias base needs none).
        let alias = q.alias.clone();
        let mut path_base = false;
        let mut see = |a: &Attr| {
            if let Attr::ArrayIndex { base, .. } | Attr::ArraySlice { base, .. } = a {
                match base.as_ref() {
                    Attr::Field(n) if alias.as_deref() != Some(n.as_str()) => path_base = true,
                    Attr::RefPath { .. } => path_base = true,
                    _ => {}
                }
            }
        };
        for it in &q.select {
            match it {
                SelectItem::Attr(a) => see(a),
                SelectItem::Expr(e) => expr_for_each_attr(e, &mut see),
                SelectItem::Aggregate { arg, .. } => {
                    if let SelectItem::Attr(a) = arg.as_ref() {
                        see(a)
                    }
                }
                _ => {}
            }
        }
        if let Some(w) = &q.where_ {
            pred_for_each_attr(w, &mut see);
        }
        if path_base {
            needs.ref_walk = true;
        }
        late_ops.push(StageOp::ResolveArrayIndex);
        if finalize_at == Phase::P1 {
            finalize_at = Phase::P2;
        }
    }

    // `toString(s)`: for FROM java.lang.String, decode each instance to its text
    // value via a late ResolveStringValues op (runs at P2). For any other object
    // class, MAT's fallback display form `<class> @ 0x<addr>` is produced at scan
    // time (no late op, no retention) — so a non-String FROM is now ALLOWED and
    // falls through with no gating. Only a subquery FROM is rejected (the element
    // class is indeterminate at plan time).
    if needs.string_values {
        let class_name = q.from.class_name();
        let is_string_from = is_string_class_name(class_name);
        let is_subquery = q.from.as_subquery().is_some();
        if is_subquery {
            return Err(QueryError(
                "toString over a subquery result is not supported; apply toString \
                 inside the inner query, e.g. SELECT toString(s) FROM (<inner>) s \
                 where the inner query yields java.lang.String"
                    .to_string(),
            ));
        }
        if is_string_from {
            late_ops.push(StageOp::ResolveStringValues);
            if finalize_at == Phase::P1 {
                finalize_at = Phase::P2;
            }
            // An aggregate combined with a toString(s) WHERE folds over the late,
            // string-filtered set (see stage_runner::string_values_rows). Only
            // aggregates whose argument is projectable from the late string context
            // are supported: COUNT(*) and COUNT(toString(s)). SUM/AVG/MIN/MAX and
            // COUNT over other args (e.g. @usedHeapSize) would fold over Null in the
            // late phase — reject them with an actionable error instead of silently
            // returning 0/Null. (This gate applies ONLY to the late string-decode
            // path; the scan-time non-String display form has no such constraint.)
            if is_aggregate {
                let has_group_by = !q.group_by.is_empty();
                let ok = q.select.iter().all(|it| match it {
                    SelectItem::Aggregate { func, arg, .. } => {
                        matches!(func, AggFunc::Count)
                            && matches!(
                                arg.as_ref(),
                                SelectItem::Star
                                    | SelectItem::ToString(_)
                                    | SelectItem::Attr(Attr::ToString(_))
                            )
                    }
                    // Non-aggregate items are valid GROUP BY key projections when a
                    // GROUP BY clause is present (e.g. `SELECT toString(s), COUNT(*)`
                    // with `GROUP BY toString(s)`). Without GROUP BY they are free-
                    // standing non-aggregates mixed with aggregates — still an error.
                    _ => has_group_by,
                });
                if !ok {
                    return Err(QueryError(
                        "only COUNT(*) or COUNT(toString(s)) may appear alongside \
                         toString(s) in a String query; SUM/AVG/MIN/MAX (and COUNT \
                         over non-string attributes) over a toString-resolved set are \
                         not supported in this release"
                            .into(),
                    ));
                }
            }
        }
        // else: non-String class FROM -> generic scan-time display, no late op.
    }

    // `FROM ENTRIES <ClassName>`: add EntriesExpand to late_ops so the stage
    // runner expands each carried collection instance into its logical elements.
    if let crate::query::ast::FromSource::Entries { class } = &q.from {
        // Slashify the class name (Java uses '/' in HPROF, dots in OQL).
        let slash_class = class.replace('.', "/");
        late_ops.push(StageOp::EntriesExpand { class: slash_class });
        // Need the forward reference graph to traverse backing array/map fields.
        needs.ref_walk = true;
        // Entries expansion runs in the late phase; bump finalize_at.
        if finalize_at == Phase::P1 {
            finalize_at = Phase::P2;
        }
    }

    // G1: @GCRoots/@GCRootInfo require the full analyze pipeline. Force the plan
    // into carry mode (finalize_at != P1) so the entry is deferred to
    // `resume_without_late_ctx` where it gets an actionable error rather than
    // silently projecting Null in the query-only path.
    if needs.gc_roots && finalize_at == Phase::P1 {
        finalize_at = Phase::P3;
    }

    // `@fillRatio` resolves via the forward CSR in the late phase.
    // If it appears in the query and finalize_at is still P1, bump to P2.
    let has_fill_ratio = q.select.iter().any(|it| match it {
        SelectItem::Attr(Attr::FillRatio) => true,
        SelectItem::Aggregate { arg, .. } => {
            matches!(&**arg, SelectItem::Attr(Attr::FillRatio))
        }
        SelectItem::Expr(e) => expr_any_attr(e, |a| matches!(a, Attr::FillRatio)),
        _ => false,
    }) || q
        .where_
        .as_ref()
        .is_some_and(|p| pred_any_attr(p, |a| matches!(a, Attr::FillRatio)))
        || q.group_by
            .iter()
            .any(|e| expr_any_attr(e, |a| matches!(a, Attr::FillRatio)));
    if has_fill_ratio && finalize_at == Phase::P1 {
        finalize_at = Phase::P2;
    }

    Ok(QueryPlan {
        kind,
        needs,
        where_terms,
        finalize_at,
        carry: CarryLayout::IndexOnly,
        late_ops,
        // For DISTINCT and INTERSECT/EXCEPT queries, defer the LIMIT to the
        // post-scan choke point (dedup / set-op) so all matching rows flow
        // through before the cap is applied. The head scan must NOT truncate
        // early, or a trailing `LIMIT n` would cap a single branch instead of
        // the final combined result.
        limit: if q.distinct || !q.intersect_branches.is_empty() || !q.except_branches.is_empty() {
            None
        } else {
            scan_limit(q)
        },
        scan_limit: None,
        order_sensitive: q.order_by.is_some(),
        select_arity,
        union_branches: Vec::new(),
        union_limit: None,
        from_subplan,
        in_subplans,
        exists_subplans,
        deferred_projections: Vec::new(),
        group_by_exprs: q.group_by.clone(),
        having_terms,
        intersect_branch_plans: Vec::new(),
        except_branch_plans: Vec::new(),
        join_plans: plan_joins(q)?,
    })
}

/// Plan-time validation for `FROM <virtual table>` queries (B6a). Virtual
/// tables materialize a fixed row set; v1 supports plain projection, WHERE on
/// the table's columns, DISTINCT, ORDER BY, LIMIT/OFFSET. Everything that
/// needs grouping, aggregation, or heap-object identity is rejected with an
/// actionable error instead of silently degrading.
fn validate_virtual_table_query(q: &Query, name: &str) -> Result<(), QueryError> {
    if crate::query::vtable::arity(name).is_none() {
        return Err(QueryError(format!(
            "virtual table `__{name}__` is not supported; supported virtual tables: {}",
            crate::query::vtable::VIRTUAL_TABLE_NAMES
                .iter()
                .map(|n| format!("__{n}__"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if q.select
        .iter()
        .any(|it| matches!(it, SelectItem::Aggregate { .. }))
    {
        return Err(QueryError(
            "aggregates over a virtual table are not supported; \
             materialize the table rows and aggregate them directly \
             (e.g. compute the total from the SELECTed rows)"
                .into(),
        ));
    }
    if !q.group_by.is_empty() || q.having.is_some() {
        return Err(QueryError(
            "GROUP BY / HAVING over a virtual table are not supported \
             (the table is a fixed row set; filter with WHERE instead)"
                .into(),
        ));
    }
    if q.retained_set {
        return Err(QueryError(
            "AS RETAINED SET is not valid for a virtual table \
             (its rows are not heap objects)"
                .into(),
        ));
    }
    if !q.joins.is_empty() {
        return Err(QueryError(
            "JOIN on a virtual-table FROM is not supported; use the virtual \
             table as the JOIN right-hand side of a heap query instead \
             (e.g. SELECT ... FROM java.lang.Object x JOIN __classes__ c ON ...)"
                .into(),
        ));
    }
    if pred_has_subquery(q.where_.as_ref()) {
        return Err(QueryError(
            "IN / EXISTS subqueries are not supported in a virtual-table \
             WHERE (filter the materialized rows with plain comparisons, \
             LIKE, or IS NULL)"
                .into(),
        ));
    }
    Ok(())
}

/// True when any predicate in the tree contains an IN/EXISTS subquery.
fn pred_has_subquery(pred: Option<&Predicate>) -> bool {
    let Some(pred) = pred else {
        return false;
    };
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_has_subquery(Some(a)) || pred_has_subquery(Some(b))
        }
        Predicate::Not(a) => pred_has_subquery(Some(a)),
        Predicate::InSubquery { .. } | Predicate::Exists { .. } => true,
        Predicate::Compare { .. } | Predicate::InstanceOf(_) | Predicate::Bool(_) => false,
    }
}

/// Reject a virtual-table inner query inside a subquery: the semi-join /
/// membership materialization keys rows by heap-object identity (dense index /
/// address), which a virtual table's rows don't carry.
fn reject_virtual_table_inner(inner_plan: &QueryPlan, site: &str) -> Result<(), QueryError> {
    if inner_plan.kind == StageKind::VirtualTable {
        return Err(QueryError(format!(
            "a virtual table cannot be used inside {site}: subqueries materialize \
             heap-object identity sets. Query the virtual table directly instead."
        )));
    }
    Ok(())
}

/// Build the list of `JoinPlan` entries from a query's JOIN clauses.
/// Currently only VALUES and virtual-table RHS sources are accepted; a
/// heap-class RHS is rejected with an actionable error.
fn plan_joins(q: &Query) -> Result<Vec<JoinPlan>, QueryError> {
    use crate::query::ast::JoinSource;
    let mut plans = Vec::new();
    for jc in &q.joins {
        match &jc.source {
            JoinSource::Values { .. }
            | JoinSource::VirtualTable { .. }
            | JoinSource::Subquery { .. } => {
                plans.push(JoinPlan {
                    kind: jc.kind,
                    source: jc.source.clone(),
                    on: jc.on.clone(),
                });
            }
        }
    }
    Ok(plans)
}

/// FROM-subqueries no longer require a whole-object projection.
///
/// BUG-8 lifted: projected CTE/FROM-subquery columns are allowed so outer
/// queries can consume scalar columns from the inner result.
fn enforce_from_subquery_projection(inner: &Query) -> Result<(), QueryError> {
    let _ = inner;
    Ok(())
}

/// Walk a WHERE tree, plan each `IN (<subquery>)` inner, and collect the results
/// into `out`. The inner must project a single address-valued column
/// (`@objectAddress`, or `*` — but `*` yields an ObjRef index, not an address,
/// so for IN we require an explicit `@objectAddress`). Nested inners' own IN
/// predicates are handled when their plan is built (recursively via plan_query).
fn collect_in_subplans(
    pred: &Predicate,
    out: &mut Vec<InSubplan>,
    depth_cap: usize,
) -> Result<(), QueryError> {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_in_subplans(a, out, depth_cap)?;
            collect_in_subplans(b, out, depth_cap)
        }
        Predicate::Not(a) => collect_in_subplans(a, out, depth_cap),
        Predicate::InSubquery { lhs, inner } => {
            enforce_in_subquery_projection(lhs, inner)?;
            let inner_plan = plan_query(inner, depth_cap)?;
            // A VALUE `IN` is resolved by running its inner query through the full
            // pipeline first, so the inner may contain any subquery (or CTE) of
            // its own; an identity IN is matched inside the scan, one level deep.
            if !is_value_in(lhs) && plan_has_subqueries(&inner_plan) {
                return Err(QueryError(
                    "nested subqueries are not supported: the inner query of an identity \
                     IN (<subquery>) (`@objectId IN (SELECT @objectId ...)`) must not itself \
                     contain IN, EXISTS, FROM (<subquery>) or a CTE; compare a value instead \
                     (`x.field IN (SELECT ...)`)"
                        .into(),
                ));
            }
            reject_virtual_table_inner(&inner_plan, "IN (<subquery>)")?;
            out.push(InSubplan {
                lhs: lhs.clone(),
                plan: inner_plan,
                inner: (**inner).clone(),
            });
            Ok(())
        }
        Predicate::Compare { .. } | Predicate::InstanceOf(_) => Ok(()),
        Predicate::Exists { .. } => Ok(()),
        Predicate::Bool(_) => Ok(()),
    }
}

/// Return true when a plan contains any subquery that the two-phase driver
/// would need to materialise (IN / EXISTS WHERE subqueries or a FROM subquery).
/// Used to detect and reject nesting at plan time.
fn plan_has_subqueries(plan: &QueryPlan) -> bool {
    !plan.in_subplans.is_empty() || !plan.exists_subplans.is_empty() || plan.from_subplan.is_some()
}

/// Walk a WHERE tree, plan each `EXISTS (<subquery>)` / `NOT EXISTS (<subquery>)` inner,
/// and collect the results into `out`. The inner is a full query (any SELECT) — EXISTS
/// only needs to know if ≥1 row was produced, so no projection restriction is imposed.
/// Evaluation order: inner scans run before the outer scan; results are passed to the
/// executor as a `Vec<bool>` parallel to the `exists_subplans` index.
fn collect_exists_subplans(
    pred: &Predicate,
    out: &mut Vec<ExistsSubplan>,
    depth_cap: usize,
) -> Result<(), QueryError> {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_exists_subplans(a, out, depth_cap)?;
            collect_exists_subplans(b, out, depth_cap)
        }
        Predicate::Not(a) => collect_exists_subplans(a, out, depth_cap),
        Predicate::Exists { inner, negated } => {
            // An inner with subqueries of its own (or a CTE) is resolved by running
            // it through the full pipeline first (`run::resolve_value_in_subqueries`).
            let inner_plan = plan_query(inner, depth_cap)?;
            reject_virtual_table_inner(&inner_plan, "EXISTS (<subquery>)")?;
            out.push(ExistsSubplan {
                negated: *negated,
                plan: inner_plan,
                inner: (**inner).clone(),
            });
            Ok(())
        }
        Predicate::Compare { .. } | Predicate::InstanceOf(_) | Predicate::InSubquery { .. } => {
            Ok(())
        }
        Predicate::Bool(_) => Ok(()),
    }
}
/// addresses, so the inner must `SELECT @objectAddress` or `SELECT @objectId`,
/// and the inner projection must match the outer `lhs` attribute.
fn enforce_in_subquery_projection(lhs: &Attr, inner: &Query) -> Result<(), QueryError> {
    // A VALUE `IN` (`toString(n.k) IN (SELECT toString(s.name) ...)`, `n.count IN
    // (SELECT ...)`): the inner is run first and its single column becomes a
    // literal list in the outer predicate (see `run::resolve_value_in_subqueries`).
    if is_value_in(lhs) {
        if inner.select.len() != 1 {
            return Err(QueryError(format!(
                "IN-subquery must select exactly one column, got {}",
                inner.select.len()
            )));
        }
        return Ok(());
    }
    let inner_attr = if inner.select.len() == 1 {
        match &inner.select[0] {
            SelectItem::Attr(a @ (Attr::ObjectAddress | Attr::ObjectId)) => Some(a),
            _ => None,
        }
    } else {
        None
    };
    let Some(inner_attr) = inner_attr else {
        return Err(QueryError(
            "IN-subquery must select a single identity column (SELECT @objectAddress or SELECT @objectId)".into(),
        ));
    };
    // E-12: outer LHS and inner projection must use the same identity type.
    if inner_attr != lhs {
        let lhs_name = match lhs {
            Attr::ObjectAddress => "@objectAddress",
            Attr::ObjectId => "@objectId",
            _ => {
                return Err(QueryError(
                    "IN-subquery outer LHS must be @objectAddress or @objectId".into(),
                ));
            }
        };
        let inner_name = match inner_attr {
            Attr::ObjectAddress => "@objectAddress",
            Attr::ObjectId => "@objectId",
            _ => unreachable!(),
        };
        return Err(QueryError(format!(
            "IN-subquery type mismatch: outer compares {lhs_name} but inner selects {inner_name} — \
             use the same identity attribute on both sides",
        )));
    }
    Ok(())
}

/// True when the outer side of an `IN (<subquery>)` is a value (text, number,
/// path) rather than an object identity (`@objectAddress` / `@objectId`).
pub(crate) fn is_value_in(lhs: &Attr) -> bool {
    !matches!(lhs, Attr::ObjectAddress | Attr::ObjectId)
}

/// `@retainedHeapSize` itself, or a reference path that ends in it
/// (`n.val.cache.store.@retainedHeapSize`): both need the retained-size phase.
pub(crate) fn attr_is_retained(a: &Attr) -> bool {
    match a {
        Attr::RetainedHeapSize => true,
        Attr::RefPath { tail, .. } => attr_is_retained(tail),
        _ => false,
    }
}

fn uses_retained(q: &Query) -> bool {
    let in_select = q.select.iter().any(select_uses_retained);
    let in_where = q.where_.as_ref().map(pred_uses_retained).unwrap_or(false);
    let in_order = q.order_by.as_ref().is_some_and(|ob| {
        ob.keys
            .iter()
            .any(|(k, _)| expr_any_attr(k, attr_is_retained))
    });
    let in_group_by = q
        .group_by
        .iter()
        .any(|ge| expr_any_attr(ge, attr_is_retained));
    in_select || in_where || in_order || in_group_by
}

/// True if any SELECT item or WHERE predicate references `dominatorof(x)`.
/// When true the planner sets `needs.dominator_children` so idom[] is loaded.
fn uses_dominator_of(q: &Query) -> bool {
    let in_select = q.select.iter().any(|it| match it {
        SelectItem::Attr(Attr::DominatorOf(_) | Attr::DominatorClass | Attr::DominatorDepth) => {
            true
        }
        // Also detect dominator attrs inside aggregate args: MIN(@dominatorDepth), etc.
        SelectItem::Aggregate { arg, .. } => matches!(
            arg.as_ref(),
            SelectItem::Attr(Attr::DominatorOf(_) | Attr::DominatorClass | Attr::DominatorDepth)
        ),
        _ => false,
    });
    let in_where = q
        .where_
        .as_ref()
        .map(pred_uses_dominator_of)
        .unwrap_or(false);
    // Also check GROUP BY expressions for dominator attrs.
    let in_group_by = q.group_by.iter().any(|ge| {
        expr_any_attr(ge, |a| {
            matches!(
                a,
                Attr::DominatorOf(_) | Attr::DominatorClass | Attr::DominatorDepth
            )
        })
    });
    // Check ORDER BY key for dominator attrs so ORDER BY @dominatorDepth works
    // without the attr also being in SELECT.
    let in_order_by = q.order_by.as_ref().is_some_and(|ob| {
        ob.keys.iter().any(|(k, _)| {
            expr_any_attr(k, |a| {
                matches!(
                    a,
                    Attr::DominatorDepth | Attr::DominatorClass | Attr::DominatorOf(_)
                )
            })
        })
    });
    in_select || in_where || in_group_by || in_order_by
}

pub(crate) fn pred_uses_dominator_of(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_dominator_of(a) || pred_uses_dominator_of(b)
        }
        Predicate::Not(a) => pred_uses_dominator_of(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| {
                matches!(
                    a,
                    Attr::DominatorOf(_) | Attr::DominatorClass | Attr::DominatorDepth
                )
            }) || expr_any_attr(rhs, |a| {
                matches!(
                    a,
                    Attr::DominatorOf(_) | Attr::DominatorClass | Attr::DominatorDepth
                )
            })
        }
        _ => false,
    }
}

fn uses_class_metadata(q: &Query) -> bool {
    let is_class_meta_attr =
        |a: &Attr| matches!(a, Attr::Category | Attr::Superclass | Attr::CollectionSize);
    let is_class_meta_item = |it: &SelectItem| -> bool {
        matches!(
            it,
            SelectItem::Attr(Attr::Category | Attr::Superclass | Attr::CollectionSize)
        )
    };
    let in_select = q.select.iter().any(|it| {
        if is_class_meta_item(it) {
            return true;
        }
        // Also check aggregate args, e.g. MIN(@collectionSize)
        if let SelectItem::Aggregate { arg, .. } = it {
            if is_class_meta_item(arg) {
                return true;
            }
        }
        // Also check expressions in SELECT, e.g. @collectionSize * 2
        if let SelectItem::Expr(e) = it {
            if expr_any_attr(e, is_class_meta_attr) {
                return true;
            }
        }
        false
    });
    let in_where = q
        .where_
        .as_ref()
        .map(pred_uses_class_metadata)
        .unwrap_or(false);
    // Also check GROUP BY and ORDER BY expressions
    let in_group_by = q
        .group_by
        .iter()
        .any(|e| expr_any_attr(e, is_class_meta_attr));
    let in_order_by = q.order_by.as_ref().is_some_and(|ob| {
        ob.keys
            .iter()
            .any(|(k, _)| expr_any_attr(k, is_class_meta_attr))
    });
    in_select || in_where || in_group_by || in_order_by
}

pub fn pred_uses_class_metadata(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_class_metadata(a) || pred_uses_class_metadata(b)
        }
        Predicate::Not(a) => pred_uses_class_metadata(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| {
                matches!(a, Attr::Category | Attr::Superclass | Attr::CollectionSize)
            }) || expr_any_attr(rhs, |a| {
                matches!(a, Attr::Category | Attr::Superclass | Attr::CollectionSize)
            })
        }
        _ => false,
    }
}
fn select_uses_retained(it: &SelectItem) -> bool {
    match it {
        SelectItem::Attr(a) => attr_is_retained(a),
        SelectItem::Aggregate { arg, .. } => select_uses_retained(arg),
        SelectItem::Expr(e) => expr_any_attr(e, attr_is_retained),
        _ => false,
    }
}
/// True if a SELECT item is (or wraps) a PERCENTILE/MEDIAN aggregate. Used to
/// reject percentiles over the retained-late path at plan time.
fn select_uses_percentile(it: &SelectItem) -> bool {
    matches!(
        it,
        SelectItem::Aggregate {
            func: AggFunc::Percentile(_) | AggFunc::Median,
            ..
        }
    )
}
/// True if a predicate references `@retainedHeapSize` anywhere. Reused by the
/// scan-time carry executor to skip retained WHERE terms (retained size is
/// unknown during the pass2 scan; those terms are applied late in stage_runner).
/// True if a FROM class name denotes java.lang.String (fully-qualified, slash
/// form, or a simple `.String` short form). Single source of truth shared by the
/// planner's toString gate and the executor's from_is_string check so they cannot drift.
pub(crate) fn is_string_class_name(name: &str) -> bool {
    name == "java.lang.String" || name == "java/lang/String" || name.ends_with(".String")
}
pub(crate) fn pred_uses_retained(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_retained(a) || pred_uses_retained(b)
        }
        Predicate::Not(a) => pred_uses_retained(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, attr_is_retained) || expr_any_attr(rhs, attr_is_retained)
        }
        _ => false,
    }
}

/// True if any comparison in the predicate tree references `@fillRatio`.
/// `@fillRatio` is resolved in the late phase (it traverses the forward
/// reference graph), so a carry-mode scan must SKIP these terms and defer them
/// to the late phase — otherwise the scan compares `@fillRatio` against `Null`
/// and drops every row before the late window can re-filter.
pub(crate) fn pred_uses_fill_ratio(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_fill_ratio(a) || pred_uses_fill_ratio(b)
        }
        Predicate::Not(a) => pred_uses_fill_ratio(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| matches!(a, Attr::FillRatio))
                || expr_any_attr(rhs, |a| matches!(a, Attr::FillRatio))
        }
        _ => false,
    }
}

/// True if any comparison in the predicate tree references `toString(s)`.
/// Such predicates cannot be evaluated during the pass2 scan — the string
/// value is decoded only after the backing-array pass (P2) — so a carry-mode
/// scan must SKIP them (leaving the object to be carried) and defer them to the
/// late stage, where `deferred_where_passes` resolves them against the decoded
/// text. Without this skip the scan would compare `toString(s)` against `Null`
/// and drop every row before the late phase could re-filter (SW-2).
pub(crate) fn pred_uses_tostring(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_tostring(a) || pred_uses_tostring(b)
        }
        Predicate::Not(a) => pred_uses_tostring(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| matches!(a, Attr::ToString(_)))
                || expr_any_attr(rhs, |a| matches!(a, Attr::ToString(_)))
        }
        _ => false,
    }
}

/// True if any comparison in the predicate tree references an N-hop `RefPath`
/// (e.g. `s.value.@length` or `t.name.value.@length`). Such predicates cannot
/// be evaluated during the pass2 scan: the forward-reference graph is walked
/// only in the post-scan late window (`RefWalkResolve` → `refpath_rows`), so at
/// scan time a `RefPath` attr projects `Null` and any comparison against it
/// (`Null > 0`) is false — which would drop EVERY carried row before the late
/// predicate-critical filter could run. A carry-mode scan must therefore SKIP
/// these terms and defer them to `refpath_rows`, exactly as it defers
/// `@retainedHeapSize` and String `toString` terms.
pub(crate) fn pred_uses_refpath(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => pred_uses_refpath(a) || pred_uses_refpath(b),
        Predicate::Not(a) => pred_uses_refpath(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| {
                matches!(a, Attr::RefPath { .. } | Attr::ValueArray)
            }) || expr_any_attr(rhs, |a| {
                matches!(a, Attr::RefPath { .. } | Attr::ValueArray)
            })
        }
        _ => false,
    }
}

/// True if any comparison in the predicate tree references `@inbounds` or
/// `@outbounds`. These are resolved from the reference graph (built post-scan),
/// so a carry-mode scan must skip them and defer to the late phase.
pub(crate) fn pred_uses_edge(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => pred_uses_edge(a) || pred_uses_edge(b),
        Predicate::Not(a) => pred_uses_edge(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| matches!(a, Attr::Inbounds | Attr::Outbounds))
                || expr_any_attr(rhs, |a| matches!(a, Attr::Inbounds | Attr::Outbounds))
        }
        _ => false,
    }
}

/// True if any comparison in the predicate tree references an `ArrayIndex` or
/// `ArraySlice` attribute. Such predicates cannot be evaluated during the pass2
/// scan (array element data is only available by seeking into the dump file at
/// `P2` time), so a carry-mode scan must skip them and defer to `array_index_rows`
/// which reads each element and evaluates WHERE after the value is resolved.
pub(crate) fn pred_uses_array_index(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_array_index(a) || pred_uses_array_index(b)
        }
        Predicate::Not(a) => pred_uses_array_index(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| {
                matches!(a, Attr::ArrayIndex { .. } | Attr::ArraySlice { .. })
            }) || expr_any_attr(rhs, |a| {
                matches!(a, Attr::ArrayIndex { .. } | Attr::ArraySlice { .. })
            }) || expr_has_get_method(lhs)
                || expr_has_get_method(rhs)
        }
        _ => false,
    }
}

/// True if any comparison (or bare boolean test) in the predicate tree
/// references `@root` / `@GCRoots` / `@GCRootInfo`. GC-root tags are only
/// populated in the late phase (they come from `g.gc_root_indices` / types,
/// built by pass1/2). At scan time, `IsGcRoot`/`GcRoots`/`GcRootInfo` project
/// `Null`, so a carry-mode scan that evaluates `WHERE @root = true` early
/// would drop every GC-rooted object (Null ≠ true) before the late window
/// fills in the tags.
pub(crate) fn pred_uses_gc_roots(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_uses_gc_roots(a) || pred_uses_gc_roots(b)
        }
        Predicate::Not(a) => pred_uses_gc_roots(a),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_any_attr(lhs, |a| {
                matches!(a, Attr::IsGcRoot | Attr::GcRoots | Attr::GcRootInfo)
            }) || expr_any_attr(rhs, |a| {
                matches!(a, Attr::IsGcRoot | Attr::GcRoots | Attr::GcRootInfo)
            })
        }
        _ => false,
    }
}

/// True if an expression tree references `@length`.
/// `@length` is resolved during the array scan (from the array header in the
/// dump file) but returns `Null` in the late phase when `ctx.offsets` is
/// empty. When a carry-mode GROUP BY re-aggregates objects via
/// `join_retained_group_by`, the late-phase `deferred_where_passes` must
/// NOT re-evaluate `@length` comparisons — the scan already applied them
/// correctly, and re-evaluating would drop every row (Null ≠ 0 → false).
pub(crate) fn expr_uses_length(e: &Expr) -> bool {
    expr_any_attr(e, |a| matches!(a, Attr::Length))
}

/// The maximum RefPath hop count across every `Attr::RefPath` reachable in a
/// SELECT projection (following aggregate arguments). `0` if none.
fn select_refpath_hops_excl(it: &SelectItem, join_aliases: &[&str]) -> usize {
    let is_join_col = |hops: &[String]| hops.len() == 1 && join_aliases.contains(&hops[0].as_str());
    match it {
        SelectItem::Attr(Attr::RefPath { hops, .. }) => {
            if is_join_col(hops) {
                0
            } else {
                hops.len()
            }
        }
        // An aggregate's FILTER (WHERE ..) walks paths exactly like a WHERE does, so
        // its hops count too (`SUM(x.v) FILTER (WHERE x.next.v > 0)`).
        // `h.data[1]` / `h.data[0:2]`: the subscript's base is a one-hop path to the array.
        SelectItem::Attr(Attr::ArrayIndex { base, .. } | Attr::ArraySlice { base, .. }) => {
            match base.as_ref() {
                Attr::RefPath { hops, .. } if !is_join_col(hops) => hops.len(),
                _ => 0,
            }
        }
        SelectItem::Aggregate { arg, filter, .. } => select_refpath_hops_excl(arg, join_aliases)
            .max(filter.as_ref().map_or(0, pred_refpath_hops)),
        SelectItem::Expr(e) => {
            let mut max = 0;
            expr_for_each_attr(e, &mut |a| {
                if let Attr::RefPath { hops, .. } = a {
                    if !is_join_col(hops) {
                        max = max.max(hops.len());
                    }
                }
            });
            max
        }
        _ => 0,
    }
}

/// The maximum RefPath hop count across every `Attr::RefPath` reachable in a
/// WHERE predicate tree. `0` if none. A non-zero result means at least one
/// conjunct is predicate-critical (a refwalk must resolve before filtering).
fn pred_refpath_hops(p: &Predicate) -> usize {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_refpath_hops(a).max(pred_refpath_hops(b))
        }
        Predicate::Not(a) => pred_refpath_hops(a),
        Predicate::Compare { lhs, rhs, .. } => {
            let mut max = 0;
            expr_for_each_attr(lhs, &mut |a| {
                if let Attr::RefPath { hops, .. } = a {
                    max = max.max(hops.len());
                }
            });
            expr_for_each_attr(rhs, &mut |a| {
                if let Attr::RefPath { hops, .. } = a {
                    max = max.max(hops.len());
                }
            });
            max
        }
        _ => 0,
    }
}

/// Schema lookup used for plan-time field validation. Implemented by the live
/// pass2 resolver; a fake version backs the unit tests. `class_field_names`
/// returns the full super-chain field-name set for an EXACT (non-glob) class
/// name, or `None` when the class is unknown or the name is a glob pattern
/// (in which case field validation is skipped, since the concrete runtime
/// classes vary per instance).
pub trait FieldSchema {
    fn class_field_names(&self, exact_class_name: &str) -> Option<Vec<String>>;
}

/// Reject any bare field referenced in SELECT/WHERE/ORDER BY that is absent
/// from the FROM class's field set. Skipped for glob FROM patterns and for
/// classes the schema can't resolve (validation is best-effort: an unresolvable
/// class means we can't prove a field is missing, so we let the scan proceed).
pub fn validate_fields(q: &Query, schema: &dyn FieldSchema) -> Result<(), QueryError> {
    let class = q.from.class_name();
    if class.contains('*') {
        return Ok(());
    }
    let Some(known) = schema.class_field_names(class) else {
        return Ok(());
    };

    // `SELECT s.coder FROM java.lang.String` (no alias): the parser keeps `s` as a
    // foreign path head, which resolved to NULL for every row without an error.
    // With no alias, no joins and a head that is not a field of the class, no
    // alias can be meant: say so instead of returning silent NULLs.
    let inherits = q.from.class_spec().is_some_and(|c| c.instanceof);
    if q.joins.is_empty() && q.from.as_subquery().is_none() && (q.alias.is_none() || !inherits) {
        let mut bad: Option<String> = None;
        let mut check = |a: &Attr| {
            if let Attr::RefPath { hops, tail, .. } = a {
                if matches!(tail.as_ref(), Attr::Field(_) | Attr::ToString(_)) {
                    if let Some(h) = hops.first() {
                        // `@name` is the FROM object's own `name` field (NULL when absent): its path is
                        // `[name]` with a `toString(name)` tail, never an alias.
                        let own_field =
                            matches!(tail.as_ref(), Attr::ToString(t) if hops.len() == 1 && t == h);
                        if !own_field
                            && h != crate::query::parse::SELF_HOP
                            && !known.iter().any(|f| f == h)
                            && bad.is_none()
                        {
                            bad = Some(h.clone());
                        }
                    }
                }
            }
        };
        for item in &q.select {
            match item {
                SelectItem::Attr(a) => check(a),
                SelectItem::Expr(e) => expr_for_each_attr(e, &mut check),
                SelectItem::Aggregate {
                    filter: Some(f), ..
                } => pred_for_each_attr(f, &mut check),
                _ => {}
            }
        }
        if let Some(Predicate::Compare { lhs, rhs, .. }) = &q.where_ {
            expr_for_each_attr(lhs, &mut check);
            expr_for_each_attr(rhs, &mut check);
        }
        if let Some(h) = bad {
            return Err(QueryError(match q.alias.as_deref() {
                None => format!(
                    "unknown alias `{h}`: `FROM {class}` binds no alias, so `{h}.<field>` cannot \
                     be resolved. Write `FROM {class} {h}`"
                ),
                Some(al) => format!(
                    "unknown alias or field `{h}`: `FROM {class} {al}` binds `{al}`, and `{h}` is \
                     not a field of {class} (known fields: {})",
                    known.join(", ")
                ),
            }));
        }
    }

    let mut referenced = Vec::new();
    for item in &q.select {
        collect_select_fields(item, &mut referenced);
    }
    if let Some(pred) = &q.where_ {
        collect_pred_fields(pred, &mut referenced);
    }
    if let Some(ob) = &q.order_by {
        for (key, _dir) in &ob.keys {
            if let Expr::Attr(Attr::Field(name)) = key {
                // Skip if the name matches a SELECT column alias: ORDER BY foo where
                // foo is `... AS foo` is a reference to an output column, not a field.
                let is_alias = q
                    .select_aliases
                    .iter()
                    .any(|a| a.as_deref() == Some(name.as_str()));
                if !is_alias {
                    referenced.push(name.clone());
                }
            }
        }
    }

    for name in referenced {
        // A bare reference to the FROM alias itself (e.g. `SELECT s ... String s`,
        // as used by `AS RETAINED SET`) denotes the whole object, not a field, so
        // it is never a field lookup and must not be validated as one.
        if q.alias.as_deref() == Some(name.as_str()) {
            continue;
        }
        let bare = strip_alias(&name, q.alias.as_deref());
        // FROM ENTRIES produces virtual columns `index`/`element` (lists) or
        // `key`/`value` (maps). These are not actual object fields — skip field
        // validation for them so `SELECT x.index, x.element FROM ENTRIES ArrayList x`
        // is accepted.
        if matches!(q.from, crate::query::ast::FromSource::Entries { .. })
            && matches!(bare, "index" | "element" | "key" | "value")
        {
            continue;
        }
        if !known.iter().any(|f| f == bare) {
            let is_select_alias = q.select_aliases.iter().any(|a| a.as_deref() == Some(bare));
            if is_select_alias {
                return Err(QueryError(format!(
                    "`{bare}` is a SELECT alias, not a heap field on {class}; \
                     SELECT aliases are only visible to ORDER BY"
                )));
            }
            let bare_lower = bare.to_ascii_lowercase();
            let dist_threshold = if bare_lower.len() <= 4 { 1 } else { 2 };
            fn edit_dist(a: &str, b: &str) -> usize {
                let a: Vec<char> = a.chars().collect();
                let b: Vec<char> = b.chars().collect();
                let (m, n) = (a.len(), b.len());
                let mut prev: Vec<usize> = (0..=n).collect();
                let mut curr = vec![0usize; n + 1];
                for i in 1..=m {
                    curr[0] = i;
                    for j in 1..=n {
                        curr[j] = if a[i - 1] == b[j - 1] {
                            prev[j - 1]
                        } else {
                            1 + prev[j - 1].min(prev[j]).min(curr[j - 1])
                        };
                    }
                    std::mem::swap(&mut prev, &mut curr);
                }
                prev[n]
            }
            let mut suggestions: Vec<&str> = known
                .iter()
                .filter(|f| {
                    let fl = f.to_ascii_lowercase();
                    fl == bare_lower
                        || fl.contains(&bare_lower)
                        || bare_lower.contains(fl.as_str())
                        || edit_dist(&fl, &bare_lower) <= dist_threshold
                })
                .map(|f| f.as_str())
                .collect();
            suggestions.sort_unstable();
            suggestions.dedup();
            suggestions.truncate(4);
            let msg = if !suggestions.is_empty() {
                format!(
                    "unknown field `{bare}` on {class} — did you mean: {}?",
                    suggestions.join(", ")
                )
            } else {
                format!(
                    "unknown field `{bare}` on {class}; \
                     known fields: {}",
                    if known.is_empty() {
                        "(none)".to_string()
                    } else {
                        known.join(", ")
                    }
                )
            };
            return Err(QueryError(msg));
        }
    }
    Ok(())
}

fn strip_alias<'n>(name: &'n str, alias: Option<&str>) -> &'n str {
    if let Some(a) = alias {
        if let Some(rest) = name.strip_prefix(a) {
            if let Some(field) = rest.strip_prefix('.') {
                return field;
            }
        }
    }
    name
}

fn collect_select_fields(item: &SelectItem, out: &mut Vec<String>) {
    match item {
        SelectItem::Attr(Attr::Field(name)) => out.push(name.clone()),
        SelectItem::Aggregate { arg, .. } => collect_select_fields(arg, out),
        SelectItem::Expr(e) => expr_for_each_attr(e, &mut |a| {
            if let Attr::Field(name) = a {
                out.push(name.clone());
            }
        }),
        _ => {}
    }
}

fn collect_pred_fields(pred: &Predicate, out: &mut Vec<String>) {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_pred_fields(a, out);
            collect_pred_fields(b, out);
        }
        Predicate::Not(a) => collect_pred_fields(a, out),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_for_each_attr(lhs, &mut |a| {
                if let Attr::Field(name) = a {
                    out.push(name.clone());
                }
            });
            expr_for_each_attr(rhs, &mut |a| {
                if let Attr::Field(name) = a {
                    out.push(name.clone());
                }
            });
        }
        _ => {}
    }
}

/// The alias head of a dotted field reference, e.g. `s.count` → `Some("s")`.
/// Bare fields (`count`) and non-field attrs yield `None`. A dotted `@`-attr is
/// impossible (the lexer captures `@a.b` whole), so only `Attr::Field` matters.
fn attr_alias_head<'a>(a: &'a Attr, outer: &[String]) -> Option<&'a str> {
    match a {
        Attr::Field(name) => name.split_once('.').map(|(head, _)| head),
        // A RefPath's alias head is its first hop; after the query's own alias
        // is stripped during parse, a leftover foreign head appears here.
        // EXCEPT for the parser's built-in `@name` shape: `Attr::RefPath {
        // hops: ["name"], tail: ToString("name") }`. That single hop is part of
        // the attribute itself (decode the `name` field as a String), not a
        // foreign alias — previously it made `@name` inside a subquery's inner
        // query false-positive as a correlated reference to an outer alias
        // `name` even when no such alias was ever bound.
        Attr::RefPath { hops, tail, .. }
            if hops.len() == 1
                && hops[0] == "name"
                && matches!(tail.as_ref(), Attr::ToString(f) if f == "name") =>
        {
            None
        }
        // A path's first hop is a leftover OUTER alias only if it names one: an
        // inner `s.regName.value` / `toString(s.f)` strips its own alias, leaving a
        // FIELD name first, which is not a correlated reference.
        Attr::RefPath { hops, role, .. } => {
            let head = hops.first().map(|s| s.as_str());
            if *role == RefRole::ForeignHead {
                head
            } else {
                head.filter(|h| outer.iter().any(|o| o == h))
            }
        }
        _ => None,
    }
}

/// Collect the alias heads (`a` in `a.field`) referenced by SELECT + WHERE of a
/// query, excluding the query's own bound alias and any bare (dot-free) field.
/// A head left over after excluding the bound alias came from *outside* this
/// query — the signature of a correlated subquery.
fn referenced_alias_heads(q: &Query, outer: &[String]) -> std::collections::HashSet<String> {
    let mut heads = std::collections::HashSet::new();
    let push = |a: &Attr, heads: &mut std::collections::HashSet<String>| {
        if let Some(h) = attr_alias_head(a, outer) {
            heads.insert(h.to_string());
        }
    };
    for item in &q.select {
        match item {
            SelectItem::Attr(a) => push(a, &mut heads),
            SelectItem::Aggregate { arg, .. } => {
                if let SelectItem::Attr(a) = arg.as_ref() {
                    push(a, &mut heads);
                }
            }
            SelectItem::Star => {}
            // Correlation detection over path(a, b) operands lands in a later task.
            SelectItem::Path { .. } => {}
            // toString(s) has no external alias head to detect correlation.
            SelectItem::ToString(_) => {}
            // jsonify(s) names the FROM alias (which is not an external head) and
            // a literal depth, so it introduces no correlation.
            SelectItem::Jsonify { .. } => {}
            SelectItem::Expr(e) => expr_for_each_attr(e, &mut |a| {
                if let Some(h) = attr_alias_head(a, outer) {
                    heads.insert(h.to_string());
                }
            }),
            // Window functions don't introduce correlation via alias heads.
            SelectItem::Window { .. } => {}
        }
    }
    if let Some(pred) = &q.where_ {
        collect_pred_alias_heads(pred, &mut heads, outer);
    }
    if let Some(a) = q.alias.as_deref() {
        heads.remove(a);
    }
    heads
}

fn collect_pred_alias_heads(
    pred: &Predicate,
    heads: &mut std::collections::HashSet<String>,
    outer: &[String],
) {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_pred_alias_heads(a, heads, outer);
            collect_pred_alias_heads(b, heads, outer);
        }
        Predicate::Not(a) => collect_pred_alias_heads(a, heads, outer),
        Predicate::Compare { lhs, rhs, .. } => {
            expr_for_each_attr(lhs, &mut |a| {
                if let Some(h) = attr_alias_head(a, outer) {
                    heads.insert(h.to_string());
                }
            });
            expr_for_each_attr(rhs, &mut |a| {
                if let Some(h) = attr_alias_head(a, outer) {
                    heads.insert(h.to_string());
                }
            });
        }
        // A nested IN-subquery is checked on its own via reject_if_correlated;
        // its inner heads are relative to the inner query, not this one.
        // Same for EXISTS: inner is a standalone non-correlated query.
        Predicate::InSubquery { .. }
        | Predicate::InstanceOf(_)
        | Predicate::Exists { .. }
        | Predicate::Bool(_) => {}
    }
}

/// A subquery is correlated iff it references an alias head it does not itself
/// bind (its own FROM alias). We reject such queries with an actionable message
/// rather than attempting per-outer-row re-execution (out of scope).
fn reject_if_correlated(inner: &Query, outer: &[String]) -> Result<(), QueryError> {
    if let Some(head) = referenced_alias_heads(inner, outer).into_iter().next() {
        return Err(QueryError(format!(
            "correlated subqueries are not yet supported: inner query references outer alias \
             `{head}`. Use a non-correlated subquery instead (the inner query must not \
             reference bindings from the enclosing query)"
        )));
    }
    Ok(())
}

/// Same as [`reject_if_correlated`] but emits an EXISTS-specific actionable
/// message explaining that correlated EXISTS (where the inner query references
/// the outer row alias) requires per-row re-execution which is not yet
/// implemented.
fn reject_if_correlated_exists(inner: &Query, outer: &[String]) -> Result<(), QueryError> {
    if let Some(head) = referenced_alias_heads(inner, outer).into_iter().next() {
        return Err(QueryError(format!(
            "correlated EXISTS is not yet supported: inner query references outer alias `{head}`. \
             Correlated EXISTS requires per-outer-row subquery re-execution which is not yet \
             implemented. Use a non-correlated EXISTS (the inner query must be independent of the \
             outer query), or rewrite as a non-correlated IN subquery."
        )));
    }
    Ok(())
}

/// Walk a WHERE predicate tree and reject any `IN (<subquery>)` whose inner
/// query is correlated. Nested inners are checked recursively so a correlated
/// subquery buried inside another subquery is still caught.
fn reject_in_subqueries_if_correlated(
    pred: &Predicate,
    outer: &[String],
) -> Result<(), QueryError> {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            reject_in_subqueries_if_correlated(a, outer)?;
            reject_in_subqueries_if_correlated(b, outer)
        }
        Predicate::Not(a) => reject_in_subqueries_if_correlated(a, outer),
        Predicate::InSubquery { inner, .. } => {
            reject_if_correlated(inner, outer)?;
            if let Some(p) = &inner.where_ {
                // the inner query's own alias is an "outer" alias for ITS subqueries
                let mut nested: Vec<String> = outer.to_vec();
                nested.extend(inner.alias.clone());
                reject_in_subqueries_if_correlated(p, &nested)?;
            }
            Ok(())
        }
        Predicate::Compare { .. } | Predicate::InstanceOf(_) => Ok(()),
        Predicate::Exists { inner, .. } => {
            // Use the EXISTS-specific rejection so users get a targeted message
            // explaining that correlated EXISTS is planned but not yet supported,
            // and pointing them toward non-correlated alternatives.
            reject_if_correlated_exists(inner, outer)?;
            if let Some(p) = &inner.where_ {
                let mut nested: Vec<String> = outer.to_vec();
                nested.extend(inner.alias.clone());
                reject_in_subqueries_if_correlated(p, &nested)?;
            }
            Ok(())
        }
        Predicate::Bool(_) => Ok(()),
    }
}
/// histogram-only path can answer without touching per-object data:
///
///   1. `COUNT(*)` — answered from the class-summary row count.
///   2. `SUM(@usedHeapSize)` — answered from the class-summary shallow total.
///   3. `AVG(@usedHeapSize)` — answered from count + shallow total.
///
/// Every other aggregate (MIN, MAX, COUNT over a non-Star, SUM/AVG over
/// anything other than `@usedHeapSize`) requires the per-object SingleScan path.
/// Non-aggregate items also return `false` so any mix falls to SingleScan
/// (though mixed non-aggregate + aggregate selects are rejected earlier by the
/// planner before this check is reached).
fn agg_histogram_answerable(item: &SelectItem) -> bool {
    match item {
        SelectItem::Aggregate { func, arg, filter } => {
            // A FILTER (WHERE ...) predicate needs per-object evaluation; the
            // HistogramOnly path only has class-level counts/sizes so it cannot
            // honour such a filter. Fall through to SingleScan instead.
            if filter.is_some() {
                return false;
            }
            matches!(
                (func, arg.as_ref()),
                (AggFunc::Count, SelectItem::Star)
                    | (AggFunc::Sum, SelectItem::Attr(Attr::UsedHeapSize))
                    | (AggFunc::Avg, SelectItem::Attr(Attr::UsedHeapSize))
            )
        }
        // Non-aggregate items: treat as not histogram-answerable so any stray
        // mix falls through to SingleScan.
        _ => false,
    }
}

fn note_attr_need(item: &SelectItem, needs: &mut QueryNeeds) -> Result<(), QueryError> {
    match item {
        SelectItem::Star => Ok(()),
        SelectItem::Attr(a) => {
            note_attr_need_attr(a, needs);
            Ok(())
        }
        SelectItem::Aggregate { .. } => Err(QueryError(
            "nested aggregate is deferred and not supported in this version; \
             an aggregate function may not take another aggregate as its argument"
                .into(),
        )),
        // path(a, b) cannot be an aggregate argument; full support lands later.
        SelectItem::Path { .. } => Err(QueryError(
            "path(a, b) may not be used as an aggregate argument".into(),
        )),
        // toString(s) as an aggregate argument (COUNT(toString(s))) is supported
        // in the carry-mode late path for String queries — mark the string-values
        // table as needed; the aggregate gate in `is_string_from` validates the
        // combination (SUM/AVG/MIN/MAX over toString are rejected there).
        SelectItem::ToString(_) => {
            needs.string_values = true;
            Ok(())
        }
        // jsonify(x) as an aggregate argument has no meaningful fold (an aggregate
        // over a JSON document is not defined here), so it is rejected rather
        // than silently producing Null rows.
        SelectItem::Jsonify { .. } => Err(QueryError(
            "jsonify(x) may not be used as an aggregate argument".into(),
        )),
        SelectItem::Expr(e) => {
            expr_for_each_attr(e, &mut |a| note_attr_need_attr(a, needs));
            Ok(())
        }
        // Window functions are not valid as aggregate arguments.
        SelectItem::Window { .. } => Err(QueryError(
            "a window function may not be used as an aggregate argument".into(),
        )),
    }
}

fn note_attr_need_attr(a: &Attr, needs: &mut QueryNeeds) {
    match a {
        Attr::DisplayName => needs.instance_string = true,
        Attr::ClassOf => needs.runtime_type = true,
        Attr::Field(_) => {
            needs.instance_scalar = true;
        }
        // toString(s) arms the string-values side table, built post-scan.
        Attr::ToString(_) => needs.string_values = true,
        // A RefPath whose tail is ToString (e.g. `@name` → hops:["name"], tail:ToString)
        // needs the string-values table so that the walked-to String can be decoded.
        Attr::RefPath { tail, .. } => {
            if matches!(tail.as_ref(), Attr::ToString(_)) {
                needs.string_values = true;
            }
        }
        // G1: GC-root attrs require the full analyze pipeline.
        Attr::GcRoots | Attr::GcRootInfo | Attr::IsGcRoot => needs.gc_roots = true,
        // `toHex(<expr>)`: the nested expression's needs apply (`toHex(i.qty)`
        // reads an instance field). Without this the plan looked metadata-only
        // and the cached path answered NULL where the scan printed the hex.
        Attr::ToHex(inner) => expr_for_each_attr(inner, &mut |a| note_attr_need_attr(a, needs)),
        // Array index/slice: resolved in P2 late window via ResolveArrayIndex op.
        Attr::ArrayIndex { .. } | Attr::ArraySlice { .. } => {
            needs.array_index = true;
        }
        // @fillRatio requires the forward reference graph to traverse backing arrays.
        Attr::FillRatio => {
            needs.ref_walk = true;
            needs.fill_ratio = true;
        }
        _ => {}
    }
}

fn collect_pred_needs(pred: &Predicate, needs: &mut QueryNeeds) -> Result<(), QueryError> {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_pred_needs(a, needs)?;
            collect_pred_needs(b, needs)
        }
        Predicate::Not(a) => collect_pred_needs(a, needs),
        Predicate::InstanceOf(_) => {
            needs.runtime_type = true;
            Ok(())
        }
        Predicate::InSubquery { .. } => {
            // Membership is tested against the inner result's address set; the
            // outer LHS is an address/id attribute, needing no instance data.
            Ok(())
        }
        Predicate::Exists { .. } => {
            // EXISTS is evaluated once before the scan (boolean constant);
            // the outer scan needs no additional data from the inner.
            Ok(())
        }
        Predicate::Compare { lhs, rhs, .. } => {
            let lhs_attr = lhs.as_attr();
            let rhs_val = rhs.as_lit();
            // Array indexing in WHERE is deferred to the late phase (P2) where
            // array values have been resolved. Advance finalize_at if needed.
            // The `needs.array_index` flag set here causes the planner to emit a
            // `ResolveArrayIndex` late op and push `finalize_at` to at least P2,
            // routing the query through `array_index_rows` where per-row array
            // reads and WHERE filtering both happen.
            let is_array_attr =
                |a: &Attr| matches!(a, Attr::ArrayIndex { .. } | Attr::ArraySlice { .. });
            if lhs_attr.is_some_and(is_array_attr)
                || expr_any_attr(lhs, is_array_attr)
                || expr_any_attr(rhs, is_array_attr)
            {
                // Don't reject — note the need so finalize_at is advanced to P2
                // and `array_index_rows` (which reads the dump for each element)
                // handles both projection and WHERE filtering.
                needs.array_index = true;
            }
            // Folded plain-compare fast path (unchanged behavior): lhs is a single attr.
            if let Some(a) = lhs_attr {
                match a {
                    Attr::Field(_) => {
                        if matches!(rhs_val, Some(Value::Str(_))) {
                            needs.instance_string = true;
                        } else {
                            needs.instance_scalar = true;
                        }
                    }
                    Attr::DisplayName => needs.instance_string = true,
                    Attr::ClassOf => needs.runtime_type = true,
                    // toString(s) in WHERE arms the string-values side table.
                    Attr::ToString(_) => needs.string_values = true,
                    // Other attrs (e.g. @fillRatio, @GCRoots, array index/slice)
                    // must have their needs noted so the corresponding late-phase
                    // structure is armed. Without this, a WHERE-only `@fillRatio`
                    // (e.g. `SELECT COUNT(*) ... WHERE @fillRatio > 0.5`) never
                    // sets needs.ref_walk and the fill ratio resolves to Null.
                    _ => note_attr_need_attr(a, needs),
                }
            } else {
                // Arithmetic lhs: note every attr leaf's need (numeric context).
                expr_for_each_attr(lhs, &mut |a| note_attr_need_attr(a, needs));
            }
            // The rhs may also carry attrs (arithmetic on the right). Note their needs.
            if rhs_val.is_none() {
                expr_for_each_attr(rhs, &mut |a| note_attr_need_attr(a, needs));
            }
            // `contains` and `toString` method calls in WHERE require the
            // string-values side table (decoded String text) in the late window.
            if expr_has_string_method(lhs) || expr_has_string_method(rhs) {
                needs.string_values = true;
            }
            // `get(n)` method calls in WHERE arm the array-index machinery.
            if expr_has_get_method(lhs) || expr_has_get_method(rhs) {
                needs.array_index = true;
            }
            Ok(())
        }
        Predicate::Bool(_) => Ok(()),
    }
}

fn flatten_and(pred: Predicate, out: &mut Vec<Conjunct>) {
    match pred {
        Predicate::And(a, b) => {
            flatten_and(*a, out);
            flatten_and(*b, out);
        }
        other => {
            let cost = pred_cost(&other);
            out.push(Conjunct { pred: other, cost });
        }
    }
}

/// Walk a HAVING predicate and collect all `Expr::Aggregate` sub-expressions.
fn collect_having_aggs<'a>(pred: &'a Predicate, out: &mut Vec<&'a Expr>) {
    match pred {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            collect_having_aggs(a, out);
            collect_having_aggs(b, out);
        }
        Predicate::Not(a) => collect_having_aggs(a, out),
        Predicate::Compare { lhs, rhs, .. } => {
            collect_agg_exprs(lhs, out);
            collect_agg_exprs(rhs, out);
        }
        _ => {}
    }
}

fn collect_agg_exprs<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    match e {
        Expr::Aggregate { .. } => out.push(e),
        Expr::Binary { lhs, rhs, .. } => {
            collect_agg_exprs(lhs, out);
            collect_agg_exprs(rhs, out);
        }
        Expr::Unary { arg, .. } => collect_agg_exprs(arg, out),
        Expr::Method { receiver, args, .. } => {
            collect_agg_exprs(receiver, out);
            for a in args {
                collect_agg_exprs(a, out);
            }
        }
        Expr::Case { branches, else_ } => {
            for (_, e) in branches {
                collect_agg_exprs(e, out);
            }
            if let Some(e) = else_ {
                collect_agg_exprs(e, out);
            }
        }
        Expr::Coalesce(args) => {
            for a in args {
                collect_agg_exprs(a, out);
            }
        }
        Expr::NullIf { lhs, rhs } => {
            collect_agg_exprs(lhs, out);
            collect_agg_exprs(rhs, out);
        }
        Expr::Cast { expr, .. } => collect_agg_exprs(expr, out),
        Expr::Attr(_) | Expr::Lit(_) => {}
    }
}

/// Rewrite plain field leaves that share a predicate (or CASE) with a multi-hop
/// path into ZERO-hop paths (`n.count` -> path `[]` + tail `count`). The late
/// phase has no instance blob, so a bare field would read NULL there; a zero-hop
/// path instead reads the value the scan captured for the object itself (the
/// same per-object tail table that serves `x.a.count`). Applied once, right after
/// parsing, so the planner, the scan and the late phase all see the same query.
pub(crate) fn normalize_late_leaves(q: &mut Query) {
    normalize_late_leaves_impl(q, true);
}

/// `top`: also apply the structural rewrites (aggregate lifting, JOIN lift). Inner
/// subqueries (IN / EXISTS / FROM / JOIN sources) only get the leaf lowering.
fn normalize_late_leaves_impl(q: &mut Query, top: bool) {
    if top {
        // An expression wrapping an aggregate runs as rows over the aggregate.
        crate::query::join_lift::lift_aggregate_exprs(q);
        // A heap query joined to VALUES runs as rows after the join (see join_lift).
        crate::query::join_lift::lift(q);
    }
    if let Some(w) = q.where_.take() {
        q.where_ = Some(normalize_pred(w));
    }
    // An aggregate's FILTER (WHERE ..) that walks a path is evaluated in the late
    // phase for every row (there is no scan-time term split like WHERE's), so ALL
    // of its plain-field leaves must be lowered, not only those under OR / NOT.
    for it in &mut q.select {
        if let SelectItem::Aggregate {
            filter: Some(p), ..
        } = it
        {
            if pred_uses_heap_path(p) {
                let owned = std::mem::replace(p, Predicate::Bool(true));
                *p = lower_pred(owned, RefRole::PredicateCritical);
            }
        }
    }
    let join_aliases: Vec<&str> = q.joins.iter().map(|j| j.source.alias()).collect();
    let late_walk = q
        .select
        .iter()
        .any(|it| select_refpath_hops_excl(it, &join_aliases) > 0)
        || q.where_.as_ref().is_some_and(|w| pred_refpath_hops(w) > 0)
        || q.group_by
            .iter()
            .chain(
                q.order_by
                    .iter()
                    .flat_map(|ob| ob.keys.iter().map(|(e, _)| e)),
            )
            .any(|e| {
                let mut n = 0;
                expr_for_each_attr(e, &mut |a| {
                    if matches!(a, Attr::RefPath { .. }) {
                        n += 1;
                    }
                });
                n > 0
            });
    if late_walk {
        fn lower_late_expr(e: &mut Expr) {
            lower_case_conds(e);
            // Arithmetic / functions mixing a path with a plain field
            // (`l.next.id * 10 + l.rank`): the field would read NULL late.
            let mut has_path = false;
            expr_for_each_attr(e, &mut |a| {
                if matches!(a, Attr::RefPath { .. }) {
                    has_path = true;
                }
            });
            if has_path {
                let owned = std::mem::replace(e, Expr::Lit(Value::Null));
                *e = lower_expr(owned, RefRole::ProjectionOnly);
            }
        }
        for it in &mut q.select {
            match it {
                SelectItem::Expr(e) => lower_late_expr(e),
                // `SUM(CASE WHEN x.f < x.next.f THEN 1 END)`: the aggregate argument
                // is evaluated in the late phase like a projected expression.
                SelectItem::Aggregate { arg, .. } => {
                    if let SelectItem::Expr(e) = arg.as_mut() {
                        lower_late_expr(e);
                    }
                }
                _ => {}
            }
        }
        // A GROUP BY key is the same expression as its SELECT item (the planner
        // matches them structurally), so it must be lowered identically.
        for e in &mut q.group_by {
            lower_late_expr(e);
        }
        // An ORDER BY key that walks a path is evaluated late, so a plain field
        // inside it (`ORDER BY x.next.n * 2 + x.n`) must be a zero-hop path too.
        if let Some(ob) = &mut q.order_by {
            for (e, _) in &mut ob.keys {
                lower_late_expr(e);
            }
        }
    }
    for b in q
        .union_branches
        .iter_mut()
        .chain(q.intersect_branches.iter_mut())
        .chain(q.except_branches.iter_mut())
    {
        normalize_late_leaves(b);
    }
    // Inner queries run as queries of their own: lower their leaves as well.
    fn pred_inner(p: &mut Predicate) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                pred_inner(a);
                pred_inner(b);
            }
            Predicate::Not(a) => pred_inner(a),
            Predicate::InSubquery { inner, .. } | Predicate::Exists { inner, .. } => {
                normalize_late_leaves_impl(inner, false)
            }
            _ => {}
        }
    }
    if let Some(w) = &mut q.where_ {
        pred_inner(w);
    }
    if let Some(h) = &mut q.having {
        pred_inner(h);
    }
    if let FromSource::Subquery(inner) = &mut q.from {
        normalize_late_leaves_impl(inner, false);
    }
    for j in &mut q.joins {
        if let crate::query::ast::JoinSource::Subquery { query, .. } = &mut j.source {
            normalize_late_leaves_impl(query, false);
        }
    }
}

fn normalize_pred(p: Predicate) -> Predicate {
    let late = pred_uses_refpath(&p);
    normalize_pred_in(p, late)
}

/// `late`: the whole WHERE walks a reference path, so a plain-field OR/NOT group
/// next to it (`path IS NULL AND NOT (l.next IS NULL)`) is deferred to the late
/// phase with it and must read its fields there too.
fn normalize_pred_in(p: Predicate, late: bool) -> Predicate {
    match p {
        Predicate::And(a, b) => Predicate::And(
            Box::new(normalize_pred_in(*a, late)),
            Box::new(normalize_pred_in(*b, late)),
        ),
        Predicate::Or(..) | Predicate::Not(..)
            if has_field_leaf(&p) && (late || pred_uses_refpath(&p)) =>
        {
            lower_pred(p, RefRole::PredicateCritical)
        }
        Predicate::Or(a, b) => Predicate::Or(
            Box::new(normalize_pred_in(*a, late)),
            Box::new(normalize_pred_in(*b, late)),
        ),
        Predicate::Not(a) => Predicate::Not(Box::new(normalize_pred_in(*a, late))),
        // One comparison that reads a path AND a plain field of the same row
        // (`i.next.qty > i.qty`): the scan skips it (it walks a path) and the late
        // phase has no blob, so the field must be read as a zero-hop path too.
        Predicate::Compare { .. } if compare_mixes_heap_path_and_field(&p) => {
            lower_pred(p, RefRole::PredicateCritical)
        }
        other => other,
    }
}

/// True if a predicate walks a heap path of the FROM object (not a column of a
/// JOIN source / outer row, whose paths carry a foreign head).
fn pred_uses_heap_path(p: &Predicate) -> bool {
    pred_any_attr(p, |a| {
        matches!(
            a,
            Attr::RefPath { role, .. } if *role != RefRole::ForeignHead
        ) || matches!(a, Attr::ValueArray)
    })
}

/// A comparison that reads a heap path AND a plain instance field (a leaf the
/// late phase cannot recompute) in the same row.
fn compare_mixes_heap_path_and_field(p: &Predicate) -> bool {
    let Predicate::Compare { lhs, rhs, .. } = p else {
        return false;
    };
    pred_uses_heap_path(p)
        && (expr_any_attr(lhs, |a| matches!(a, Attr::Field(_)))
            || expr_any_attr(rhs, |a| matches!(a, Attr::Field(_))))
}

fn lower_attr(a: Attr, role: RefRole) -> Attr {
    match a {
        Attr::Field(f) => Attr::RefPath {
            hops: Vec::new(),
            tail: Box::new(Attr::Field(f)),
            role,
        },
        other => other,
    }
}

fn lower_expr(e: Expr, role: RefRole) -> Expr {
    let b = |e: Box<Expr>| Box::new(lower_expr(*e, role));
    match e {
        Expr::Attr(a) => Expr::Attr(lower_attr(a, role)),
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op,
            lhs: b(lhs),
            rhs: b(rhs),
        },
        Expr::Unary { op, arg } => Expr::Unary { op, arg: b(arg) },
        Expr::Method {
            receiver,
            name,
            args,
        } => Expr::Method {
            receiver: b(receiver),
            name,
            args: args.into_iter().map(|a| lower_expr(a, role)).collect(),
        },
        Expr::Case { branches, else_ } => Expr::Case {
            branches: branches
                .into_iter()
                .map(|(c, t)| (lower_pred(c, role), lower_expr(t, role)))
                .collect(),
            else_: else_.map(b),
        },
        Expr::Coalesce(args) => {
            Expr::Coalesce(args.into_iter().map(|a| lower_expr(a, role)).collect())
        }
        Expr::NullIf { lhs, rhs } => Expr::NullIf {
            lhs: b(lhs),
            rhs: b(rhs),
        },
        Expr::Cast { expr, target } => Expr::Cast {
            expr: b(expr),
            target,
        },
        other => other,
    }
}

fn lower_pred(p: Predicate, role: RefRole) -> Predicate {
    match p {
        Predicate::And(a, b) => Predicate::And(
            Box::new(lower_pred(*a, role)),
            Box::new(lower_pred(*b, role)),
        ),
        Predicate::Or(a, b) => Predicate::Or(
            Box::new(lower_pred(*a, role)),
            Box::new(lower_pred(*b, role)),
        ),
        Predicate::Not(a) => Predicate::Not(Box::new(lower_pred(*a, role))),
        Predicate::Compare { lhs, op, rhs } => Predicate::Compare {
            lhs: lower_expr(lhs, role),
            op,
            rhs: lower_expr(rhs, role),
        },
        other => other,
    }
}

/// Lower the field leaves of every CASE condition inside `e` (conditions are
/// evaluated in the late window of a path-resolving query).
fn lower_case_conds(e: &mut Expr) {
    match e {
        Expr::Case { branches, else_ } => {
            for (c, t) in branches.iter_mut() {
                *c = lower_pred(
                    std::mem::replace(c, Predicate::Bool(true)),
                    RefRole::ProjectionOnly,
                );
                lower_case_conds(t);
            }
            if let Some(x) = else_ {
                lower_case_conds(x);
            }
        }
        Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
            lower_case_conds(lhs);
            lower_case_conds(rhs);
        }
        Expr::Unary { arg, .. } => lower_case_conds(arg),
        Expr::Cast { expr, .. } => lower_case_conds(expr),
        Expr::Coalesce(args) => args.iter_mut().for_each(lower_case_conds),
        Expr::Method { receiver, args, .. } => {
            lower_case_conds(receiver);
            args.iter_mut().for_each(lower_case_conds);
        }
        _ => {}
    }
}

/// True if an expression reads at least one plain instance field and nothing
/// that only exists after the scan (paths, decoded text, retained size, ...).
/// One value the late phase cannot recompute (it has no instance blob) and
/// that the carry-mode scan therefore captures per object. Slot `i` lives at
/// scan-value column `LATE_SLOT_BASE + i`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LateSlot {
    /// Value of a plain-field expression (aggregate argument, GROUP BY key,
    /// window key). Reference-valued fields are kept (COUNT(n.next)).
    Val(Expr),
    /// Truth value of a plain-field predicate (aggregate `FILTER (WHERE ..)`).
    Cond(Predicate),
}

pub(crate) const LATE_SLOT_BASE: usize = 1 << 20;

/// A window key/argument as the late phase sees it: alias-stripped and with
/// `toString(x.f)` lowered to a path, like the SELECT items it is matched with.
pub(crate) fn norm_window_expr(q: &Query, e: &Expr) -> Expr {
    let mut e = e.clone();
    crate::query::parse::normalize_expr(&mut e, q.alias.as_deref());
    e
}

fn expr_is_field_value(e: &Expr) -> bool {
    matches!(e, Expr::Attr(Attr::Field(_))) || expr_is_scan_fields_only(e) || expr_is_length_only(e)
}

/// `@length` (optionally combined with attrs the late window recomputes): an
/// array's element count is known only from its header during the scan, so
/// carry mode captures it per array as a late slot.
pub(crate) fn expr_is_length_only(e: &Expr) -> bool {
    expr_any_attr(e, |a| matches!(a, Attr::Length))
        && !expr_any_attr(e, |a| {
            !matches!(
                a,
                Attr::Length | Attr::ObjectId | Attr::ObjectAddress | Attr::UsedHeapSize
            )
        })
}

/// True if an aggregate FILTER predicate needs the decoded text of a referenced
/// object: `toString(x.field)` (raw or lowered to a path) or a plain field
/// compared with a string literal (a String is a reference, never a scalar).
fn filter_reads_decoded_text(p: &Predicate, alias: Option<&str>) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            filter_reads_decoded_text(a, alias) || filter_reads_decoded_text(b, alias)
        }
        Predicate::Not(a) => filter_reads_decoded_text(a, alias),
        Predicate::Compare { lhs, rhs, .. } => {
            let tostring = |e: &Expr| {
                expr_any_attr(e, |a| match a {
                    Attr::ToString(s) => !s.is_empty() && Some(s.as_str()) != alias,
                    Attr::RefPath { tail, .. } => matches!(tail.as_ref(), Attr::ToString(_)),
                    _ => false,
                })
            };
            let field_vs_str = |a: &Expr, b: &Expr| {
                matches!(a, Expr::Attr(Attr::Field(_)))
                    && matches!(b, Expr::Lit(crate::query::ast::Value::Str(_)))
            };
            tostring(lhs) || tostring(rhs) || field_vs_str(lhs, rhs) || field_vs_str(rhs, lhs)
        }
        _ => false,
    }
}

fn pred_is_scan_only(p: &Predicate) -> bool {
    let mut has_field = false;
    let mut other = false;
    pred_for_each_attr(p, &mut |a| match a {
        Attr::Field(_) => has_field = true,
        Attr::ObjectId | Attr::ObjectAddress | Attr::UsedHeapSize => {}
        _ => other = true,
    });
    has_field && !other && !matches!(p, Predicate::InSubquery { .. } | Predicate::Exists { .. })
}

/// The slots a carry-mode query needs, in a deterministic order shared by the
/// scan (capture) and the late phase (lookup).
pub(crate) fn late_slots(q: &Query) -> Vec<LateSlot> {
    let mut out: Vec<LateSlot> = Vec::new();
    let mut add = |s: LateSlot| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    let add_val = |e: &Expr, add: &mut dyn FnMut(LateSlot)| {
        if expr_is_field_value(e) {
            add(LateSlot::Val(e.clone()));
        }
    };
    for it in &q.select {
        match it {
            SelectItem::Aggregate { arg, filter, .. } => {
                match arg.as_ref() {
                    SelectItem::Attr(a @ (Attr::Field(_) | Attr::Length)) => {
                        add(LateSlot::Val(Expr::Attr(a.clone())));
                    }
                    SelectItem::Expr(e) => add_val(e, &mut add),
                    _ => {}
                }
                if let Some(p) = filter {
                    if pred_is_scan_only(p) {
                        add(LateSlot::Cond(p.clone()));
                    }
                }
            }
            SelectItem::Window { arg, over, .. } => {
                if let Some(a) = arg {
                    add_val(&norm_window_expr(q, a), &mut add);
                }
                for e in &over.partition_by {
                    add_val(&norm_window_expr(q, e), &mut add);
                }
                for (e, _) in &over.order_by {
                    add_val(&norm_window_expr(q, e), &mut add);
                }
            }
            _ => {}
        }
    }
    for e in &q.group_by {
        add_val(e, &mut add);
    }
    for j in &q.joins {
        let alias = j.source.alias();
        let e = if crate::query::run::expr_references_alias(&j.on.lhs, alias) {
            &j.on.rhs
        } else {
            &j.on.lhs
        };
        add_val(&norm_window_expr(q, e), &mut add);
    }
    out
}

pub(crate) fn expr_is_scan_fields_only(e: &Expr) -> bool {
    expr_any_attr(e, |a| matches!(a, Attr::Field(_)))
        && !expr_any_attr(e, |a| {
            !matches!(
                a,
                Attr::Field(_) | Attr::ObjectId | Attr::ObjectAddress | Attr::UsedHeapSize
            )
        })
}

/// True if the comparison reads only the row's own instance fields (and the
/// attrs the late window can recompute), i.e. one the scan applies itself.
fn leaf_is_scan_only_field(p: &Predicate) -> bool {
    let Predicate::Compare { lhs, rhs, .. } = p else {
        return false;
    };
    let any = |f: &dyn Fn(&Attr) -> bool| expr_any_attr(lhs, f) || expr_any_attr(rhs, f);
    any(&|a| matches!(a, Attr::Field(_)))
        && !any(&|a| {
            !matches!(
                a,
                Attr::Field(_) | Attr::ObjectId | Attr::ObjectAddress | Attr::UsedHeapSize
            )
        })
}

fn has_field_leaf(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => has_field_leaf(a) || has_field_leaf(b),
        Predicate::Not(a) => has_field_leaf(a),
        _ => leaf_is_scan_only_field(p),
    }
}

/// A multi-hop path is resolved only after the scan, when the row's own field
/// values are gone; the late filter then trusts the scan for field comparisons.
/// That is sound under AND, but under OR / NOT the scan cannot decide a field
/// leaf alone, so the mix used to return the wrong rows (`n.count = 99 OR
/// n.next.next IS NULL` matched every row). Reject it until the field results
/// are carried into the late phase.
fn reject_field_refpath_under_or_not(p: &Predicate) -> Result<(), QueryError> {
    match p {
        Predicate::And(a, b) => {
            reject_field_refpath_under_or_not(a)?;
            reject_field_refpath_under_or_not(b)
        }
        Predicate::Or(a, b) => {
            if pred_uses_refpath(p) && has_field_leaf(p) {
                return Err(QueryError(
                    "a multi-hop path (e.g. `x.a.b`) cannot be combined with a plain field \
                     comparison under OR / NOT in the same WHERE term (the field value is \
                     no longer available when the path is resolved); combine them with AND, \
                     or split the query with UNION"
                        .into(),
                ));
            }
            reject_field_refpath_under_or_not(a)?;
            reject_field_refpath_under_or_not(b)
        }
        Predicate::Not(a) => {
            if pred_uses_refpath(a) && has_field_leaf(a) {
                return reject_field_refpath_under_or_not(&Predicate::Or(a.clone(), a.clone()));
            }
            reject_field_refpath_under_or_not(a)
        }
        _ => Ok(()),
    }
}

/// OQL-49: reject if any HAVING aggregate is not also in SELECT.
fn validate_having_aggregates_in_select(
    having: &Predicate,
    select: &[SelectItem],
) -> Result<(), QueryError> {
    let mut aggs: Vec<&Expr> = Vec::new();
    collect_having_aggs(having, &mut aggs);
    for agg in aggs {
        let Expr::Aggregate { func, arg } = agg else {
            continue;
        };
        let in_select = select.iter().any(|it| match it {
            SelectItem::Aggregate {
                func: f, arg: a, ..
            } => f == func && a == arg,
            _ => false,
        });
        if !in_select {
            let agg_name = crate::query::execute::expr_name(agg);
            return Err(QueryError(format!(
                "HAVING uses aggregate `{agg_name}` that does not appear in SELECT; \
                 add `{agg_name}` to the SELECT list so HAVING can evaluate it, \
                 e.g. SELECT @category, {agg_name} FROM ... GROUP BY @category HAVING {agg_name} > 0"
            )));
        }
    }
    Ok(())
}

fn pred_cost(pred: &Predicate) -> PredCost {
    match pred {
        Predicate::InstanceOf(_) => PredCost::Type,
        Predicate::InSubquery { .. } => PredCost::Str,
        Predicate::Exists { .. } => PredCost::Scalar,
        Predicate::Not(a) => pred_cost(a),
        Predicate::And(a, b) | Predicate::Or(a, b) => pred_cost(a).max_cost(pred_cost(b)),
        Predicate::Compare { lhs, rhs, .. } => {
            if expr_any_attr(lhs, |a| matches!(a, Attr::RefPath { .. }))
                || expr_any_attr(rhs, |a| matches!(a, Attr::RefPath { .. }))
            {
                PredCost::Ref
            } else {
                match lhs.as_attr() {
                    Some(Attr::Field(_)) if matches!(rhs.as_lit(), Some(Value::Str(_))) => {
                        PredCost::Str
                    }
                    Some(Attr::DisplayName) => PredCost::Str,
                    Some(Attr::ClassOf) => PredCost::Type,
                    _ => PredCost::Scalar,
                }
            }
        }
        Predicate::Bool(_) => PredCost::Scalar,
    }
}

impl PredCost {
    fn max_cost(self, other: PredCost) -> PredCost {
        if pred_cost_rank(self) >= pred_cost_rank(other) {
            self
        } else {
            other
        }
    }
}

fn pred_cost_rank(c: PredCost) -> u8 {
    match c {
        PredCost::Type => 0,
        PredCost::Scalar => 1,
        PredCost::Str => 2,
        PredCost::Ref => 3,
    }
}

impl QueryPlan {
    /// True when the query needs the two-phase inner-then-outer pipeline: a FROM,
    /// IN, EXISTS (WHERE or HAVING) or `JOIN (SELECT ..)` subquery. Such a query is
    /// never answered from the warm cache.
    pub fn uses_subqueries(&self) -> bool {
        self.from_subplan.is_some()
            || !self.in_subplans.is_empty()
            || !self.exists_subplans.is_empty()
            || self.has_join_subquery()
            // A UNION / INTERSECT / EXCEPT branch plans on its own: a subquery in a
            // non-head branch needs the same two-phase pipeline as in the head.
            || self.union_branches.iter().any(QueryPlan::uses_subqueries)
            || self
                .intersect_branch_plans
                .iter()
                .any(QueryPlan::uses_subqueries)
            || self.except_branch_plans.iter().any(QueryPlan::uses_subqueries)
    }

    /// True when a `JOIN (SELECT ..) AS t` source is present (see
    /// [`QueryPlan::uses_subqueries`]).
    pub fn has_join_subquery(&self) -> bool {
        // A `JOIN __classes__ / __gc_roots__ / __threads__` is materialised by running the
        // virtual table as an inner query, so it takes the same two-phase pipeline.
        self.join_plans.iter().any(|j| {
            matches!(
                j.source,
                crate::query::ast::JoinSource::Subquery { .. }
                    | crate::query::ast::JoinSource::VirtualTable { .. }
            )
        })
    }

    /// Human-readable plan summary for `!explain` / `!plan`.
    pub fn explain(&self) -> String {
        self.explain_inner(0)
    }

    fn explain_inner(&self, indent: usize) -> String {
        let pad = "  ".repeat(indent);
        let mut s = String::new();

        // ── Summary line ────────────────────────────────────────────────────────
        let stage_label = match self.kind {
            StageKind::HistogramOnly => "class histogram scan (fast)",
            StageKind::SingleScan => "object scan (class-filtered unless FROM INSTANCEOF)",
            StageKind::GroupBy => "object scan (class-filtered unless FROM INSTANCEOF) + GROUP BY",
            StageKind::CountFromSubquery => "COUNT(*) over inner subquery (no outer scan)",
            StageKind::VirtualTable => "virtual table materialization (no heap scan)",
        };
        let phase_label = match self.finalize_at {
            Phase::P1 => "Phase-1",
            Phase::P2 => "Phase-2 (ref-graph)",
            Phase::P3 => "Phase-3 (retained/dominators)",
        };
        let mut summary_parts: Vec<String> = vec![format!("{stage_label} → {phase_label}")];
        if let Some(n) = self.scan_limit {
            summary_parts.push(format!("early-stop at {n} rows"));
        } else if self.order_sensitive && self.limit.is_some() {
            summary_parts.push("ORDER BY blocks early-stop".to_string());
        }
        if let Some(n) = self.limit {
            summary_parts.push(format!("LIMIT {n}"));
        }
        if !self.union_branches.is_empty() {
            summary_parts.push(format!("UNION ×{}", self.union_branches.len() + 1));
        }
        if !self.intersect_branch_plans.is_empty() {
            summary_parts.push(format!(
                "INTERSECT ×{}",
                self.intersect_branch_plans.len() + 1
            ));
        }
        if !self.except_branch_plans.is_empty() {
            summary_parts.push(format!("EXCEPT ×{}", self.except_branch_plans.len() + 1));
        }
        if self.from_subplan.is_some() {
            summary_parts.push("FROM subquery".to_string());
        }
        if !self.in_subplans.is_empty() {
            summary_parts.push(format!("IN subquery ×{}", self.in_subplans.len()));
        }
        if !self.exists_subplans.is_empty() {
            summary_parts.push(format!("EXISTS subquery ×{}", self.exists_subplans.len()));
        }
        s.push_str(&format!("{pad}summary: {}\n", summary_parts.join(" · ")));

        // ── Stage ────────────────────────────────────────────────────────────────
        s.push_str(&format!("{pad}stage: {:?}\n", self.kind));

        // ── Needs (human-readable) ────────────────────────────────────────────
        let need_labels: &[(&str, bool)] = &[
            (
                "class histogram (pre-aggregated, fast)",
                self.needs.histogram,
            ),
            ("field values (blob decode)", self.needs.instance_scalar),
            ("string field decode", self.needs.instance_string),
            ("runtime class name", self.needs.runtime_type),
            ("retained heap (dominators)", self.needs.retained),
            ("dominator-tree children", self.needs.dominator_children),
            ("reference graph walk", self.needs.ref_walk),
            ("toString() string values", self.needs.string_values),
            ("GC root descriptors", self.needs.gc_roots),
            ("array element access", self.needs.array_index),
        ];
        let armed: Vec<&str> = need_labels
            .iter()
            .filter(|(_, on)| *on)
            .map(|(label, _)| *label)
            .collect();
        s.push_str(&format!(
            "{pad}needs: {}\n",
            if armed.is_empty() {
                "none".to_string()
            } else {
                armed.join(", ")
            }
        ));

        // ── Carry + finalize ──────────────────────────────────────────────────
        let carry_label = match &self.carry {
            CarryLayout::IndexOnly => "IndexOnly".to_string(),
            CarryLayout::IndexPlusScalars { widths } => format!(
                "IndexPlusScalars({} col{})",
                widths.len(),
                if widths.len() == 1 { "" } else { "s" }
            ),
            CarryLayout::AddrFrontier => "AddrFrontier".to_string(),
        };
        s.push_str(&format!("{pad}carry: {carry_label}\n"));
        s.push_str(&format!("{pad}finalize: {:?}\n", self.finalize_at));

        // ── Limits ───────────────────────────────────────────────────────────
        if let Some(n) = self.limit {
            s.push_str(&format!("{pad}limit: {n}\n"));
        }
        if let Some(n) = self.scan_limit {
            s.push_str(&format!("{pad}scan_limit: {n}\n"));
        }
        if self.order_sensitive {
            s.push_str(&format!(
                "{pad}order_sensitive: true  (ORDER BY prevents scan early-stop)\n"
            ));
        }
        if let Some(n) = self.union_limit {
            s.push_str(&format!("{pad}union_limit: {n}\n"));
        }

        // ── WHERE predicates ──────────────────────────────────────────────────
        if !self.where_terms.is_empty() {
            s.push_str(&format!("{pad}where:\n"));
            for c in &self.where_terms {
                s.push_str(&format!("{pad}  [{:?}] {:?}\n", c.cost, c.pred));
            }
        }

        // ── GROUP BY / HAVING ─────────────────────────────────────────────────
        if !self.group_by_exprs.is_empty() {
            let exprs: Vec<String> = self
                .group_by_exprs
                .iter()
                .map(|e| format!("{e:?}"))
                .collect();
            s.push_str(&format!("{pad}group_by: {}\n", exprs.join(", ")));
        }
        if !self.having_terms.is_empty() {
            s.push_str(&format!("{pad}having:\n"));
            for c in &self.having_terms {
                s.push_str(&format!("{pad}  [{:?}] {:?}\n", c.cost, c.pred));
            }
        }

        // ── Late ops ──────────────────────────────────────────────────────────
        if !self.late_ops.is_empty() {
            let names: Vec<String> = self.late_ops.iter().map(|op| format!("{op:?}")).collect();
            s.push_str(&format!("{pad}late_ops: {}\n", names.join(", ")));
        }

        // ── Deferred projections ─────────────────────────────────────────────
        if !self.deferred_projections.is_empty() {
            let indices: Vec<String> = self
                .deferred_projections
                .iter()
                .map(|d| d.select_index.to_string())
                .collect();
            s.push_str(&format!(
                "{pad}deferred_projections: [{}]  (expensive SELECTs deferred past WHERE filter)\n",
                indices.join(", ")
            ));
        }

        // ── Subquery trees ────────────────────────────────────────────────────
        if let Some(sub) = &self.from_subplan {
            s.push_str(&format!("{pad}subquery (FROM):\n"));
            s.push_str(&sub.explain_inner(indent + 1));
        }
        for (i, sub) in self.in_subplans.iter().enumerate() {
            s.push_str(&format!("{pad}subquery (IN [{i}]):\n"));
            s.push_str(&sub.plan.explain_inner(indent + 1));
        }
        for (i, sub) in self.exists_subplans.iter().enumerate() {
            s.push_str(&format!("{pad}subquery (EXISTS [{i}]):\n"));
            s.push_str(&sub.plan.explain_inner(indent + 1));
        }

        // ── UNION / INTERSECT / EXCEPT branches ──────────────────────────────
        for (i, branch) in self.union_branches.iter().enumerate() {
            s.push_str(&format!("{pad}union_branch[{}]:\n", i + 1));
            s.push_str(&branch.explain_inner(indent + 1));
        }
        for (i, branch) in self.intersect_branch_plans.iter().enumerate() {
            s.push_str(&format!("{pad}intersect_branch[{}]:\n", i + 1));
            s.push_str(&branch.explain_inner(indent + 1));
        }
        for (i, branch) in self.except_branch_plans.iter().enumerate() {
            s.push_str(&format!("{pad}except_branch[{}]:\n", i + 1));
            s.push_str(&branch.explain_inner(indent + 1));
        }

        s
    }

    /// Machine-friendly plan summary: one short descriptor per active stage/feature.
    /// Used by `!plan` output and tests to assert optimizer effects (e.g. that a
    /// LIMIT was pushed to the scan).
    #[allow(dead_code)]
    pub fn stage_list(&self) -> Vec<String> {
        let mut v = Vec::new();
        v.push(format!("stage={:?}", self.kind));
        if let Some(n) = self.limit {
            v.push(format!("limit={n}"));
        }
        if let Some(n) = self.scan_limit {
            v.push(format!("scan_limit={n}"));
        }
        for op in &self.late_ops {
            v.push(format!("late_op={op:?}"));
        }
        if !self.where_terms.is_empty() {
            let costs: Vec<String> = self
                .where_terms
                .iter()
                .map(|c| format!("{:?}", c.cost))
                .collect();
            v.push(format!("where_costs=[{}]", costs.join(",")));
        }
        if !self.deferred_projections.is_empty() {
            v.push(format!("deferred={}", self.deferred_projections.len()));
        }
        v
    }

    /// A query is "resident-only" when every attribute it touches can be answered
    /// from the persistent pass1 resolver + pass2 Graph tables WITHOUT reading any
    /// transient per-object blob and WITHOUT any cross-phase table (retained,
    /// dominators, ref-walk, string values, gc roots). Such queries can be served
    /// from a warm REPL cache with an empty blob.
    pub fn is_resident_only(&self) -> bool {
        let n = &self.needs;
        !n.instance_scalar
            && !n.instance_string
            && !n.retained
            && !n.dominator_children
            && !n.ref_walk
            && !n.string_values
            && !n.gc_roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::parse::parse;

    #[test]
    fn is_resident_only_classifies_needs() {
        let mut p = QueryPlan::default();
        p.needs.histogram = true;
        assert!(p.is_resident_only(), "histogram-only must be resident");

        let mut p2 = QueryPlan::default();
        p2.needs.instance_scalar = true;
        assert!(!p2.is_resident_only(), "instance_scalar needs the scan");

        let mut p3 = QueryPlan::default();
        p3.needs.retained = true;
        assert!(!p3.is_resident_only(), "retained needs the full pipeline");

        // runtime_type (class-metadata only) is still resident-only.
        let mut p4 = QueryPlan::default();
        p4.needs.runtime_type = true;
        assert!(
            p4.is_resident_only(),
            "runtime_type is class metadata, resident"
        );
    }

    /// Convenience wrapper: plan with the canonical default depth (used by all
    /// tests that do not specifically test depth threading).
    fn pq(q: &Query) -> Result<QueryPlan, QueryError> {
        plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP)
    }
    #[test]
    fn histogram_only_needs() {
        let plan = pq(&parse("SELECT COUNT(*) FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(plan.kind, StageKind::HistogramOnly);
        assert!(!plan.needs.instance_scalar);
        assert!(!plan.needs.instance_string);
    }

    // D5: unsupported instance methods (no live JVM) are rejected at plan time.
    #[test]
    #[allow(non_snake_case)]
    fn method_rejection_subList_hashCode() {
        for q in [
            "SELECT s.subList(0,1) FROM java.util.ArrayList s",
            "SELECT s.hashCode() FROM java.lang.Object s",
        ] {
            let err = pq(&parse(q).unwrap()).unwrap_err();
            assert!(
                err.0.contains("requires a live JVM"),
                "query `{q}` must be rejected with the live-JVM message; got: {}",
                err.0
            );
        }
    }

    // D5: `get(n)` is supported in --collections mode; plan_query accepts it,
    // plan_query_with_opts rejects it without collections and allows it with collections.
    #[test]
    fn method_rejection_get() {
        // plan_query itself does NOT reject get(n) — the gating is in plan_query_with_opts.
        let q = parse("SELECT a.get(0) FROM java.util.ArrayList a").unwrap();
        let plan = pq(&q);
        assert!(
            plan.is_ok(),
            "plan_query must accept get(0) (gating is in plan_query_with_opts); got: {:?}",
            plan
        );
        // Without --collections, plan_query_with_opts must reject it with an actionable message.
        let default_opts = crate::opts::AnalyzeOptions::default();
        let err = plan_query_with_opts(&q, crate::query::DEFAULT_PATH_DEPTH_CAP, &default_opts)
            .unwrap_err();
        assert!(
            err.0.contains("collections"),
            "get(0) rejection must mention --collections; got: {}",
            err.0
        );
        // With --collections, plan_query_with_opts must succeed.
        let collections_opts = crate::opts::AnalyzeOptions {
            collections: true,
            ..crate::opts::AnalyzeOptions::default()
        };
        assert!(
            plan_query_with_opts(&q, crate::query::DEFAULT_PATH_DEPTH_CAP, &collections_opts)
                .is_ok(),
            "get(0) must be accepted with --collections"
        );
    }

    // D5: guard against over-rejection — supported methods still plan cleanly,
    // including a method used in a WHERE predicate.
    #[test]
    fn method_supported_names_ok() {
        pq(&parse("SELECT i.intValue() FROM java.lang.Integer i").unwrap())
            .expect("intValue() is supported and must plan");
        pq(&parse("SELECT s.getName() FROM java.lang.String s").unwrap())
            .expect("getName() is supported and must plan");
        pq(&parse("SELECT * FROM java.lang.Integer i WHERE i.intValue() = 1").unwrap())
            .expect("supported method in WHERE must plan");
    }

    // MAT gap #5: a quoted FROM that is an invalid regex now falls back to a
    // literal match instead of a hard plan-time error. "[" matches the literal
    // class name "[" (after regex::escape).
    #[test]
    fn bad_from_regex_falls_back_to_literal_at_plan_time() {
        let q = parse(r#"SELECT * FROM "[""#).expect("parses; regex is validated at plan");
        let plan = pq(&q).expect("invalid regex falls back to literal match — no plan error");
        // The plan is a histogram-only check (no instances to scan for class "[").
        let _ = plan;
    }

    // A valid quoted FROM regex plans cleanly (as a histogram-only aggregate).
    #[test]
    fn good_from_regex_plans_ok() {
        let plan = pq(&parse(r#"SELECT COUNT(*) FROM "java\.lang\..*""#).unwrap()).unwrap();
        assert_eq!(plan.kind, StageKind::HistogramOnly);
    }

    // `FROM OBJECTS <addr>` projections plan as a SingleScan: the single-object
    // dense-index gate lives in the SingleScan visit path.
    #[test]
    fn plan_from_objects_projection_is_single_scan() {
        let plan = pq(&parse("SELECT @objectAddress FROM OBJECTS 0x10").unwrap()).unwrap();
        assert_eq!(plan.kind, StageKind::SingleScan);
    }

    // `COUNT(*) FROM OBJECTS <addr>` must NOT take the histogram fast path (which
    // counts by class name and cannot express the single-index gate); it routes to
    // SingleScan so the aggregate folds over at most one matched object (≤ 1).
    #[test]
    fn plan_count_from_objects_is_single_scan_not_histogram() {
        let plan = pq(&parse("SELECT COUNT(*) FROM OBJECTS 0x10").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "COUNT(*) FROM OBJECTS must route to SingleScan (single-index gate), \
             not the class-name histogram"
        );
        assert!(!plan.needs.histogram);
    }

    #[test]
    fn single_scan_scalar_needs() {
        let plan = pq(&parse("SELECT @objectId FROM C WHERE count > 3").unwrap()).unwrap();
        assert_eq!(plan.kind, StageKind::SingleScan);
        assert!(plan.needs.instance_scalar);
        assert!(!plan.needs.instance_string);
    }

    #[test]
    fn string_projection_sets_string_need() {
        let plan = pq(&parse("SELECT @displayName FROM java.lang.String").unwrap()).unwrap();
        assert!(plan.needs.instance_string);
    }

    #[test]
    fn retained_heap_size_now_parses() {
        assert!(parse("SELECT @retainedHeapSize FROM C").is_ok());
    }

    #[test]
    fn retained_in_select_sets_retained_need_and_p3_finalize() {
        let plan = pq(&parse("SELECT @retainedHeapSize FROM C").unwrap()).unwrap();
        assert!(
            plan.needs.retained,
            "SELECT @retainedHeapSize must arm the retained need"
        );
        assert_eq!(plan.finalize_at, Phase::P3);
        assert_eq!(plan.late_ops, vec![StageOp::JoinRetained]);
    }
    #[test]
    fn retained_in_where_is_cross_phase() {
        let plan =
            pq(&parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 1024").unwrap()).unwrap();
        assert!(plan.needs.retained);
        assert_eq!(plan.finalize_at, Phase::P3);
    }
    #[test]
    fn retained_in_order_by_is_cross_phase() {
        let plan =
            pq(&parse("SELECT @objectId FROM C ORDER BY @retainedHeapSize DESC").unwrap()).unwrap();
        assert!(plan.needs.retained);
        assert_eq!(plan.finalize_at, Phase::P3);
        assert_eq!(plan.late_ops, vec![StageOp::JoinRetained]);
    }
    #[test]
    fn non_retained_query_finalizes_in_p1() {
        let plan = pq(&parse("SELECT @objectId FROM C WHERE count > 3").unwrap()).unwrap();
        assert!(!plan.needs.retained);
        assert_eq!(plan.finalize_at, Phase::P1);
        assert!(plan.late_ops.is_empty());
    }

    #[test]
    fn array_index_sets_array_index_need_and_p2() {
        // `s.value[999999]` should set needs.array_index = true and finalize_at = P2.
        let q = parse("SELECT s.value[999999] AS elem FROM java.lang.String s LIMIT 3").unwrap();
        // Inspect the parsed select item
        println!("select[0] = {:?}", q.select[0]);
        let plan = pq(&q).unwrap();
        println!("finalize_at = {:?}", plan.finalize_at);
        println!("needs.array_index = {}", plan.needs.array_index);
        assert!(
            plan.needs.array_index,
            "array index must set needs.array_index"
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P2,
            "array index must finalize at P2"
        );
        // late_ops must contain ResolveArrayIndex
        assert!(
            plan.late_ops
                .iter()
                .any(|op| matches!(op, StageOp::ResolveArrayIndex)),
            "array index must emit ResolveArrayIndex late op, got: {:?}",
            plan.late_ops
        );
    }

    #[test]
    fn distinct_now_plans() {
        // DISTINCT is no longer rejected at plan time; the plan must succeed.
        let plan = pq(&parse("SELECT DISTINCT * FROM C").unwrap());
        assert!(
            plan.is_ok(),
            "DISTINCT should plan successfully, got: {:?}",
            plan.unwrap_err()
        );
    }

    #[test]
    fn distinct_with_limit_plans_ok() {
        let plan = pq(&parse("SELECT DISTINCT @objectId FROM C LIMIT 5").unwrap());
        assert!(
            plan.is_ok(),
            "DISTINCT LIMIT should plan, got: {:?}",
            plan.unwrap_err()
        );
        // For a DISTINCT query, scan-time limit is cleared so all rows flow through
        // for dedup; the limit is applied post-dedup at the choke point.
        let plan = plan.unwrap();
        assert_eq!(
            plan.limit, None,
            "scan-time limit must be cleared for DISTINCT"
        );
    }

    #[test]
    fn non_distinct_limit_unchanged() {
        // Non-DISTINCT queries must keep their scan-time limit (invariant guard).
        let plan = pq(&parse("SELECT @objectId FROM C LIMIT 7").unwrap()).unwrap();
        assert_eq!(
            plan.limit,
            Some(7),
            "non-distinct limit must pass through unchanged"
        );
    }

    #[test]
    fn predicates_ordered_cheapest_first() {
        let q = parse("SELECT * FROM C WHERE name = \"x\" AND count > 1").unwrap();
        let plan = pq(&q).unwrap();
        let plan = crate::query::optimize::optimize(
            plan,
            &q,
            &crate::query::optimize::SchemaStats::default(),
        );
        assert!(matches!(
            plan.where_terms.first(),
            Some(Conjunct {
                cost: PredCost::Scalar,
                ..
            })
        ));
    }

    // --- Additional tests requested by the user ---

    #[test]
    fn plan_dominators_emits_dominator_children_stage() {
        let plan = pq(&parse("SELECT dominators(s) FROM java.lang.String s").unwrap()).unwrap();
        assert!(matches!(plan.carry, CarryLayout::IndexOnly));
        assert_eq!(plan.late_ops.len(), 1);
        assert!(matches!(
            plan.late_ops[0],
            StageOp::DominatorChildren { .. }
        ));
        assert_eq!(plan.finalize_at, Phase::P3);
        assert!(plan.needs.dominator_children);
    }
    #[test]
    fn plan_dominators_unknown_alias_rejected() {
        let err = pq(&parse("SELECT dominators(x) FROM java.lang.String s").unwrap()).unwrap_err();
        assert!(err.to_string().contains("unknown alias 'x'"), "got: {err}");
    }
    #[test]
    fn plan_dominatorof_emits_dominator_of_stage() {
        let plan = pq(&parse("SELECT dominatorof(s) FROM java.lang.String s").unwrap()).unwrap();
        assert_eq!(plan.late_ops.len(), 1);
        assert!(matches!(plan.late_ops[0], StageOp::DominatorOf));
        assert_eq!(plan.finalize_at, Phase::P3);
        assert!(plan.needs.dominator_children);
    }
    #[test]
    fn plan_dominatorof_in_mixed_select_arms_dominator_tree() {
        // dominatorof(x) alongside other SELECT items must still arm the
        // dominator tree and reach P3 — previously fell through to Null.
        let plan = pq(&parse(
            "SELECT dominatorof(x) AS dom_idx, classof(x) AS class \
                 FROM INSTANCEOF java.lang.Object x",
        )
        .unwrap())
        .unwrap();
        assert_eq!(plan.finalize_at, Phase::P3);
        assert!(
            plan.needs.dominator_children,
            "dominator_children must be armed"
        );
        assert!(
            plan.late_ops.contains(&StageOp::JoinRetained),
            "JoinRetained must be present to enter the P3 late window"
        );
    }
    #[test]
    fn plan_dominatorof_in_where_arms_dominator_tree() {
        let plan = pq(&parse(
            "SELECT classof(x) AS class FROM INSTANCEOF java.lang.Object x \
                 WHERE dominatorof(x) = 0",
        )
        .unwrap())
        .unwrap();
        assert_eq!(plan.finalize_at, Phase::P3);
        assert!(
            plan.needs.dominator_children,
            "dominator_children must be armed"
        );
    }
    #[test]
    fn plan_inbounds_emits_edge_lookup_inbound() {
        let plan = pq(&parse("SELECT @inbounds FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(
            plan.late_ops,
            vec![StageOp::EdgeLookup {
                dir: EdgeDir::Inbound
            }]
        );
        assert_eq!(plan.finalize_at, Phase::P2);
        assert!(matches!(plan.carry, CarryLayout::IndexOnly));
        // The edge lookup does not arm the dominator-children CSR.
        assert!(!plan.needs.dominator_children);
    }
    #[test]
    fn plan_outbounds_emits_edge_lookup_outbound() {
        let plan = pq(&parse("SELECT @outbounds FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(
            plan.late_ops,
            vec![StageOp::EdgeLookup {
                dir: EdgeDir::Outbound
            }]
        );
        assert_eq!(plan.finalize_at, Phase::P2);
        assert!(matches!(plan.carry, CarryLayout::IndexOnly));
        assert!(!plan.needs.dominator_children);
    }
    #[test]
    fn plan_star_select_does_not_emit_edge_lookup() {
        // Regression guard: the @inbounds/@outbounds special-case must NOT fire
        // for a plain non-edge select — no EdgeLookup, empty late_ops.
        let plan = pq(&parse("SELECT * FROM java.lang.String").unwrap()).unwrap();
        assert!(
            !plan
                .late_ops
                .iter()
                .any(|op| matches!(op, StageOp::EdgeLookup { .. })),
            "SELECT * must not emit an EdgeLookup op, got: {:?}",
            plan.late_ops
        );
        assert!(
            plan.late_ops.is_empty(),
            "SELECT * must have empty late_ops, got: {:?}",
            plan.late_ops
        );
    }

    #[test]
    fn plan_retained_set_emits_retained_set_stage() {
        let plan = pq(&parse("SELECT s AS RETAINED SET FROM java.lang.String s").unwrap()).unwrap();
        assert!(matches!(plan.late_ops[0], StageOp::RetainedSet { .. }));
        assert_eq!(plan.finalize_at, Phase::P3);
        assert!(plan.needs.dominator_children);
    }
    #[test]
    fn plan_retained_set_with_aggregate_rejected() {
        let err = pq(&parse("SELECT count(s) AS RETAINED SET FROM java.lang.String s").unwrap())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("RETAINED SET cannot be combined with aggregate"),
            "got: {err}"
        );
    }

    #[test]
    fn plan_percentile_over_scan_attr_ok() {
        // PERCENTILE over a plain scan-time attribute plans fine (no late phase).
        let plan = pq(&parse("SELECT PERCENTILE(@usedHeapSize, 95) FROM C").unwrap()).unwrap();
        assert_eq!(
            plan.finalize_at,
            Phase::P1,
            "percentile over @usedHeapSize is scan-time"
        );
        assert!(
            plan.late_ops.is_empty(),
            "no late ops, got: {:?}",
            plan.late_ops
        );
    }

    #[test]
    fn plan_percentile_over_retained_rejected() {
        let err =
            pq(&parse("SELECT PERCENTILE(@retainedHeapSize, 95) FROM C").unwrap()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("PERCENTILE/MEDIAN cannot be combined with @retainedHeapSize"),
            "got: {msg}"
        );
        assert!(
            msg.contains("@shallowHeapSize"),
            "hint should mention @shallowHeapSize, got: {msg}"
        );
        assert!(
            !msg.contains("@usedHeapSize"),
            "hint should not mention @usedHeapSize, got: {msg}"
        );
    }

    #[test]
    fn plan_median_over_retained_rejected() {
        let err = pq(&parse("SELECT MEDIAN(@retainedHeapSize) FROM C").unwrap()).unwrap_err();
        assert!(
            err.to_string()
                .contains("PERCENTILE/MEDIAN cannot be combined with @retainedHeapSize"),
            "got: {err}"
        );
    }

    #[test]
    fn refpath_in_where_is_predicate_critical() {
        use crate::query::ast::RefRole;
        let q = parse("SELECT * FROM Node x WHERE x.parent.id = 7").unwrap();
        let plan = pq(&q).unwrap();
        assert!(plan.needs.ref_walk, "ref_walk need must be set");
        assert!(
            plan.late_ops.iter().any(|op| matches!(
                op,
                StageOp::RefWalkResolve {
                    role: RefRole::PredicateCritical,
                    ..
                }
            )),
            "expected a PredicateCritical RefWalkResolve op, got {:?}",
            plan.late_ops
        );
        // A predicate-critical refwalk resolves at P2 (before row filtering).
        assert_eq!(plan.finalize_at, Phase::P2);
    }

    #[test]
    fn refpath_projection_only_defers() {
        use crate::query::ast::RefRole;
        let q = parse("SELECT x.parent.name FROM Node x").unwrap();
        let plan = pq(&q).unwrap();
        assert!(plan.needs.ref_walk, "ref_walk need must be set");
        assert!(
            plan.late_ops.iter().any(|op| matches!(
                op,
                StageOp::RefWalkResolve {
                    role: RefRole::ProjectionOnly,
                    ..
                }
            )),
            "expected a ProjectionOnly RefWalkResolve op, got {:?}",
            plan.late_ops
        );
        assert_eq!(plan.finalize_at, Phase::P2);
    }

    #[test]
    fn refpath_emits_one_resolve_op_per_hop() {
        // `x.a.b.c` after alias-strip has hops [a, b] and tail c → 2 resolve ops.
        let q = parse("SELECT x.a.b.c FROM Node x").unwrap();
        let plan = pq(&q).unwrap();
        let hops = plan
            .late_ops
            .iter()
            .filter(|op| matches!(op, StageOp::RefWalkResolve { .. }))
            .count();
        assert_eq!(
            hops, 2,
            "one RefWalkResolve op per hop, got {:?}",
            plan.late_ops
        );
    }

    #[test]
    fn refpath_with_retained_stays_p3() {
        // A refwalk combined with a P3 need (retained) keeps finalize_at at P3
        // (the later phase wins); ref_walk is still armed.
        let q = parse(
            "SELECT x.parent.name, @retainedHeapSize FROM Node x ORDER BY @retainedHeapSize DESC",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        assert!(plan.needs.ref_walk);
        assert!(plan.needs.retained);
        assert_eq!(
            plan.finalize_at,
            Phase::P3,
            "P3 (retained) must win over P2"
        );
    }

    #[test]
    fn value_array_lowers_to_refwalk() {
        // @valueArray on java.lang.String must lower to a 1-hop RefPath ("value"
        // field) and arm ref_walk with exactly one RefWalkResolve op.
        let q = parse("SELECT @valueArray FROM java.lang.String s").unwrap();
        let plan = pq(&q).unwrap();
        assert!(
            plan.needs.ref_walk,
            "@valueArray must arm ref_walk; plan needs: {:?}",
            plan.needs
        );
        let resolve_ops: Vec<_> = plan
            .late_ops
            .iter()
            .filter(|op| matches!(op, StageOp::RefWalkResolve { .. }))
            .collect();
        assert_eq!(
            resolve_ops.len(),
            1,
            "@valueArray (1 hop) must emit exactly one RefWalkResolve op; late_ops: {:?}",
            plan.late_ops
        );
        assert_eq!(plan.finalize_at, Phase::P2, "@valueArray resolves at P2");
    }

    #[test]
    fn group_by_refpath_uses_carry_and_ref_walk() {
        // GROUP BY on a RefPath hop must arm ref_walk, emit RefWalkResolve ops,
        // and set finalize_at = P2 so the late-phase GROUP BY aggregator runs.
        let q = parse(
            "SELECT s.value.@objectAddress, COUNT(*) FROM java.lang.String s \
             GROUP BY s.value.@objectAddress",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(plan.kind, StageKind::GroupBy);
        assert!(
            plan.needs.ref_walk,
            "GROUP BY RefPath must arm ref_walk; plan needs: {:?}",
            plan.needs
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P2,
            "GROUP BY RefPath must finalize at P2"
        );
        let resolve_ops: Vec<_> = plan
            .late_ops
            .iter()
            .filter(|op| matches!(op, StageOp::RefWalkResolve { .. }))
            .collect();
        assert!(
            !resolve_ops.is_empty(),
            "GROUP BY RefPath must emit at least one RefWalkResolve op"
        );
    }

    #[test]
    fn group_by_value_array_uses_carry_and_ref_walk() {
        // @valueArray in GROUP BY must also route through carry/late-phase.
        let q = parse("SELECT @valueArray, COUNT(*) FROM java.lang.String s GROUP BY @valueArray")
            .unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(plan.kind, StageKind::GroupBy);
        assert!(
            plan.needs.ref_walk,
            "GROUP BY @valueArray must arm ref_walk"
        );
        assert_eq!(plan.finalize_at, Phase::P2);
    }

    #[test]
    fn union_arity_mismatch_rejected() {
        let q = parse("SELECT @objectId FROM java.lang.String UNION SELECT @objectId, @usedHeapSize FROM java.lang.Integer").unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0
                .contains("UNION branches must project the same number of columns"),
            "got: {}",
            err.0
        );
        assert!(
            err.0.contains('1') && err.0.contains('2'),
            "message names both arities: {}",
            err.0
        );
    }
    #[test]
    fn union_retained_set_arm_rejected() {
        let q = parse(
            "SELECT * FROM java.lang.String UNION SELECT * AS RETAINED SET FROM java.lang.Integer",
        )
        .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(err.0.contains("RETAINED SET"), "got: {}", err.0);
    }
    #[test]
    fn union_retained_set_head_rejected() {
        let q = parse(
            "SELECT * AS RETAINED SET FROM java.lang.String UNION SELECT * FROM java.lang.Integer",
        )
        .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(err.0.contains("RETAINED SET"), "got: {}", err.0);
    }
    #[test]
    fn union_aggregate_arm_rejected() {
        let q =
            parse("SELECT * FROM java.lang.String UNION SELECT COUNT(*) FROM java.lang.Integer")
                .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0.contains("aggregates are not allowed in a UNION"),
            "got: {}",
            err.0
        );
    }
    #[test]
    fn union_two_branches_plans() {
        let q =
            parse("SELECT * FROM java.lang.String UNION SELECT * FROM java.lang.Integer").unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(plan.union_branches.len(), 1);
        assert_eq!(plan.select_arity, 1); // Star = arity 1 sentinel (whole-row)
        assert!(
            plan.union_branches[0].union_branches.is_empty(),
            "branch plans stay flat"
        );
    }
    #[test]
    fn non_union_plan_has_empty_branches() {
        let plan = pq(&parse("SELECT @objectId, name FROM C").unwrap()).unwrap();
        assert!(plan.union_branches.is_empty());
        assert_eq!(plan.select_arity, 2);
    }

    #[test]
    fn classof_projection_sets_runtime_type() {
        let plan = pq(&parse("SELECT classof(s) FROM java.lang.String s").unwrap()).unwrap();
        assert!(plan.needs.runtime_type);
        assert!(!plan.needs.instance_string);
        assert!(!plan.needs.instance_scalar);
    }

    #[test]
    fn instanceof_where_sets_runtime_type_and_type_cost() {
        let plan =
            pq(&parse("SELECT * FROM C WHERE s INSTANCEOF java.lang.String").unwrap()).unwrap();
        assert!(plan.needs.runtime_type);
        assert!(matches!(
            plan.where_terms.first(),
            Some(Conjunct {
                cost: PredCost::Type,
                ..
            })
        ));
    }

    #[test]
    fn displayname_compare_sets_string_need_and_str_cost() {
        let plan = pq(&parse("SELECT * FROM C WHERE @displayName = \"foo\"").unwrap()).unwrap();
        assert!(plan.needs.instance_string);
        assert!(matches!(
            plan.where_terms.first(),
            Some(Conjunct {
                cost: PredCost::Str,
                ..
            })
        ));
    }

    #[test]
    fn mixed_where_full_cheapest_first_order() {
        // Written worst-first on purpose: Ref (field-string), Scalar, Type.
        // `name = "x"` is promoted to RefPath+ToString, so its cost is Ref (rank 3).
        // Expect Type, Scalar, Ref after optimize.
        let q = parse(
            "SELECT * FROM C WHERE name = \"x\" AND count > 1 \
             AND s INSTANCEOF java.lang.String",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        let plan = crate::query::optimize::optimize(
            plan,
            &q,
            &crate::query::optimize::SchemaStats::default(),
        );
        let costs: Vec<PredCost> = plan.where_terms.iter().map(|c| c.cost).collect();
        assert_eq!(
            costs,
            vec![PredCost::Type, PredCost::Scalar, PredCost::Ref],
            "got: {costs:?}"
        );
        assert!(plan.needs.instance_scalar);
        // `name = "x"` is promoted to RefPath+ToString; needs.string_values is armed, not instance_string.
        assert!(plan.needs.string_values);
        assert!(plan.needs.runtime_type);
    }

    #[test]
    fn explain_lists_kind_and_needs() {
        let plan = pq(&parse("SELECT @objectId FROM C WHERE count > 3").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("SingleScan"));
        assert!(text.contains("needs:"));
        assert!(text.contains("where:"));
    }

    #[test]
    fn explain_histogram_only_no_where() {
        let plan = pq(&parse("SELECT COUNT(*) FROM java.lang.String").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("HistogramOnly"), "got: {text}");
        assert!(text.contains("histogram"), "got: {text}");
        assert!(!text.contains("where:"), "got: {text}");
        assert!(!text.contains("limit:"), "got: {text}");
    }

    #[test]
    fn explain_shows_limit() {
        let plan = pq(&parse("SELECT * FROM C LIMIT 10").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("limit: 10"), "got: {text}");
    }

    #[test]
    fn explain_no_needs_shows_none() {
        // @objectId does not arm any field-decode need; no WHERE either.
        let plan = pq(&parse("SELECT @objectId FROM C").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("needs: none"), "got: {text}");
    }

    #[test]
    fn explain_summary_line_is_first() {
        let plan = pq(&parse("SELECT * FROM C WHERE count > 3").unwrap()).unwrap();
        let text = plan.explain();
        let first_line = text.lines().next().unwrap_or("");
        assert!(
            first_line.starts_with("summary:"),
            "first line should be summary:, got: {first_line}"
        );
    }

    #[test]
    fn explain_human_readable_needs_instance_scalar() {
        let plan = pq(&parse("SELECT count FROM C").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("field values (blob decode)"), "got: {text}");
        assert!(
            !text.contains("instance_scalar"),
            "raw name should not appear, got: {text}"
        );
    }

    #[test]
    fn explain_human_readable_needs_retained() {
        let plan = pq(&parse("SELECT @retainedHeapSize FROM C").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("retained heap (dominators)"), "got: {text}");
    }

    #[test]
    fn explain_order_sensitive_shown_when_true() {
        let plan = pq(&parse("SELECT * FROM C ORDER BY count DESC").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("order_sensitive: true"), "got: {text}");
    }

    #[test]
    fn explain_carry_shown() {
        let plan = pq(&parse("SELECT @retainedHeapSize FROM C").unwrap()).unwrap();
        let text = plan.explain();
        assert!(text.contains("carry:"), "got: {text}");
    }

    #[test]
    fn rejects_nested_aggregate() {
        let err = pq(&parse("SELECT COUNT(SUM(x)) FROM C").unwrap()).unwrap_err();
        assert!(err.0.to_lowercase().contains("aggregate"), "got: {}", err.0);
    }

    #[test]
    fn aggregate_with_where_is_single_scan() {
        // An aggregate that also filters cannot use the pre-built histogram.
        let plan = pq(&parse("SELECT COUNT(*) FROM C WHERE count > 1").unwrap()).unwrap();
        assert_eq!(plan.kind, StageKind::SingleScan);
        assert!(!plan.needs.histogram);
    }

    // --- Field validation (unknown-field rejection) ---

    struct FakeSchema {
        class: &'static str,
        fields: Vec<&'static str>,
    }
    impl FieldSchema for FakeSchema {
        fn class_field_names(&self, exact_class_name: &str) -> Option<Vec<String>> {
            if exact_class_name.replace('/', ".") == self.class {
                Some(self.fields.iter().map(|s| s.to_string()).collect())
            } else {
                None
            }
        }
    }

    #[test]
    fn validate_accepts_known_field() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash", "value"],
        };
        let q = parse("SELECT count FROM java.lang.String WHERE hash > 0").unwrap();
        assert!(validate_fields(&q, &schema).is_ok());
    }

    #[test]
    fn validate_rejects_unknown_select_field() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        let q = parse("SELECT bogusfield FROM java.lang.String").unwrap();
        let err = validate_fields(&q, &schema).unwrap_err();
        assert!(err.0.contains("unknown field"), "got: {}", err.0);
        assert!(err.0.contains("bogusfield"), "got: {}", err.0);
        assert!(err.0.contains("java.lang.String"), "got: {}", err.0);
        // Actionable: lists the known fields.
        assert!(
            err.0.contains("count"),
            "should list known fields: {}",
            err.0
        );
    }

    #[test]
    fn validate_rejects_unknown_where_field() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count"],
        };
        let q = parse("SELECT * FROM java.lang.String WHERE nope > 3").unwrap();
        let err = validate_fields(&q, &schema).unwrap_err();
        assert!(err.0.contains("unknown field"), "got: {}", err.0);
        assert!(err.0.contains("nope"), "got: {}", err.0);
    }

    #[test]
    fn validate_strips_alias_before_lookup() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        // `s.count`/`s.hash` must resolve as bare `count`/`hash`.
        let q = parse("SELECT s.count FROM java.lang.String s WHERE s.hash > 0").unwrap();
        assert!(validate_fields(&q, &schema).is_ok());
        // Alias-stripped unknown field is still rejected, reported bare.
        let q2 = parse("SELECT s.bogus FROM java.lang.String s").unwrap();
        let err = validate_fields(&q2, &schema).unwrap_err();
        assert!(err.0.contains("unknown field `bogus`"), "got: {}", err.0);
    }

    #[test]
    fn validate_accepts_bare_alias_reference() {
        // A bare reference to the FROM alias (`SELECT s ... String s`, as
        // emitted by `AS RETAINED SET`) denotes the whole object, not a field,
        // so it must not be validated as (and rejected as) an unknown field.
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        let q = parse("SELECT s FROM java.lang.String s").unwrap();
        assert!(
            validate_fields(&q, &schema).is_ok(),
            "bare alias must be accepted"
        );
        let q2 = parse("SELECT s AS RETAINED SET FROM java.lang.String s").unwrap();
        assert!(
            validate_fields(&q2, &schema).is_ok(),
            "AS RETAINED SET bare alias must be accepted"
        );
    }

    #[test]
    fn validate_rejects_unknown_order_by_field() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        let q = parse("SELECT * FROM java.lang.String ORDER BY bogus").unwrap();
        let err = validate_fields(&q, &schema).unwrap_err();
        assert!(err.0.contains("unknown field"), "got: {}", err.0);
        assert!(err.0.contains("bogus"), "got: {}", err.0);
    }

    #[test]
    fn validate_accepts_known_order_by_field() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        let q = parse("SELECT * FROM java.lang.String ORDER BY count DESC").unwrap();
        assert!(validate_fields(&q, &schema).is_ok());
    }

    #[test]
    fn validate_accepts_order_by_select_alias() {
        // ORDER BY <name> where <name> is a SELECT column alias must not be
        // rejected as an unknown field — it references an output column, not
        // a raw heap field.  This covers the common pattern:
        //   SELECT @retainedHeapSize AS bytes ... ORDER BY bytes DESC
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["value", "coder", "hash"],
        };
        let q =
            parse("SELECT @retainedHeapSize AS bytes FROM java.lang.String ORDER BY bytes DESC")
                .unwrap();
        assert!(
            validate_fields(&q, &schema).is_ok(),
            "alias in ORDER BY must be accepted"
        );

        // Also works when combined with toString() (the original failing case).
        let q = parse(
            "SELECT toString(s) AS value, @retainedHeapSize AS bytes FROM java.lang.String s ORDER BY bytes DESC LIMIT 5",
        )
        .unwrap();
        assert!(
            validate_fields(&q, &schema).is_ok(),
            "toString + alias ORDER BY must be accepted"
        );
    }

    #[test]
    fn validate_accepts_same_select_alias_expression() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        let q = parse("SELECT count AS c, c + 1 FROM java.lang.String").unwrap();
        assert!(
            validate_fields(&q, &schema).is_ok(),
            "same-SELECT alias expression should be accepted"
        );
    }

    #[test]
    fn validate_skips_glob_from() {
        // Glob FROM classes vary per instance; field validation is skipped.
        let schema = FakeSchema {
            class: "irrelevant",
            fields: vec![],
        };
        let q = parse("SELECT anything FROM com.acme.*").unwrap();
        assert!(validate_fields(&q, &schema).is_ok());
    }

    #[test]
    fn validate_skips_unresolvable_class() {
        // Unknown class → schema returns None → we can't prove a field missing.
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count"],
        };
        let q = parse("SELECT whatever FROM com.other.Unknown").unwrap();
        assert!(validate_fields(&q, &schema).is_ok());
    }

    #[test]
    fn validate_ignores_builtin_attrs() {
        // @-attrs are not bare fields and must never be flagged.
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec![],
        };
        let q =
            parse("SELECT @objectId, @usedHeapSize, @displayName FROM java.lang.String").unwrap();
        assert!(validate_fields(&q, &schema).is_ok());
    }

    #[test]
    fn validate_entries_virtual_columns_accepted() {
        // `index`/`element` and `key`/`value` are virtual columns produced by
        // FROM ENTRIES expansion, not actual fields on the collection class.
        // validate_fields must let them through.
        let schema = FakeSchema {
            class: "java.util.ArrayList",
            fields: vec!["elementData", "size", "modCount"],
        };
        let q = parse("SELECT x.index, x.element FROM ENTRIES java.util.ArrayList x").unwrap();
        assert!(
            validate_fields(&q, &schema).is_ok(),
            "FROM ENTRIES virtual columns index/element must pass field validation"
        );
        let q2 = parse("SELECT x.key, x.value FROM ENTRIES java.util.HashMap x").unwrap();
        assert!(
            validate_fields(&q2, &schema).is_ok(),
            "FROM ENTRIES virtual columns key/value must pass field validation"
        );
    }

    // ---------- correlated-subquery rejection (Task 22) ----------

    #[test]
    fn correlated_from_subquery_rejected() {
        // inner references outer alias `s` via a dotted LHS head `s.y` it doesn't
        // bind (its own alias is `o`). RHS must be a literal in our grammar, so
        // correlation surfaces on the compared attribute, not the value.
        let q = parse("SELECT * FROM (SELECT * FROM java.lang.Object o WHERE s.y > 0) x").unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0.contains("correlated") || err.0.contains("references"),
            "got: {}",
            err.0
        );
    }

    #[test]
    fn noncorrelated_from_subquery_ok() {
        let q =
            parse("SELECT * FROM (SELECT * FROM java.lang.String s WHERE s.count > 0) x").unwrap();
        assert!(pq(&q).is_ok());
    }

    #[test]
    fn correlated_in_subquery_rejected() {
        // The IN-subquery's inner references an unbound dotted head `t.v`.
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectAddress IN \
             (SELECT * FROM java.lang.Integer i WHERE t.v > 0)",
        )
        .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0.contains("correlated") || err.0.contains("references"),
            "got: {}",
            err.0
        );
    }

    #[test]
    fn noncorrelated_in_subquery_ok() {
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectAddress IN \
             (SELECT @objectAddress FROM java.lang.Integer i WHERE i.v > 0)",
        )
        .unwrap();
        assert!(pq(&q).is_ok());
    }

    #[test]
    fn referenced_alias_heads_skips_own_alias_and_bare_fields() {
        // `s.count` head `s` is the bound alias (excluded); `count` is bare (no head).
        let q = parse("SELECT s.count FROM java.lang.String s WHERE count > 0").unwrap();
        assert!(referenced_alias_heads(&q, &[]).is_empty());
    }

    #[test]
    fn referenced_alias_heads_collects_foreign_head() {
        let q = parse("SELECT * FROM java.lang.String s WHERE s.a = 1 AND t.b = 2").unwrap();
        let heads = referenced_alias_heads(&q, &[]);
        assert!(
            heads.contains("t"),
            "expected foreign head `t`, got: {heads:?}"
        );
        assert!(!heads.contains("s"), "bound alias `s` must be excluded");
    }

    // ---------- subquery plan wiring (Task 23, Steps 5-6) ----------

    #[test]
    fn from_subquery_scalar_projection_accepted() {
        // BUG-8: scalar projection in FROM-subqueries is now accepted.
        let q = parse("SELECT * FROM (SELECT n FROM java.lang.String s) x").unwrap();
        let plan = pq(&q).unwrap();
        assert!(
            plan.from_subplan.is_some(),
            "FROM-subquery must plan an inner subplan"
        );
    }

    #[test]
    fn from_subquery_star_projection_accepted() {
        let q = parse("SELECT * FROM (SELECT * FROM java.lang.String s) x").unwrap();
        let plan = pq(&q).unwrap();
        assert!(
            plan.from_subplan.is_some(),
            "FROM-subquery must plan an inner subplan"
        );
        assert!(plan.in_subplans.is_empty());
    }

    #[test]
    fn from_subquery_objectid_projection_accepted() {
        let q = parse("SELECT * FROM (SELECT @objectId FROM java.lang.String s) x").unwrap();
        let plan = pq(&q).unwrap();
        assert!(plan.from_subplan.is_some());
    }

    #[test]
    fn from_subquery_address_projection_accepted() {
        // BUG-8: projected FROM-subquery columns are allowed, including
        // @objectAddress, so outer query layers can consume projected scalars.
        let q = parse("SELECT * FROM (SELECT @objectAddress FROM java.lang.String s) x").unwrap();
        let plan = pq(&q).unwrap();
        assert!(plan.from_subplan.is_some());
    }

    #[test]
    fn from_subquery_aggregate_rejected() {
        // Pure COUNT(*) FROM subquery is now supported via CountFromSubquery.
        let q = parse("SELECT COUNT(*) FROM (SELECT * FROM java.lang.String s) x").unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(
            plan.kind,
            crate::query::plan::StageKind::CountFromSubquery,
            "SELECT COUNT(*) FROM subquery must plan as CountFromSubquery"
        );

        // Non-pure aggregates over a FROM-subquery are still rejected.
        let q2 =
            parse("SELECT SUM(@usedHeapSize) FROM (SELECT * FROM java.lang.String s) x").unwrap();
        let err = pq(&q2).unwrap_err();
        assert!(
            err.0
                .contains("aggregates over a FROM-subquery are not supported"),
            "non-COUNT(*) aggregate should still be rejected, got: {}",
            err.0
        );
    }

    #[test]
    fn in_subquery_non_address_projection_rejected() {
        // The inner projects a non-identity value; IN compares addresses or dense
        // indices, so a non-@objectAddress/non-@objectId inner must be rejected.
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectAddress IN \
             (SELECT @usedHeapSize FROM java.lang.Integer i)",
        )
        .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0
                .contains("IN-subquery must select a single identity column"),
            "got: {}",
            err.0
        );
    }

    #[test]
    fn in_subquery_objectid_projection_accepted() {
        // `@objectId IN (SELECT @objectId FROM ...)` must now be accepted.
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectId IN \
             (SELECT @objectId FROM java.lang.Integer i)",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(
            plan.in_subplans.len(),
            1,
            "expected one IN subplan, got {}",
            plan.in_subplans.len()
        );
    }

    #[test]
    fn in_subquery_address_projection_accepted() {
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectAddress IN \
             (SELECT @objectAddress FROM java.lang.Integer i)",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(
            plan.in_subplans.len(),
            1,
            "one IN-subquery must plan one InSubplan"
        );
        assert!(plan.from_subplan.is_none(), "no FROM-subquery here");
        assert_eq!(plan.in_subplans[0].lhs, Attr::ObjectAddress);
    }

    #[test]
    fn in_subquery_objectid_outer_objectaddress_inner_rejected() {
        // E-12: mixing @objectId outer with @objectAddress inner silently produced
        // zero matches because dense index ≠ heap address. Must be rejected at plan time.
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectId IN \
             (SELECT @objectAddress FROM java.lang.Integer i)",
        )
        .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0.contains("type mismatch"),
            "expected type-mismatch error, got: {}",
            err.0
        );
    }

    #[test]
    fn in_subquery_objectaddress_outer_objectid_inner_rejected() {
        // E-12: mixing @objectAddress outer with @objectId inner must also be rejected.
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectAddress IN \
             (SELECT @objectId FROM java.lang.Integer i)",
        )
        .unwrap();
        let err = pq(&q).unwrap_err();
        assert!(
            err.0.contains("type mismatch"),
            "expected type-mismatch error, got: {}",
            err.0
        );
    }

    #[test]
    fn plain_query_has_no_subplans() {
        let plan = pq(&parse("SELECT @objectId FROM C").unwrap()).unwrap();
        assert!(plan.from_subplan.is_none());
        assert!(plan.in_subplans.is_empty());
    }

    #[test]
    fn two_in_subqueries_plan_two_subplans() {
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE \
             @objectAddress IN (SELECT @objectAddress FROM A a) AND \
             @objectAddress IN (SELECT @objectAddress FROM B b)",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(plan.in_subplans.len(), 2);
    }

    #[test]
    fn not_in_subquery_parses_and_plans() {
        let q = parse(
            "SELECT * FROM java.lang.String s WHERE @objectAddress NOT IN \
             (SELECT @objectAddress FROM java.lang.Integer i)",
        )
        .unwrap();
        let plan = pq(&q).unwrap();
        assert_eq!(
            plan.in_subplans.len(),
            1,
            "NOT IN subquery must plan one InSubplan (the Not wraps it)"
        );
        assert_eq!(plan.in_subplans[0].lhs, Attr::ObjectAddress);
        // The WHERE predicate should be Not(InSubquery{...}).
        let pred = q.where_.as_ref().unwrap();
        assert!(
            matches!(pred, crate::query::ast::Predicate::Not(inner)
                if matches!(**inner, crate::query::ast::Predicate::InSubquery { .. })),
            "NOT IN must desugar to Predicate::Not(InSubquery{{..}})"
        );
    }

    // ---------- Task 34: explain() / stage_list() tests ----------

    /// After optimize, explain() must contain `scan_limit: 5` when the limit
    /// was pushed down to the scan by the optimizer.
    #[test]
    fn explain_shows_scan_limit_after_optimize() {
        let q = parse("SELECT @objectId FROM java.lang.String LIMIT 5").unwrap();
        let plan = pq(&q).unwrap();
        let plan = crate::query::optimize::optimize(plan, &q, &Default::default());
        let out = plan.explain();
        assert!(
            out.contains("scan_limit: 5"),
            "explain() must show scan_limit: 5 after optimize, got:\n{out}"
        );
    }

    /// stage_list() on an optimized plan with LIMIT 5 must contain "scan_limit=5".
    #[test]
    fn stage_list_reports_scan_limit() {
        let q = parse("SELECT @objectId FROM java.lang.String LIMIT 5").unwrap();
        let plan = pq(&q).unwrap();
        let plan = crate::query::optimize::optimize(plan, &q, &Default::default());
        let list = plan.stage_list();
        assert!(
            list.iter().any(|s| s == "scan_limit=5"),
            "stage_list() must contain 'scan_limit=5', got: {:?}",
            list
        );
    }

    /// An unoptimized plan (plan_query only, no optimize) for LIMIT 5 must have
    /// 'limit=5' in stage_list() but NO 'scan_limit=' entry.
    #[test]
    fn stage_list_raw_has_no_scan_limit() {
        let q = parse("SELECT @objectId FROM java.lang.String LIMIT 5").unwrap();
        let plan = pq(&q).unwrap();
        let list = plan.stage_list();
        assert!(
            list.iter().any(|s| s == "limit=5"),
            "stage_list() must contain 'limit=5', got: {:?}",
            list
        );
        assert!(
            !list.iter().any(|s| s.starts_with("scan_limit=")),
            "unoptimized plan must NOT contain 'scan_limit=', got: {:?}",
            list
        );
    }

    // --- toString(s) planning (MAT gap #3) ---

    #[test]
    fn tostring_select_sets_string_values_need_and_p2_finalize() {
        let plan = pq(&parse("SELECT toString(s) FROM java.lang.String s").unwrap()).unwrap();
        assert!(
            plan.needs.string_values,
            "toString SELECT must arm string_values need"
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P2,
            "toString SELECT must finalize at P2"
        );
        assert!(
            plan.late_ops
                .iter()
                .any(|op| matches!(op, StageOp::ResolveStringValues)),
            "toString SELECT must emit a ResolveStringValues op, got {:?}",
            plan.late_ops
        );
    }

    #[test]
    fn tostring_where_sets_string_values_need() {
        let plan = pq(&parse(
            r#"SELECT @objectId FROM java.lang.String s WHERE toString(s) LIKE "java\..*""#,
        )
        .unwrap())
        .unwrap();
        assert!(
            plan.needs.string_values,
            "toString WHERE must arm string_values need"
        );
        assert_eq!(plan.finalize_at, Phase::P2);
    }

    // Wave C: toString on a non-String FROM class is no longer a plan error.
    // It now falls through to a scan-time display projection (<class> @ 0x<addr>)
    // with NO late ResolveStringValues op. The String path is unchanged (below).
    #[test]
    fn tostring_non_string_no_longer_errors() {
        let plan = pq(&parse("SELECT toString(t) FROM java.lang.Thread t").unwrap());
        assert!(plan.is_ok(), "non-String toString should plan: {plan:?}");
        let plan = plan.unwrap();
        assert!(
            !plan
                .late_ops
                .iter()
                .any(|op| matches!(op, StageOp::ResolveStringValues)),
            "non-String toString must NOT emit ResolveStringValues, got {:?}",
            plan.late_ops
        );
    }

    #[test]
    fn tostring_string_still_uses_string_values() {
        let plan = pq(&parse("SELECT toString(s) FROM java.lang.String s").unwrap()).unwrap();
        assert!(
            format!("{plan:?}").contains("ResolveStringValues"),
            "String toString must still emit ResolveStringValues, got {plan:?}"
        );
    }

    #[test]
    fn tostring_subquery_still_rejected() {
        let plan =
            pq(&parse("SELECT toString(s) FROM (SELECT * FROM java.lang.Object) s").unwrap());
        assert!(plan.is_err(), "toString over a subquery must be rejected");
        let err = plan.unwrap_err();
        assert!(
            err.0.contains("subquery") && err.0.contains("inner"),
            "subquery toString error must guide the user to the inner query, got: {}",
            err.0
        );
    }

    // Formerly `tostring_on_non_string_from_is_plan_error`: non-String FROM now
    // plans cleanly (scan-time display form), it is no longer an error.
    #[test]
    fn tostring_on_non_string_object_from_plans_ok() {
        let plan = pq(&parse("SELECT toString(s) FROM java.lang.Object s").unwrap());
        assert!(
            plan.is_ok(),
            "non-String Object FROM toString must plan: {plan:?}"
        );
    }

    #[test]
    fn tostring_on_string_class_alternate_forms_accepted() {
        // The dotted class name must be accepted at plan time.
        assert!(
            pq(&parse("SELECT toString(s) FROM java.lang.String s").unwrap()).is_ok(),
            "dotted class name must succeed"
        );
    }

    // Formerly `tostring_non_string_from_error_names_fix`: a non-String container
    // class (HashMap) now plans cleanly as a scan-time display projection.
    #[test]
    fn tostring_on_non_string_container_from_plans_ok() {
        let plan = pq(&parse("SELECT toString(s) FROM java.util.HashMap s").unwrap());
        assert!(
            plan.is_ok(),
            "non-String HashMap FROM toString must plan: {plan:?}"
        );
    }

    // ============================================================
    // No-toString gating: string_values flag must NOT be set for
    // non-toString queries (negative control) and MUST be set for
    // toString queries (positive control). Pins the query-gating
    // invariant so non-toString runs never arm the decode path.
    // ============================================================

    /// A pure COUNT(*) histogram query must NOT set `string_values`.
    #[test]
    fn no_tostring_count_star_gating_false() {
        let plan = pq(&parse("SELECT COUNT(*) FROM java.lang.String").unwrap()).unwrap();
        assert!(
            !plan.needs.string_values,
            "COUNT(*) must not arm string_values, got: {:?}",
            plan.needs
        );
    }

    /// A WHERE-only query on @usedHeapSize must NOT set `string_values`.
    #[test]
    fn no_tostring_used_heap_size_where_gating_false() {
        let plan = pq(&parse("SELECT * FROM java.lang.String s WHERE @usedHeapSize > 0").unwrap())
            .unwrap();
        assert!(
            !plan.needs.string_values,
            "WHERE @usedHeapSize query must not arm string_values, got: {:?}",
            plan.needs
        );
    }

    /// A plain scalar-field SELECT on a non-String class must NOT set `string_values`.
    #[test]
    fn no_tostring_scalar_select_gating_false() {
        let plan = pq(&parse("SELECT count FROM java.util.HashMap").unwrap()).unwrap();
        assert!(
            !plan.needs.string_values,
            "field SELECT on non-String class must not arm string_values, got: {:?}",
            plan.needs
        );
    }

    /// Positive control: `SELECT toString(s) FROM java.lang.String s` must set
    /// `needs.string_values == true` and finalize at P2 (the string-values decode
    /// window), and emit a `ResolveStringValues` late op.
    #[test]
    fn tostring_select_sets_string_values_true_and_p2() {
        let plan = pq(&parse("SELECT toString(s) FROM java.lang.String s").unwrap()).unwrap();
        assert!(
            plan.needs.string_values,
            "toString SELECT must arm string_values, got: {:?}",
            plan.needs
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P2,
            "toString SELECT must finalize at P2, got: {:?}",
            plan.finalize_at
        );
        assert!(
            plan.late_ops
                .iter()
                .any(|op| matches!(op, StageOp::ResolveStringValues)),
            "toString SELECT must emit a ResolveStringValues late op, got: {:?}",
            plan.late_ops
        );
    }

    /// Positive control: `WHERE toString(s) LIKE "..."` must also set
    /// `needs.string_values == true` and finalize at P2.
    #[test]
    fn tostring_where_like_sets_string_values_true_and_p2() {
        let plan = pq(&parse(
            r#"SELECT @objectId FROM java.lang.String s WHERE toString(s) LIKE "java\..*""#,
        )
        .unwrap())
        .unwrap();
        assert!(
            plan.needs.string_values,
            "toString WHERE must arm string_values, got: {:?}",
            plan.needs
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P2,
            "toString WHERE must finalize at P2, got: {:?}",
            plan.finalize_at
        );
    }

    // ============================================================
    // path(a, b) planning tests
    // ============================================================

    /// Pin: DEFAULT_PATH_DEPTH_CAP must be 5 (the canonical CLI default depth).
    #[test]
    fn default_path_depth_cap_constant_is_5() {
        assert_eq!(crate::query::DEFAULT_PATH_DEPTH_CAP, 5);
    }

    /// Depth flag threads through: planning with depth=7 must produce
    /// `BoundedPath { depth_cap: 7 }`, NOT the default 5.
    #[test]
    fn plan_path_depth_param_overrides_default() {
        let q = parse("SELECT path(a, b) FROM java.lang.Thread a").unwrap();
        let plan = plan_query(&q, 7).unwrap();
        assert_eq!(
            plan.late_ops,
            vec![StageOp::BoundedPath { depth_cap: 7 }],
            "plan with depth=7 must carry depth_cap=7, not the default"
        );
    }

    /// A lone `SELECT path(a, b)` with the canonical default depth plans to a
    /// BoundedPath late op at P2 with depth_cap == DEFAULT_PATH_DEPTH_CAP.
    #[test]
    fn plan_path_lone_emits_bounded_path_op() {
        let plan = pq(&parse("SELECT path(a, b) FROM java.lang.Thread a").unwrap()).unwrap();
        assert_eq!(
            plan.late_ops,
            vec![StageOp::BoundedPath {
                depth_cap: crate::query::DEFAULT_PATH_DEPTH_CAP
            }],
            "lone path(a,b) must emit exactly one BoundedPath op"
        );
        assert_eq!(plan.finalize_at, Phase::P2, "path(a,b) must finalize at P2");
        assert!(
            matches!(plan.carry, CarryLayout::IndexOnly),
            "path(a,b) carry must be IndexOnly"
        );
        assert_eq!(plan.kind, StageKind::SingleScan);
    }

    /// A mixed select with path(a, b) plus another item must be rejected with an
    /// actionable error mentioning "only select item".
    #[test]
    fn plan_path_mixed_select_rejected_actionably() {
        let err = pq(&parse("SELECT path(a,b), @usedHeapSize FROM java.lang.Thread a").unwrap())
            .unwrap_err();
        assert!(
            err.0.contains("only select item"),
            "mixed path select must mention 'only select item'; got: {}",
            err.0
        );
    }

    /// path(a, b) as an aggregate argument must be rejected with an actionable error.
    #[test]
    fn plan_path_as_aggregate_arg_rejected() {
        let err =
            pq(&parse("SELECT COUNT(path(a, b)) FROM java.lang.Thread a").unwrap()).unwrap_err();
        assert!(
            err.0.contains("aggregate"),
            "path-as-aggregate-arg must mention 'aggregate'; got: {}",
            err.0
        );
    }

    /// A plain non-path query must still plan with finalize_at == P1 and no
    /// BoundedPath op (memory invariant: no spurious forward-edge retention).
    #[test]
    fn no_path_query_stays_p1_no_bounded_path_op() {
        let plan = pq(&parse("SELECT COUNT(*) FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(plan.finalize_at, Phase::P1);
        assert!(
            !plan
                .late_ops
                .iter()
                .any(|op| matches!(op, StageOp::BoundedPath { .. })),
            "non-path query must not emit BoundedPath op"
        );
    }

    // ============================================================
    // Arithmetic expression planning (Task 5: see-through Expr leaves)
    // ============================================================

    /// `expr_for_each_attr` visits all attr leaves of a Binary tree.
    #[test]
    fn expr_for_each_attr_visits_all_leaves() {
        use crate::query::ast::{ArithOp, Value};
        // Build: @retainedHeapSize * (@usedHeapSize + 2)
        let e = Expr::Binary {
            op: ArithOp::Mul,
            lhs: Box::new(Expr::Attr(Attr::RetainedHeapSize)),
            rhs: Box::new(Expr::Binary {
                op: ArithOp::Add,
                lhs: Box::new(Expr::Attr(Attr::UsedHeapSize)),
                rhs: Box::new(Expr::Lit(Value::Int(2))),
            }),
        };
        let mut visited = Vec::new();
        expr_for_each_attr(&e, &mut |a| visited.push(a.clone()));
        assert_eq!(visited.len(), 2, "must visit exactly the 2 attr leaves");
        assert!(visited.contains(&Attr::RetainedHeapSize));
        assert!(visited.contains(&Attr::UsedHeapSize));
    }

    /// `expr_any_attr` finds RetainedHeapSize two levels deep inside a tree.
    #[test]
    fn expr_any_attr_finds_retained_two_levels_deep() {
        use crate::query::ast::{ArithOp, UnaryOp, Value};
        // Build: -((@retainedHeapSize + 1) * 2)
        let e = Expr::Unary {
            op: UnaryOp::Neg,
            arg: Box::new(Expr::Binary {
                op: ArithOp::Mul,
                lhs: Box::new(Expr::Binary {
                    op: ArithOp::Add,
                    lhs: Box::new(Expr::Attr(Attr::RetainedHeapSize)),
                    rhs: Box::new(Expr::Lit(Value::Int(1))),
                }),
                rhs: Box::new(Expr::Lit(Value::Int(2))),
            }),
        };
        assert!(
            expr_any_attr(&e, |a| matches!(a, Attr::RetainedHeapSize)),
            "expr_any_attr must find RetainedHeapSize buried two levels deep"
        );
        assert!(
            !expr_any_attr(&e, |a| matches!(a, Attr::UsedHeapSize)),
            "expr_any_attr must return false when attr is absent"
        );
    }

    /// `SELECT @retainedHeapSize * 2 FROM C` must arm the retained need and finalize at P3.
    #[test]
    fn arithmetic_select_retained_arms_p3() {
        let plan = pq(&parse("SELECT @retainedHeapSize * 2 FROM C").unwrap()).unwrap();
        assert!(
            plan.needs.retained,
            "SELECT @retainedHeapSize * 2 must arm the retained need"
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P3,
            "SELECT @retainedHeapSize * 2 must finalize at P3"
        );
        assert_eq!(
            plan.late_ops,
            vec![StageOp::JoinRetained],
            "SELECT @retainedHeapSize * 2 must emit JoinRetained late op"
        );
    }

    /// `WHERE @retainedHeapSize * 2 > 100` must arm the retained need and finalize at P3.
    #[test]
    fn arithmetic_where_retained_arms_p3() {
        let plan = pq(&parse("SELECT @objectId FROM C WHERE @retainedHeapSize * 2 > 100").unwrap())
            .unwrap();
        assert!(
            plan.needs.retained,
            "WHERE @retainedHeapSize * 2 > 100 must arm the retained need"
        );
        assert_eq!(plan.finalize_at, Phase::P3);
    }

    /// `pred_uses_retained` must return true when @retainedHeapSize is inside arithmetic.
    #[test]
    fn pred_uses_retained_arithmetic_lhs() {
        let q = parse("SELECT @objectId FROM C WHERE @retainedHeapSize * 2 > 100").unwrap();
        let pred = q.where_.as_ref().unwrap();
        assert!(
            pred_uses_retained(pred),
            "pred_uses_retained must fire for @retainedHeapSize inside arithmetic"
        );
    }

    /// `SELECT @usedHeapSize * 2 FROM C` must NOT arm retained (non-retained arithmetic).
    #[test]
    fn arithmetic_select_non_retained_stays_p1() {
        let plan = pq(&parse("SELECT @usedHeapSize * 2 FROM C").unwrap()).unwrap();
        assert!(
            !plan.needs.retained,
            "SELECT @usedHeapSize * 2 must NOT arm the retained need"
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P1,
            "SELECT @usedHeapSize * 2 must stay at P1"
        );
        assert!(
            plan.late_ops.is_empty(),
            "SELECT @usedHeapSize * 2 must have no late ops"
        );
    }

    /// A `WHERE` arithmetic compare with a `Field` leaf must arm `instance_scalar`.
    #[test]
    fn arithmetic_where_field_arms_instance_scalar() {
        let plan = pq(&parse("SELECT @objectId FROM C WHERE count * 2 > 100").unwrap()).unwrap();
        assert!(
            plan.needs.instance_scalar,
            "WHERE count * 2 > 100 must arm instance_scalar"
        );
        assert!(
            !plan.needs.instance_string,
            "WHERE count * 2 > 100 must NOT arm instance_string"
        );
    }

    /// `collect_select_fields` must collect field names from an Expr item.
    #[test]
    fn collect_select_fields_descends_into_expr() {
        use crate::query::ast::{ArithOp, Value};
        // Manually build: SelectItem::Expr(count * 2)
        let item = SelectItem::Expr(Box::new(Expr::Binary {
            op: ArithOp::Mul,
            lhs: Box::new(Expr::Attr(Attr::Field("count".to_string()))),
            rhs: Box::new(Expr::Lit(Value::Int(2))),
        }));
        let mut out = Vec::new();
        collect_select_fields(&item, &mut out);
        assert_eq!(
            out,
            vec!["count"],
            "collect_select_fields must descend into Expr and collect 'count'"
        );
    }

    /// Field validation must reject an unknown field inside arithmetic in SELECT.
    #[test]
    fn validate_rejects_unknown_field_inside_arithmetic_select() {
        let schema = FakeSchema {
            class: "java.lang.String",
            fields: vec!["count", "hash"],
        };
        // `badfield * 2` – badfield is not in the schema.
        let q = parse("SELECT badfield * 2 FROM java.lang.String").unwrap();
        let err = validate_fields(&q, &schema).unwrap_err();
        assert!(err.0.contains("unknown field"), "got: {}", err.0);
        assert!(err.0.contains("badfield"), "got: {}", err.0);
    }

    /// A RefPath buried in a WHERE-arithmetic compare must yield `PredCost::Ref`.
    #[test]
    fn pred_cost_ref_path_in_arithmetic_is_ref_cost() {
        // Build: WHERE x.parent.id * 2 > 0 — the RefPath should force Ref cost.
        // We test pred_cost directly since it's in the same module.
        use crate::query::ast::{ArithOp, Value};
        let pred = Predicate::Compare {
            lhs: Expr::Binary {
                op: ArithOp::Mul,
                lhs: Box::new(Expr::Attr(Attr::RefPath {
                    hops: vec!["parent".to_string()],
                    tail: Box::new(Attr::Field("id".to_string())),
                    role: crate::query::ast::RefRole::ProjectionOnly,
                })),
                rhs: Box::new(Expr::Lit(Value::Int(2))),
            },
            op: crate::query::ast::CompareOp::Gt,
            rhs: Expr::Lit(Value::Int(0)),
        };
        assert_eq!(
            pred_cost(&pred),
            PredCost::Ref,
            "a RefPath buried inside arithmetic must yield Ref cost"
        );
    }

    /// A RefPath arithmetic expr in SELECT must arm refwalk and P2 finalize.
    #[test]
    fn arithmetic_select_refpath_arms_refwalk_p2() {
        // `x.parent.id * 2` — a 1-hop RefPath inside arithmetic in SELECT
        let plan = pq(&parse("SELECT x.parent.id * 2 FROM Node x").unwrap()).unwrap();
        assert!(
            plan.needs.ref_walk,
            "arithmetic SELECT with RefPath must arm ref_walk"
        );
        assert_eq!(
            plan.finalize_at,
            Phase::P2,
            "arithmetic SELECT with RefPath must finalize at P2"
        );
    }

    /// aggregate-over-expression: `SUM(@usedHeapSize * 2)` must plan without error.
    #[test]
    fn aggregate_over_expression_plans_ok() {
        let plan = pq(&parse("SELECT SUM(@usedHeapSize * 2) FROM C").unwrap());
        assert!(
            plan.is_ok(),
            "SUM(@usedHeapSize * 2) must plan successfully, got: {:?}",
            plan.unwrap_err()
        );
        // `@usedHeapSize` doesn't arm instance_scalar (it's not a user field);
        // what matters is that the plan succeeds (no unreachable! panic).
    }

    /// aggregate-over-expression with a Field leaf arms instance_scalar.
    #[test]
    fn aggregate_over_expression_with_field_arms_scalar() {
        let plan = pq(&parse("SELECT SUM(count * 2) FROM C").unwrap()).unwrap();
        assert!(
            plan.needs.instance_scalar,
            "SUM(count * 2) must arm instance_scalar (count is a Field)"
        );
    }

    /// Non-arithmetic queries (folded to plain Attr/Lit) plan byte-identically to before.
    #[test]
    fn non_arithmetic_query_plans_identically() {
        // These are the original folded-leaf cases; they must be unchanged.
        let p1 = pq(&parse("SELECT @retainedHeapSize FROM C").unwrap()).unwrap();
        assert!(p1.needs.retained && p1.finalize_at == Phase::P3);

        let p2 = pq(&parse("SELECT @objectId FROM C WHERE count > 3").unwrap()).unwrap();
        assert!(p2.needs.instance_scalar && p2.finalize_at == Phase::P1 && !p2.needs.retained);

        let p3 =
            pq(&parse("SELECT @objectId FROM C WHERE @retainedHeapSize > 1024").unwrap()).unwrap();
        assert!(p3.needs.retained && p3.finalize_at == Phase::P3);
    }

    // ============================================================
    // SW-4: MIN/MAX over @attr must route to SingleScan (not HistogramOnly)
    // ============================================================

    /// `MIN(s.@usedHeapSize)` must route to SingleScan, not HistogramOnly.
    /// Before the fix the planner sends this to HistogramOnly which returns Null
    /// for MIN/MAX because the histogram only knows count + shallow_total.
    #[test]
    fn min_used_heap_size_routes_single_scan() {
        let plan =
            pq(&parse("SELECT MIN(s.@usedHeapSize) FROM java.lang.String s").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "MIN(@usedHeapSize) must route to SingleScan so the per-object accumulator \
             can compute the real minimum; got HistogramOnly (would return null)"
        );
    }

    /// `MAX(s.@usedHeapSize)` must also route to SingleScan.
    #[test]
    fn max_used_heap_size_routes_single_scan() {
        let plan =
            pq(&parse("SELECT MAX(s.@usedHeapSize) FROM java.lang.String s").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "MAX(@usedHeapSize) must route to SingleScan; got HistogramOnly (would return null)"
        );
    }

    /// `MIN(@objectId)` must route to SingleScan (histogram has no object-id info).
    #[test]
    fn min_object_id_routes_single_scan() {
        let plan = pq(&parse("SELECT MIN(s.@objectId) FROM java.lang.String s").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "MIN(@objectId) must route to SingleScan; histogram cannot answer it"
        );
    }

    /// `MAX(@objectId)` must route to SingleScan.
    #[test]
    fn max_object_id_routes_single_scan() {
        let plan = pq(&parse("SELECT MAX(s.@objectId) FROM java.lang.String s").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "MAX(@objectId) must route to SingleScan; histogram cannot answer it"
        );
    }

    /// `MIN(s.hash)` (plain instance field) must also route to SingleScan.
    #[test]
    fn min_instance_field_routes_single_scan() {
        let plan = pq(&parse("SELECT MIN(s.hash) FROM java.lang.String s").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "MIN over an instance field must route to SingleScan"
        );
    }

    // Positive regression: the three histogram-answerable shapes must STAY on
    // HistogramOnly (byte/RSS-identical fast path — do not regress this).

    /// `COUNT(*)` must stay on HistogramOnly.
    #[test]
    fn count_star_stays_histogram_only() {
        let plan = pq(&parse("SELECT COUNT(*) FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::HistogramOnly,
            "COUNT(*) must stay on the fast histogram path"
        );
    }

    /// `SUM(@usedHeapSize)` must stay on HistogramOnly.
    #[test]
    fn sum_used_heap_size_stays_histogram_only() {
        let plan = pq(&parse("SELECT SUM(@usedHeapSize) FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::HistogramOnly,
            "SUM(@usedHeapSize) must stay on the fast histogram path"
        );
    }

    /// `AVG(@usedHeapSize)` must stay on HistogramOnly.
    #[test]
    fn avg_used_heap_size_stays_histogram_only() {
        let plan = pq(&parse("SELECT AVG(@usedHeapSize) FROM java.lang.String").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::HistogramOnly,
            "AVG(@usedHeapSize) must stay on the fast histogram path"
        );
    }

    /// A mixed MIN+SUM in the same SELECT must route to SingleScan (MIN is not
    /// histogram-answerable, even though SUM would be alone).
    #[test]
    fn mixed_min_sum_routes_single_scan() {
        let plan = pq(&parse(
            "SELECT MIN(s.@usedHeapSize), SUM(s.@usedHeapSize) FROM java.lang.String s",
        )
        .unwrap())
        .unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "MIN+SUM mix must route to SingleScan (MIN is not histogram-answerable)"
        );
    }

    /// INSTANCEOF SUBCLASS FIX: `COUNT(*) FROM INSTANCEOF C` must NOT use the
    /// histogram fast path. A `ClassSummary` has no super-chain, so the histogram
    /// would count only the exact class. Forcing SingleScan lets `class_matches`
    /// walk the hierarchy via `is_instance_of`. The exact-class COUNT still uses
    /// the histogram (guarded by `count_star_stays_histogram_only`).
    #[test]
    fn count_instanceof_routes_single_scan() {
        let plan = pq(&parse("SELECT COUNT(*) FROM INSTANCEOF java.lang.Thread").unwrap()).unwrap();
        assert_eq!(
            plan.kind,
            StageKind::SingleScan,
            "COUNT(*) FROM INSTANCEOF must route to SingleScan so subclasses are \
             resolved via the superclass walk, not the class-summary histogram"
        );
    }

    #[test]
    fn gcroots_attr_sets_needs_gc_roots_and_forces_carry() {
        let plan = pq(&parse("SELECT @GCRoots FROM java.lang.Thread").unwrap()).unwrap();
        assert!(plan.needs.gc_roots, "@GCRoots must set needs.gc_roots");
        assert_ne!(
            plan.finalize_at,
            Phase::P1,
            "@GCRoots must force finalize_at != P1 so the entry goes into carry mode"
        );
    }

    #[test]
    fn at_root_attr_sets_needs_gc_roots() {
        let plan = pq(&parse("SELECT @root FROM java.lang.Thread").unwrap()).unwrap();
        assert!(plan.needs.gc_roots, "@root must set needs.gc_roots");
        assert_ne!(
            plan.finalize_at,
            Phase::P1,
            "@root must force finalize_at != P1"
        );
    }

    #[test]
    fn where_at_root_sets_needs_gc_roots() {
        let plan =
            pq(&parse("SELECT @objectId FROM INSTANCEOF java.lang.Object WHERE @root").unwrap())
                .unwrap();
        assert!(plan.needs.gc_roots, "WHERE @root must set needs.gc_roots");
        assert_ne!(
            plan.finalize_at,
            Phase::P1,
            "WHERE @root must force finalize_at != P1 so gc_root_tags are populated"
        );
    }

    #[test]
    fn group_by_select_alias_plans_on_the_aliased_expression() {
        let q = parse("SELECT @displayName AS cn, COUNT(*) AS n FROM java.lang.Thread GROUP BY cn")
            .unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert!(
            matches!(
                plan.group_by_exprs.first(),
                Some(crate::query::ast::Expr::Attr(
                    crate::query::ast::Attr::DisplayName
                ))
            ),
            "GROUP BY cn must group on @displayName, got {:?}",
            plan.group_by_exprs
        );
    }

    #[test]
    fn group_by_aggregate_alias_is_rejected() {
        let q =
            parse("SELECT @displayName AS cn, COUNT(*) AS n FROM java.lang.Thread GROUP BY n, cn")
                .unwrap();
        let err = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap_err();
        assert!(err.0.contains("aggregate"), "{}", err.0);
    }

    #[test]
    fn group_by_plans_as_group_by_stage() {
        let q = parse("SELECT @displayName, COUNT(*) FROM java.lang.Thread GROUP BY @displayName")
            .unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert_eq!(plan.kind, StageKind::GroupBy);
        assert_eq!(plan.group_by_exprs.len(), 1);
        assert!(
            matches!(
                plan.group_by_exprs.first(),
                Some(crate::query::ast::Expr::Attr(
                    crate::query::ast::Attr::DisplayName
                ))
            ),
            "expected DisplayName expr in group_by_exprs"
        );
    }

    #[test]
    fn group_by_displayname_forces_p2_for_reachability() {
        // GROUP BY @displayName must use carry mode (finalize_at >= P2) so that
        // prune_cross_phase_reachable can filter unreachable objects before the
        // late-phase join_retained_group_by runs. At P1, groups are accumulated
        // during the scan before DFN is computed, so unreachable objects are counted.
        let q = parse("SELECT @displayName, COUNT(*) FROM java.lang.Thread GROUP BY @displayName")
            .unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        assert_eq!(plan.kind, StageKind::GroupBy);
        assert_ne!(
            plan.finalize_at,
            Phase::P1,
            "GROUP BY @displayName must not finalize at P1; got {:?} — unreachable objects \
             would be counted before DFN is available",
            plan.finalize_at
        );
    }

    #[test]
    fn having_without_group_by_errors_at_plan_time() {
        use crate::query::ast::{Attr, CompareOp, Expr, Predicate, Value};
        let q = parse("SELECT COUNT(*) FROM java.lang.Thread").unwrap();
        // Inject having manually to test planner path
        let mut q2 = q.clone();
        q2.having = Some(Predicate::Compare {
            lhs: Expr::Attr(Attr::UsedHeapSize),
            op: CompareOp::Gt,
            rhs: Expr::Lit(Value::Int(0)),
        });
        let err = plan_query(&q2, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .expect_err("HAVING without GROUP BY must error");
        assert!(err.0.to_lowercase().contains("having"), "got: {}", err.0);
    }

    #[test]
    fn group_by_non_aggregate_not_in_group_by_errors() {
        let q = parse(
            "SELECT @displayName, @usedHeapSize, COUNT(*) FROM java.lang.Thread GROUP BY @displayName",
        )
        .unwrap();
        let err = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .expect_err("@usedHeapSize not in GROUP BY must error");
        assert!(
            err.0.contains("@usedHeapSize")
                || err.0.contains("usedHeapSize")
                || err.0.to_lowercase().contains("non-aggregate"),
            "error must name the offending column, got: {}",
            err.0
        );
    }

    #[test]
    fn aggregate_with_non_aggregate_without_group_by_errors() {
        let q = parse("SELECT @displayName, COUNT(*) FROM java.lang.Thread").unwrap();
        let err = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .expect_err("mixed aggregate/non-aggregate SELECT without GROUP BY must error");
        assert!(
            err.0.to_lowercase().contains("group by")
                || err.0.to_lowercase().contains("non-aggregate"),
            "error should explain GROUP BY requirement, got: {}",
            err.0
        );
    }

    #[test]
    fn group_by_accepts_select_alias_for_display_name_macro() {
        // `@class` lowers to @displayName; grouping by the SELECT alias should
        // still be accepted and treated as grouping by the same expression.
        let q = parse(
            "SELECT @class AS cn, COUNT(*) AS n FROM INSTANCEOF java.lang.Object GROUP BY cn ORDER BY n DESC LIMIT 10",
        )
        .unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .expect("GROUP BY select alias should be accepted");
        assert_eq!(plan.kind, StageKind::GroupBy);
    }

    #[test]
    fn explain_summary_mentions_class_filtering_for_single_scan() {
        let q = parse("SELECT @objectId FROM java.lang.Object").unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).unwrap();
        let text = plan.explain();
        assert!(
            text.contains("class-filtered unless FROM INSTANCEOF"),
            "explain summary should clarify class-filtered single scans, got: {text}"
        );
    }

    #[test]
    fn array_index_in_where_deferred_to_p2() {
        use crate::query::parse::parse;
        // Array subscript in WHERE is supported via deferred P2 resolution:
        // the planner accepts the query and sets finalize_at=P2 with a
        // ResolveArrayIndex late op so the subscript evaluation happens after
        // the scan. Verify the plan either succeeds or the parser rejects it.
        let q = parse("SELECT @objectId FROM java.lang.String s WHERE s.value[0] > 65");
        match q {
            Err(_) => { /* parser rejected it — acceptable */ }
            Ok(q) => {
                let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP)
                    .expect("ArrayIndex in WHERE must be accepted by planner (deferred P2)");
                assert!(
                    plan.needs.array_index,
                    "plan must set needs.array_index for s.value[0] in WHERE"
                );
                assert!(
                    plan.finalize_at == crate::query::plan::Phase::P2,
                    "plan must finalize at P2 for deferred array-index WHERE, got {:?}",
                    plan.finalize_at
                );
            }
        }
    }

    #[test]
    fn nested_exists_subquery_plans_and_resolves_at_run_time() {
        // A nested EXISTS (inner has its own EXISTS) plans: the driver resolves the
        // outer EXISTS by running the inner through the full pipeline first.
        let oql = "SELECT @objectId FROM java.lang.Object \
                   WHERE EXISTS (SELECT * FROM java.lang.Thread \
                                 WHERE EXISTS (SELECT * FROM java.lang.String))";
        let q = parse(oql).expect("parses");
        let plan =
            plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).expect("nested EXISTS plans");
        assert_eq!(plan.exists_subplans.len(), 1);
        assert!(!plan.exists_subplans[0].plan.exists_subplans.is_empty());
    }

    #[test]
    fn having_subqueries_are_registered_in_the_plan() {
        let oql = "SELECT i.qty, COUNT(*) AS n FROM app.Item i GROUP BY i.qty \
                   HAVING EXISTS (SELECT j.qty FROM app.Item j) \
                   AND i.qty IN (SELECT j.qty FROM app.Item j)";
        let q = parse(oql).expect("parses");
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).expect("plans");
        assert_eq!(plan.exists_subplans.len(), 1);
        assert_eq!(plan.in_subplans.len(), 1);
    }

    #[test]
    fn nested_in_subquery_is_rejected_at_plan_time() {
        // Nested IN (inner has WHERE IN) must fail at plan time.
        let oql = "SELECT @objectId FROM java.lang.Object \
                   WHERE @objectAddress IN \
                     (SELECT @objectAddress FROM java.lang.Thread \
                      WHERE @objectAddress IN \
                        (SELECT @objectAddress FROM java.lang.String))";
        let q = parse(oql).expect("parses");
        let err = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .expect_err("nested IN must be rejected at plan time");
        assert!(
            err.0.contains("nested subqueries are not supported"),
            "error must mention nesting: {err:?}"
        );
    }

    #[test]
    fn from_entries_sets_ref_walk_and_late_op() {
        let q = parse("SELECT x.@objectId FROM ENTRIES java.util.ArrayList x").unwrap();
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP)
            .expect("FROM ENTRIES ArrayList must plan successfully");
        assert!(
            plan.needs.ref_walk,
            "FROM ENTRIES must set needs.ref_walk so the forward CSR is built"
        );
        let has_entries_expand = plan.late_ops.iter().any(
            |op| matches!(op, StageOp::EntriesExpand { class } if class.contains("ArrayList")),
        );
        assert!(
            has_entries_expand,
            "FROM ENTRIES must push EntriesExpand to late_ops, got: {:?}",
            plan.late_ops
        );
        assert_ne!(
            plan.finalize_at,
            Phase::P1,
            "FROM ENTRIES must not finalize at P1 (needs carry mode)"
        );
    }
}

#[cfg(test)]
mod correlated_path_tests {
    use super::*;
    use crate::query::parse::parse;

    fn pq(q: &Query) -> Result<QueryPlan, QueryError> {
        plan_query(q, crate::query::DEFAULT_PATH_DEPTH_CAP)
    }

    /// An inner query that reads its OWN alias through a path (`toString(s.f)`,
    /// `s.a.b IS NOT NULL`) is not correlated: after alias stripping the first
    /// hop is a field name. This used to be rejected as "references outer alias".
    #[test]
    fn inner_own_alias_paths_are_not_correlated() {
        for oql in [
            "SELECT n.x FROM C n WHERE toString(n.k) IN (SELECT toString(s.regName) FROM D s WHERE s.regName IS NOT NULL)",
            "SELECT n.x FROM C n WHERE toString(n.k) IN (SELECT toString(s.a.b) FROM D s)",
        ] {
            let q = parse(oql).unwrap_or_else(|e| panic!("{oql}: {e:?}"));
            pq(&q).unwrap_or_else(|e| panic!("{oql} must plan, got {e:?}"));
        }
    }

    /// A genuinely correlated path (leading hop is the OUTER alias) is still rejected.
    #[test]
    fn inner_path_through_outer_alias_is_still_correlated() {
        let q = parse("SELECT n.x FROM C n WHERE n.id IN (SELECT s.a FROM D s WHERE n.p.q = s.a)")
            .unwrap();
        let err = pq(&q).expect_err("correlated path must be rejected");
        assert!(format!("{err:?}").contains("correlated"), "{err:?}");
    }

    #[test]
    fn aggregate_filter_path_arms_the_ref_walk() {
        // The FILTER predicate walks a path like a WHERE: it needs the late walk.
        let q = parse("SELECT COUNT(*) FILTER (WHERE i.next.qty > 0) AS c FROM app.Item i")
            .expect("parses");
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).expect("plans");
        assert!(plan.needs.ref_walk, "FILTER path must arm ref_walk");
        assert_eq!(plan.finalize_at, Phase::P2);
    }

    #[test]
    fn path_compared_with_field_lowers_the_field_to_a_zero_hop_path() {
        // `i.next.qty > i.qty`: the row's own field is unreadable in the late
        // phase, so it is read like a path with no hops.
        let q = parse("SELECT COUNT(*) FROM app.Item i WHERE i.next.qty > i.qty").expect("parses");
        let Some(Predicate::Compare { lhs, rhs, .. }) = &q.where_ else {
            panic!("expected a comparison, got {:?}", q.where_);
        };
        assert!(matches!(lhs, Expr::Attr(Attr::RefPath { hops, .. }) if hops.len() == 1));
        assert!(
            matches!(rhs, Expr::Attr(Attr::RefPath { hops, .. }) if hops.is_empty()),
            "rhs must be a zero-hop path, got {rhs:?}"
        );
    }

    #[test]
    fn join_subquery_is_flagged_as_a_subquery_plan() {
        let q = parse(
            "SELECT i.qty FROM app.Item i JOIN (SELECT j.qty AS q FROM app.Item j) AS s ON i.qty = s.q",
        )
        .expect("parses");
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).expect("plans");
        assert!(plan.has_join_subquery());
        assert!(plan.uses_subqueries());
    }

    #[test]
    fn union_branch_subquery_is_flagged_on_the_head_plan() {
        let q = parse(
            "SELECT i.qty AS q FROM app.Item i UNION ALL \
             SELECT t.q AS q FROM (SELECT j.qty AS q FROM app.Item j) t",
        )
        .expect("parses");
        let plan = plan_query(&q, crate::query::DEFAULT_PATH_DEPTH_CAP).expect("plans");
        assert!(plan.uses_subqueries());
    }
}
