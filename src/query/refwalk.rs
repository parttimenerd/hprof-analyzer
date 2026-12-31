//! Query-gated field-labeled reference-edge capture for N-hop RefWalk.
//!
//! CARRY-OUT (from Task 0): `Pass2::build` returns a 6-tuple whose 6th element
//! is `crate::query::execute::QueryExecState` (`src/pass2/mod.rs:65-72`, built at
//! `mod.rs:485` via `scan_driver.finish_state()`). `main.rs:989` binds it and
//! flows it unmodified into `resume(query_state, .., &LateCtx{..})` at
//! `main.rs:1161`. Task 5 extends that tuple to also carry the built CSR +
//! interned `field_names`, threading the borrowed slices into `LateCtx.fwd_*`.
//!
//! Only populated when an active query has `plan.needs.ref_walk`. Captures
//! `(src_dense, field_id, dst_dense)` edges for the specific hop fields the
//! queries name, capped, then folds them into a small per-field forward CSR.

/// Deduplicated hop field names across all active RefWalk queries, in first-seen
/// order. `field_id` is the index into this table.
pub fn intern_hop_fields(per_query_hops: &[Vec<String>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for hops in per_query_hops {
        for h in hops {
            if !out.iter().any(|x| x == h) {
                out.push(h.clone());
            }
        }
    }
    out
}

/// Capped accumulator of field-labeled edges captured during the scan.
pub struct RefWalkEdges {
    edges: Vec<(u32, u32, u32)>, // (src_dense, field_id, dst_dense)
    cap: usize,
    truncated: bool,
}

impl RefWalkEdges {
    pub fn new(cap: usize) -> Self {
        Self {
            edges: Vec::new(),
            cap,
            truncated: false,
        }
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.edges.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    /// Record an edge; drops + marks truncated once the cap is hit.
    pub fn push(&mut self, src: u32, field_id: u32, dst: u32) {
        if self.edges.len() >= self.cap {
            self.truncated = true;
            return;
        }
        self.edges.push((src, field_id, dst));
    }

    /// Drop exact duplicate field edges (scoped capture can record one edge twice).
    pub fn dedup_field_edges(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.edges
            .retain(|&(s, f, d)| f == 0 || seen.insert((s, f, d)));
    }

    /// Fold captured edges into a per-src CSR over `n` nodes: returns
    /// (fwd_off[len n+1], fwd_tgt, fwd_field). Edges are grouped by src via a
    /// counting sort; within a src, insertion (push) order is preserved.
    pub fn into_csr(mut self, n: usize) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        let mut off = vec![0u32; n + 1];
        for &(s, _, _) in &self.edges {
            let si = s as usize;
            if si >= n {
                continue; // J-05: skip corrupt edges with src >= n
            }
            off[si + 1] += 1;
        }
        for i in 0..n {
            off[i + 1] += off[i];
        }
        let total = self.edges.len();
        let mut tgt = vec![0u32; total];
        let mut fid = vec![0u32; total];
        let mut cursor: Vec<u32> = off[..n].to_vec();
        // Stable within src: iterate edges in push order, place at cursor[src]++.
        for (s, f, d) in self.edges.drain(..) {
            let si = s as usize;
            if si >= n {
                continue; // J-05: skip corrupt edges with src >= n
            }
            let p = cursor[si] as usize;
            tgt[p] = d;
            fid[p] = f;
            cursor[si] += 1;
        }
        (off, tgt, fid)
    }
}

/// Overall cap on captured RefWalk edges. **Unlimited by default**: reference-path
/// capture is by field NAME across every class, so on a real dump unrelated
/// objects (hundreds of millions of `HashMap$Node`s for a `.key` / `.value` hop)
/// dominate the table, and any finite default silently starves the queried
/// objects of their edges (paths then read `null`). Memory grows with the edge
/// count (~12 bytes per edge while capturing, plus the CSR); bound it explicitly
/// with `--refwalk-edge-cap N` (or `HPROF_REFWALK_EDGE_CAP`) if that matters more
/// than completeness. When a cap is hit the result is flagged truncated.
static EDGE_CAP: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);

/// Current RefWalk edge cap (`usize::MAX` = unlimited).
pub fn edge_cap() -> usize {
    EDGE_CAP.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set the RefWalk edge cap (`usize::MAX` = unlimited).
pub fn set_edge_cap(n: usize) {
    EDGE_CAP.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// Tail-kind id for `@objectAddress` tails (see [`tail_key`]).
pub const TAIL_KIND_ADDRESS: u32 = 0xFFFF_FFFF;
/// Tail-kind id for `@length` tails (see [`tail_key`]).
pub const TAIL_KIND_LENGTH: u32 = 0xFFFF_FFFE;

/// Tail-kind id of a scalar field tail: a stable 31-bit hash of the field name
/// (the high bit is clear, so it can never collide with the two reserved kinds).
pub fn field_kind(name: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h & 0x7FFF_FFFF
}

/// Key of one captured tail value: the owning object's dense index plus WHICH
/// tail it is (a field, the address, the length). Keying by the object alone made
/// two tails read off the same walked object (`n.val.a`, `n.val.b`, or a field
/// next to `getKey()`) overwrite each other, so every one read the last value.
pub fn tail_key(dense: u32, kind: u32) -> u64 {
    ((kind as u64) << 32) | dense as u64
}

/// Capped side table of RefWalk *tail* field values, keyed by (resolved target
/// object's dense index, tail kind) via [`tail_key`]. Populated during the scan when an object
/// declares the tail field (option (b): the P2 late window has no blob, so the
/// value must be decoded here and carried out). Primitive tails store a real
/// `QueryValue`; object-reference tails are left absent (projected `Null` with a
/// note in the late window) as a follow-up.
pub struct RefWalkTails {
    values: std::collections::HashMap<u64, crate::query::model::QueryValue>,
    cap: usize,
    truncated: bool,
}

impl RefWalkTails {
    pub fn new(cap: usize) -> Self {
        Self {
            values: std::collections::HashMap::new(),
            cap,
            truncated: false,
        }
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Record the tail value for a resolved-target dense index. Drops + marks
    /// truncated once the cap is hit. Last write wins for a repeated index (each
    /// object is visited once, so repeats don't occur in practice).
    pub fn insert(&mut self, dense_idx: u32, kind: u32, value: crate::query::model::QueryValue) {
        let key = tail_key(dense_idx, kind);
        if self.values.len() >= self.cap && !self.values.contains_key(&key) {
            self.truncated = true;
            return;
        }
        self.values.insert(key, value);
    }

    #[cfg(test)]
    pub fn get(&self, dense_idx: u32, kind: u32) -> Option<&crate::query::model::QueryValue> {
        self.values.get(&tail_key(dense_idx, kind))
    }

    /// Consume into the raw map for carry-out to the late window.
    pub fn into_map(self) -> std::collections::HashMap<u64, crate::query::model::QueryValue> {
        self.values
    }
}

/// Decode a *primitive* tail field from an instance blob into a `QueryValue`.
/// Object-reference fields (`HprofType::Object`) return `None` (a two-level
/// deref, out of scope for this slice — projected `Null` + note in the late
/// window). Returns `None` when the field is absent or the blob is too short.
pub fn decode_primitive_tail(
    off: u32,
    ty: crate::types::HprofType,
    blob: &[u8],
) -> Option<crate::query::model::QueryValue> {
    use crate::query::model::QueryValue;
    use crate::types::HprofType;
    let o = off as usize;
    let read_be = |o: usize, n: usize| -> Option<u64> {
        let end = o + n;
        if end > blob.len() {
            return None;
        }
        let mut v: u64 = 0;
        for &b in &blob[o..end] {
            v = (v << 8) | b as u64;
        }
        Some(v)
    };
    match ty {
        HprofType::Boolean => blob.get(o).map(|&b| QueryValue::Bool(b != 0)),
        HprofType::Byte => blob.get(o).map(|&b| QueryValue::Int(b as i8 as i64)),
        HprofType::Short => read_be(o, 2).map(|v| QueryValue::Int(v as i16 as i64)),
        HprofType::Char => read_be(o, 2).map(|v| QueryValue::Int(v as i64)),
        HprofType::Int => read_be(o, 4).map(|v| QueryValue::Int(v as i32 as i64)),
        HprofType::Long => read_be(o, 8).map(|v| QueryValue::Int(v as i64)),
        HprofType::Float => {
            read_be(o, 4).map(|v| QueryValue::Float(f32::from_bits(v as u32) as f64))
        }
        HprofType::Double => read_be(o, 8).map(|v| QueryValue::Float(f64::from_bits(v))),
        HprofType::Object => None,
    }
}

fn push_level(out: &mut Vec<(usize, String)>, level: usize, name: &str) {
    if !out.iter().any(|(l, n)| *l == level && n == name) {
        out.push((level, name.to_string()));
    }
}

/// Every reference-hop field name a query walks, deduplicated, first-seen order.
pub fn refwalk_field_names(q: &crate::query::ast::Query) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_, n) in refwalk_field_levels(q) {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    names
}

/// Gather every reference-hop field name a query walks, across SELECT and WHERE
/// `Attr::RefPath` occurrences. These are the fields whose object references
/// must be captured as edges during the scan. Order is first-seen; duplicates
/// within one query are kept out here so `intern_hop_fields` can dedup across
/// queries. The `tail` of a RefPath is a projection, not a hop, so it is not
/// included (unless it is itself a nested RefPath, which the recursion covers).
/// Like [`refwalk_field_names`], but each name carries the hop LEVEL it is read
/// at (0 = a field of the FROM object, 1 = a field of the object that hop
/// reached, ...). Scoped edge capture needs this: level 0 is only captured from
/// FROM-class instances, later levels only from the objects the walk reaches.
pub fn refwalk_field_levels(q: &crate::query::ast::Query) -> Vec<(usize, String)> {
    use crate::query::ast::{Attr, Expr, Predicate, SelectItem};

    fn collect_attr(a: &Attr, out: &mut Vec<(usize, String)>, intern_tail: bool, base: usize) {
        match a {
            Attr::RefPath { hops, tail, .. } => {
                for (i, h) in hops.iter().enumerate() {
                    push_level(out, base + i, h);
                }
                // A field tail may itself be an object reference (`n.val.cache IS NOT
                // NULL` lowers to hops [val] + tail Field(cache); so does selecting
                // `n.val.cache`): intern it so its edge is captured too. Only done
                // where a reference is meaningful (a bare SELECT or an IS [NOT] NULL
                // test) — not for `x.f.hash > 100`, which is always scalar — because
                // edge capture is by field NAME across all classes. Scalar fields
                // are skipped at capture time (only Object-typed fields give edges).
                if intern_tail {
                    if let Attr::Field(name) = tail.as_ref() {
                        push_level(out, base + hops.len(), name);
                    }
                }
                collect_attr(tail, out, false, base + hops.len());
            }
            // @valueArray rewrites to RefPath{hops:["value"], tail:ObjectAddress} at plan
            // time, but refwalk_field_names operates on the original pre-rewrite query.
            // Emit "value" here so the hop is interned and available during walk.
            Attr::ValueArray => push_level(out, base, "value"),
            // `h.data[1]`: the subscript's base is a path to the array; its edges are walked.
            Attr::ArrayIndex { base: b, .. } | Attr::ArraySlice { base: b, .. } => {
                if let Attr::RefPath { hops, .. } = b.as_ref() {
                    for (i, h) in hops.iter().enumerate() {
                        push_level(out, base + i, h);
                    }
                }
            }
            _ => {}
        }
    }
    fn collect_expr(e: &Expr, out: &mut Vec<(usize, String)>, intern_tail: bool) {
        match e {
            Expr::Attr(a) => collect_attr(a, out, intern_tail, 0),
            Expr::Lit(_) => {}
            Expr::Binary { lhs, rhs, .. } => {
                collect_expr(lhs, out, intern_tail);
                collect_expr(rhs, out, intern_tail);
            }
            Expr::Unary { arg, .. } => collect_expr(arg, out, intern_tail),
            Expr::Method { receiver, args, .. } => {
                collect_expr(receiver, out, intern_tail);
                for a in args {
                    collect_expr(a, out, intern_tail);
                }
            }
            Expr::Aggregate { .. } => {}
            Expr::Case { branches, else_ } => {
                for (cond, then_e) in branches {
                    // The CONDITION's paths need their edges captured too.
                    collect_pred(cond, out);
                    collect_expr(then_e, out, intern_tail);
                }
                if let Some(e) = else_ {
                    collect_expr(e, out, intern_tail);
                }
            }
            Expr::Coalesce(args) => {
                for a in args {
                    collect_expr(a, out, intern_tail);
                }
            }
            Expr::NullIf { lhs, rhs } => {
                collect_expr(lhs, out, intern_tail);
                collect_expr(rhs, out, intern_tail);
            }
            Expr::Cast { expr, .. } => {
                collect_expr(expr, out, intern_tail);
            }
        }
    }
    fn collect_pred(p: &Predicate, out: &mut Vec<(usize, String)>) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                collect_pred(a, out);
                collect_pred(b, out);
            }
            Predicate::Not(a) => collect_pred(a, out),
            Predicate::Compare { lhs, rhs, op } => {
                let nullcheck = matches!(
                    op,
                    crate::query::ast::CompareOp::IsNull | crate::query::ast::CompareOp::IsNotNull
                );
                collect_expr(lhs, out, nullcheck);
                collect_expr(rhs, out, false);
            }
            Predicate::InSubquery { .. } | Predicate::InstanceOf(_) => {}
            Predicate::Exists { .. } => {}
            Predicate::Bool(_) => {}
        }
    }

    let mut out: Vec<(usize, String)> = Vec::new();
    for item in &q.select {
        match item {
            SelectItem::Attr(a) => collect_attr(a, &mut out, true, 0),
            SelectItem::Aggregate { arg, filter, .. } => {
                match arg.as_ref() {
                    SelectItem::Attr(a) => collect_attr(a, &mut out, false, 0),
                    SelectItem::Expr(e) => collect_expr(e, &mut out, false),
                    _ => {}
                }
                // `FILTER (WHERE x.a.b > 0)` walks paths exactly like a WHERE.
                if let Some(p) = filter {
                    collect_pred(p, &mut out);
                }
            }
            SelectItem::Star => {}
            // path(a, b) carries no RefPath hops to collect.
            SelectItem::Path { .. } => {}
            // toString(s) carries no RefPath hops; string values are a separate side table.
            SelectItem::ToString(_) => {}
            // jsonify(s) carries no RefPath hops: it reads the dump directly,
            // through `objread` + offsets.bin, not through the ref-walk CSR.
            SelectItem::Jsonify { .. } => {}
            // Function / arithmetic select items (`UPPER(toString(a.b.c))`,
            // `a.b.c + 1`) can contain reference paths; this arm used to be an
            // `unreachable!` that aborted the whole process on any such query.
            SelectItem::Expr(e) => collect_expr(e, &mut out, false),
            // Window functions carry no RefPath hops to collect.
            SelectItem::Window { .. } => {}
        }
    }
    if let Some(pred) = &q.where_ {
        collect_pred(pred, &mut out);
    }
    for expr in &q.group_by {
        collect_expr(expr, &mut out, false);
    }
    // ORDER BY keys that walk a path (`ORDER BY n.next.id`) need their edges too.
    if let Some(ob) = &q.order_by {
        for (expr, _) in &ob.keys {
            collect_expr(expr, &mut out, false);
        }
    }
    // JOIN keys and window keys are evaluated per row in the late phase.
    for expr in late_key_exprs(q) {
        collect_expr(&expr, &mut out, false);
    }
    // FROM ENTRIES queries need the backing collection fields in the forward CSR
    // so entries_expand_rows can traverse them at late-phase expansion time.
    if let crate::query::ast::FromSource::Entries { class } = &q.from {
        use crate::collections::{CollKind, builtin_coll_descs, find_desc_by_name};
        let descs = builtin_coll_descs();
        let slash = class.replace('.', "/");
        if let Some(di) = find_desc_by_name(&slash, &descs) {
            let desc = &descs[di];
            if let Some((ref f, _)) = desc.array_field {
                push_level(&mut out, 0, f);
            }
            if let Some((ref f, _)) = desc.nested_map_field {
                push_level(&mut out, 0, f);
            }
            // Map/Set kinds need key/value/next for node traversal.
            if matches!(desc.kind, CollKind::Map | CollKind::Set) {
                for name in &["key", "value", "next"] {
                    push_level(&mut out, 0, name);
                }
            }
        }
    }
    out
}

/// Gather the *tail* field names of every `Attr::RefPath` in a query — the final
/// scalar field projected on the resolved object (e.g. `name` in
/// `x.parent.name`). These are the fields whose values must be captured into
/// `RefWalkTails` during the scan. Non-field tails (identity attrs) yield
/// nothing here; they are answered directly in the late window.
pub fn refwalk_tail_field_names(q: &crate::query::ast::Query) -> Vec<String> {
    use crate::query::ast::{Attr, Expr, Predicate, SelectItem};

    fn collect_attr(a: &Attr, out: &mut Vec<String>) {
        if let Attr::RefPath { tail, .. } = a {
            match tail.as_ref() {
                Attr::Field(name) => {
                    if !out.iter().any(|x| x == name) {
                        out.push(name.clone());
                    }
                }
                other => collect_attr(other, out),
            }
        }
    }
    fn collect_expr(e: &Expr, out: &mut Vec<String>) {
        match e {
            Expr::Attr(a) => collect_attr(a, out),
            Expr::Lit(_) => {}
            Expr::Binary { lhs, rhs, .. } => {
                collect_expr(lhs, out);
                collect_expr(rhs, out);
            }
            Expr::Unary { arg, .. } => collect_expr(arg, out),
            Expr::Method { receiver, args, .. } => {
                collect_expr(receiver, out);
                for a in args {
                    collect_expr(a, out);
                }
            }
            Expr::Aggregate { .. } => {}
            Expr::Case { branches, else_ } => {
                for (cond, then_e) in branches {
                    collect_pred(cond, out);
                    collect_expr(then_e, out);
                }
                if let Some(e) = else_ {
                    collect_expr(e, out);
                }
            }
            Expr::Coalesce(args) => {
                for a in args {
                    collect_expr(a, out);
                }
            }
            Expr::NullIf { lhs, rhs } => {
                collect_expr(lhs, out);
                collect_expr(rhs, out);
            }
            Expr::Cast { expr, .. } => {
                collect_expr(expr, out);
            }
        }
    }
    fn collect_pred(p: &Predicate, out: &mut Vec<String>) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                collect_pred(a, out);
                collect_pred(b, out);
            }
            Predicate::Not(a) => collect_pred(a, out),
            Predicate::Compare { lhs, rhs, .. } => {
                collect_expr(lhs, out);
                collect_expr(rhs, out);
            }
            Predicate::InSubquery { .. } | Predicate::InstanceOf(_) => {}
            Predicate::Exists { .. } => {}
            Predicate::Bool(_) => {}
        }
    }

    let mut out = Vec::new();
    for item in &q.select {
        match item {
            SelectItem::Attr(a) => collect_attr(a, &mut out),
            SelectItem::Aggregate { arg, filter, .. } => {
                match arg.as_ref() {
                    SelectItem::Attr(a) => collect_attr(a, &mut out),
                    SelectItem::Expr(e) => collect_expr(e, &mut out),
                    _ => {}
                }
                if let Some(p) = filter {
                    collect_pred(p, &mut out);
                }
            }
            SelectItem::Star => {}
            // path(a, b) carries no RefPath hops to collect.
            SelectItem::Path { .. } => {}
            // toString(s) carries no RefPath tail fields.
            SelectItem::ToString(_) => {}
            // jsonify(s) carries no RefPath tail fields.
            SelectItem::Jsonify { .. } => {}
            // Function / arithmetic select items (`UPPER(toString(a.b.c))`,
            // `a.b.c + 1`) can contain reference paths; this arm used to be an
            // `unreachable!` that aborted the whole process on any such query.
            SelectItem::Expr(e) => collect_expr(e, &mut out),
            // Window functions carry no RefPath tail fields.
            SelectItem::Window { .. } => {}
        }
    }
    if let Some(pred) = &q.where_ {
        collect_pred(pred, &mut out);
    }
    for expr in &q.group_by {
        collect_expr(expr, &mut out);
    }
    if let Some(ob) = &q.order_by {
        for (expr, _) in &ob.keys {
            collect_expr(expr, &mut out);
        }
    }
    for expr in late_key_exprs(q) {
        collect_expr(&expr, &mut out);
    }
    out
}

/// Normalized JOIN-key and window-function key expressions: evaluated per row
/// in the late phase, so their paths need edges and tails captured too.
fn late_key_exprs(q: &crate::query::ast::Query) -> Vec<crate::query::ast::Expr> {
    use crate::query::ast::SelectItem;
    let mut out = Vec::new();
    for j in &q.joins {
        let e = if crate::query::run::expr_references_alias(&j.on.lhs, j.source.alias()) {
            &j.on.rhs
        } else {
            &j.on.lhs
        };
        out.push(crate::query::plan::norm_window_expr(q, e));
    }
    for it in &q.select {
        if let SelectItem::Window { arg, over, .. } = it {
            if let Some(a) = arg {
                out.push(crate::query::plan::norm_window_expr(q, a));
            }
            for e in &over.partition_by {
                out.push(crate::query::plan::norm_window_expr(q, e));
            }
            for (e, _) in &over.order_by {
                out.push(crate::query::plan::norm_window_expr(q, e));
            }
        }
    }
    out
}

/// True if any `Attr::RefPath` in the query has an `Attr::Length` tail (e.g.
/// `s.value.@length`). Such a tail cannot be answered from the resolved dense
/// index alone in the late window (`LateCtx` has no per-object length array), so
/// the target array's length must be captured at scan time — keyed by the
/// array's own dense index, into the same tail table as scalar field tails. This
/// gates the `visit_array` length capture so non-Length-tail runs stay
/// byte/RSS-identical (no lengths recorded).
pub fn refwalk_has_length_tail(q: &crate::query::ast::Query) -> bool {
    use crate::query::ast::{Attr, Expr, Predicate, SelectItem};

    fn attr_has(a: &Attr) -> bool {
        match a {
            Attr::RefPath { tail, .. } => matches!(tail.as_ref(), Attr::Length) || attr_has(tail),
            Attr::ToHex(inner) => expr_has(inner),
            _ => false,
        }
    }
    // Mirror plan.rs `expr_for_each_attr`: a RefPath tail can hide inside any
    // Binary/Unary/Method sub-expression, so the full tree must be walked (not
    // just a bare-attr operand). The deferral gate + ref_walk arming both scan
    // the whole expr on BOTH sides, so this capture-arming must match or a
    // deferred term reads a Null tail and silently drops every row.
    fn expr_has(e: &Expr) -> bool {
        match e {
            Expr::Attr(a) => attr_has(a),
            Expr::Lit(_) => false,
            Expr::Binary { lhs, rhs, .. } => expr_has(lhs) || expr_has(rhs),
            Expr::Unary { arg, .. } => expr_has(arg),
            Expr::Method { receiver, args, .. } => expr_has(receiver) || args.iter().any(expr_has),
            Expr::Aggregate { .. } => false,
            Expr::Case { branches, else_ } => {
                branches
                    .iter()
                    .any(|(pred, then_e)| pred_has(pred) || expr_has(then_e))
                    || else_.as_ref().is_some_and(|e| expr_has(e))
            }
            Expr::Coalesce(args) => args.iter().any(expr_has),
            Expr::NullIf { lhs, rhs } => expr_has(lhs) || expr_has(rhs),
            Expr::Cast { expr, .. } => expr_has(expr),
        }
    }
    fn pred_has(p: &Predicate) -> bool {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => pred_has(a) || pred_has(b),
            Predicate::Not(a) => pred_has(a),
            Predicate::Compare { lhs, rhs, .. } => expr_has(lhs) || expr_has(rhs),
            Predicate::InSubquery { .. } | Predicate::InstanceOf(_) => false,
            Predicate::Exists { .. } => false,
            Predicate::Bool(_) => false,
        }
    }

    let select_has = q.select.iter().any(|item| match item {
        SelectItem::Attr(a) => attr_has(a),
        SelectItem::Aggregate { arg, filter, .. } => {
            matches!(arg.as_ref(), SelectItem::Attr(a) if attr_has(a))
                || filter.as_ref().is_some_and(pred_has)
        }
        SelectItem::Expr(e) => expr_has(e),
        _ => false,
    });
    let group_by_has = q.group_by.iter().any(expr_has);
    select_has || group_by_has || q.where_.as_ref().is_some_and(pred_has)
}

/// True if any `Attr::RefPath` in the query has an `Attr::ObjectAddress` tail
/// (e.g. `e.getKey()` lowered to `RefPath{hops:["key"], tail:ObjectAddress}`, or
/// a written `s.value.@objectAddress`). Like `@length`, the walked-to object's
/// address cannot be answered from its dense index alone in the late window: the
/// dense→address table is compressed away before the late window to protect the
/// RSS peak (`IdMap::new(&[])` in both the report and query paths). So each
/// visited object's OWN address is captured at scan time, keyed by its own dense
/// index, into the same tail table as scalar/length tails. This gates that
/// capture so non-address-tail runs stay byte/RSS-identical.
pub fn refwalk_has_address_tail(q: &crate::query::ast::Query) -> bool {
    use crate::query::ast::{Attr, Expr, Predicate, SelectItem};

    fn attr_has(a: &Attr) -> bool {
        match a {
            Attr::RefPath { tail, .. } => {
                matches!(tail.as_ref(), Attr::ObjectAddress) || attr_has(tail)
            }
            // @valueArray rewrites to RefPath{hops:["value"], tail:ObjectAddress} at plan
            // time; the original pre-rewrite query still has ValueArray here.
            Attr::ValueArray => true,
            Attr::ToHex(inner) => expr_has(inner),
            _ => false,
        }
    }
    // Full-tree walk, mirroring `refwalk_has_length_tail` — see the note there.
    fn expr_has(e: &Expr) -> bool {
        match e {
            Expr::Attr(a) => attr_has(a),
            Expr::Lit(_) => false,
            Expr::Binary { lhs, rhs, .. } => expr_has(lhs) || expr_has(rhs),
            Expr::Unary { arg, .. } => expr_has(arg),
            Expr::Method { receiver, args, .. } => expr_has(receiver) || args.iter().any(expr_has),
            Expr::Aggregate { .. } => false,
            Expr::Case { branches, else_ } => {
                branches
                    .iter()
                    .any(|(pred, then_e)| pred_has(pred) || expr_has(then_e))
                    || else_.as_ref().is_some_and(|e| expr_has(e))
            }
            Expr::Coalesce(args) => args.iter().any(expr_has),
            Expr::NullIf { lhs, rhs } => expr_has(lhs) || expr_has(rhs),
            Expr::Cast { expr, .. } => expr_has(expr),
        }
    }
    fn pred_has(p: &Predicate) -> bool {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => pred_has(a) || pred_has(b),
            Predicate::Not(a) => pred_has(a),
            Predicate::Compare { lhs, rhs, .. } => expr_has(lhs) || expr_has(rhs),
            Predicate::InSubquery { .. } | Predicate::InstanceOf(_) => false,
            Predicate::Exists { .. } => false,
            Predicate::Bool(_) => false,
        }
    }

    let select_has = q.select.iter().any(|item| match item {
        SelectItem::Attr(a) => attr_has(a),
        SelectItem::Aggregate { arg, filter, .. } => {
            matches!(arg.as_ref(), SelectItem::Attr(a) if attr_has(a))
                || filter.as_ref().is_some_and(pred_has)
        }
        SelectItem::Expr(e) => expr_has(e),
        _ => false,
    });
    let group_by_has = q.group_by.iter().any(expr_has);
    select_has || group_by_has || q.where_.as_ref().is_some_and(pred_has)
}

/// The query-gated RefWalk artifacts carried out of pass2 into the P2 late
/// window: the per-field forward CSR, the interned hop field-name table (the
/// `fwd_field` column's decoder), the captured tail-scalar side table, and
/// whether edge capture overflowed its cap. Built only when a RefWalk query
/// ran; `None` otherwise (the late window keeps empty slices / the shared empty
/// tail map, byte/RSS-identical to a non-RefWalk run).
pub struct RefWalkCsr {
    pub fwd_off: Vec<u32>,
    pub fwd_tgt: Vec<u32>,
    pub fwd_field: Vec<u32>,
    pub field_names: Vec<String>,
    pub tails: std::collections::HashMap<u64, crate::query::model::QueryValue>,
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_dedups_hop_fields_across_queries() {
        let names =
            intern_hop_fields(&[vec!["parent".into()], vec!["parent".into(), "next".into()]]);
        assert_eq!(names, vec!["parent".to_string(), "next".to_string()]);
    }

    #[test]
    fn intern_preserves_first_seen_order() {
        let names = intern_hop_fields(&[
            vec!["b".into(), "a".into()],
            vec!["a".into(), "c".into(), "b".into()],
        ]);
        assert_eq!(
            names,
            vec!["b".to_string(), "a".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn edges_into_csr_sorts_by_src_and_offsets() {
        let mut e = RefWalkEdges::new(100);
        e.push(2, 0, 9);
        e.push(0, 0, 5);
        e.push(0, 1, 7);
        let (off, tgt, fid) = e.into_csr(3);
        // node 0 has 2 edges, node 1 none, node 2 one
        assert_eq!(off, vec![0, 2, 2, 3]);
        assert_eq!(tgt, vec![5, 7, 9]);
        assert_eq!(fid, vec![0, 1, 0]);
    }

    #[test]
    fn edges_cap_sets_truncated() {
        let mut e = RefWalkEdges::new(1);
        e.push(0, 0, 1);
        assert!(!e.truncated());
        e.push(0, 0, 2);
        assert!(e.truncated());
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn empty_edges_into_csr_all_zero_offsets() {
        let e = RefWalkEdges::new(10);
        assert!(e.is_empty());
        let (off, tgt, fid) = e.into_csr(4);
        assert_eq!(off, vec![0, 0, 0, 0, 0]);
        assert!(tgt.is_empty());
        assert!(fid.is_empty());
    }

    #[test]
    fn edge_on_last_node_boundary() {
        // Only src n-1 has an edge; offsets must not overflow the n+1 array.
        let mut e = RefWalkEdges::new(10);
        e.push(3, 0, 42);
        let (off, tgt, fid) = e.into_csr(4);
        assert_eq!(off, vec![0, 0, 0, 0, 1]);
        assert_eq!(tgt, vec![42]);
        assert_eq!(fid, vec![0]);
    }

    #[test]
    fn multiple_fields_on_one_src_preserve_dst_pairing() {
        let mut e = RefWalkEdges::new(10);
        e.push(0, 0, 100);
        e.push(0, 2, 200);
        e.push(0, 1, 300);
        let (off, tgt, fid) = e.into_csr(1);
        assert_eq!(off, vec![0, 3]);
        // push order preserved within src: (fid,dst) pairs stay aligned.
        assert_eq!(fid, vec![0, 2, 1]);
        assert_eq!(tgt, vec![100, 200, 300]);
    }

    #[test]
    fn refwalk_field_names_gathers_select_and_where_hops() {
        let q = crate::query::parse::parse("SELECT x.parent.name FROM C x WHERE x.next.hash > 0")
            .unwrap();
        let names = refwalk_field_names(&q);
        // hop fields (parent, next). The SELECTed tail `name` is interned too (it may
        // be an object reference); the compared tail `hash` (x.next.hash > 0) is
        // always scalar and stays out.
        assert!(names.contains(&"parent".to_string()));
        assert!(names.contains(&"next".to_string()));
        assert!(names.contains(&"name".to_string()));
        assert!(!names.contains(&"hash".to_string()));
    }

    /// `n.val.cache IS NOT NULL` needs the `cache` reference edge; a scalar
    /// comparison tail does not.
    #[test]
    fn refwalk_field_names_interns_null_checked_tail() {
        let q = crate::query::parse::parse(
            "SELECT x.id FROM C x WHERE x.val.cache IS NOT NULL AND x.val.count > 3",
        )
        .unwrap();
        let names = refwalk_field_names(&q);
        assert!(names.contains(&"cache".to_string()), "{names:?}");
        assert!(!names.contains(&"count".to_string()), "{names:?}");
    }

    #[test]
    fn refwalk_field_names_empty_when_no_refpath() {
        let q = crate::query::parse::parse("SELECT x.count FROM C x").unwrap();
        assert!(refwalk_field_names(&q).is_empty());
    }

    #[test]
    fn refwalk_field_names_includes_value_for_value_array() {
        // @valueArray on java.lang.String uses the "value" hop; refwalk_field_names
        // must emit it even though the original query has Attr::ValueArray (not RefPath).
        let q = crate::query::parse::parse("SELECT @valueArray FROM java.lang.String s").unwrap();
        let names = refwalk_field_names(&q);
        assert!(
            names.contains(&"value".to_string()),
            "expected 'value' in field names, got: {:?}",
            names
        );
    }

    #[test]
    fn refwalk_has_address_tail_true_for_value_array() {
        let q = crate::query::parse::parse("SELECT @valueArray FROM java.lang.String s").unwrap();
        assert!(
            refwalk_has_address_tail(&q),
            "@valueArray implies an ObjectAddress tail"
        );
    }

    #[test]
    fn refwalk_tail_field_names_gathers_field_tails() {
        let q = crate::query::parse::parse("SELECT x.parent.name FROM C x WHERE x.next.hash > 0")
            .unwrap();
        let tails = refwalk_tail_field_names(&q);
        assert!(tails.contains(&"name".to_string()));
        assert!(tails.contains(&"hash".to_string()));
        // hop fields are NOT tails.
        assert!(!tails.contains(&"parent".to_string()));
        assert!(!tails.contains(&"next".to_string()));
    }

    #[test]
    fn refwalk_has_length_tail_detects_select_and_where() {
        // SELECT tail.
        let q =
            crate::query::parse::parse("SELECT s.value.@length FROM java.lang.String s").unwrap();
        assert!(refwalk_has_length_tail(&q));
        // WHERE tail.
        let q = crate::query::parse::parse(
            "SELECT s FROM java.lang.String s WHERE s.value.@length > 3",
        )
        .unwrap();
        assert!(refwalk_has_length_tail(&q));
        // A field tail (not @length) does NOT arm length capture.
        let q = crate::query::parse::parse("SELECT x.parent.name FROM C x").unwrap();
        assert!(!refwalk_has_length_tail(&q));
        // A bare @length (no RefPath) is the array-FROM path, not a RefPath tail.
        let q = crate::query::parse::parse("SELECT @length FROM char[]").unwrap();
        assert!(!refwalk_has_length_tail(&q));
    }

    #[test]
    fn refwalk_has_length_tail_detects_rhs_and_wrapped() {
        // Tail on the RHS of a comparison must arm capture (the deferral gate and
        // ref_walk arming both scan RHS, so capture must too or rows silently drop).
        let q = crate::query::parse::parse(
            "SELECT s FROM java.lang.String s WHERE 3 < s.value.@length",
        )
        .unwrap();
        assert!(
            refwalk_has_length_tail(&q),
            "RHS @length tail must arm capture"
        );
        // Tail wrapped in an arithmetic Binary on the LHS.
        let q = crate::query::parse::parse(
            "SELECT s FROM java.lang.String s WHERE s.value.@length + 1 > 4",
        )
        .unwrap();
        assert!(
            refwalk_has_length_tail(&q),
            "wrapped @length tail must arm capture"
        );
        // Tail wrapped in a SELECT-list expression.
        let q = crate::query::parse::parse("SELECT s.value.@length + 1 FROM java.lang.String s")
            .unwrap();
        assert!(
            refwalk_has_length_tail(&q),
            "SELECT-expr @length tail must arm capture"
        );
    }

    #[test]
    fn refwalk_has_address_tail_detects_rhs_and_wrapped() {
        let q = crate::query::parse::parse(
            "SELECT s FROM java.util.HashMap$Node s WHERE 0 < s.key.@objectAddress",
        )
        .unwrap();
        assert!(
            refwalk_has_address_tail(&q),
            "RHS @objectAddress tail must arm capture"
        );
        let q = crate::query::parse::parse(
            "SELECT s.value.@objectAddress + 0 FROM java.util.HashMap$Node s",
        )
        .unwrap();
        assert!(
            refwalk_has_address_tail(&q),
            "SELECT-expr @objectAddress tail must arm capture"
        );
    }

    #[test]
    fn refwalk_tails_capping_and_lookup() {
        use crate::query::model::QueryValue;
        let mut t = RefWalkTails::new(1);
        let k = field_kind("f");
        t.insert(3, k, QueryValue::Int(42));
        assert!(!t.truncated());
        assert_eq!(t.get(3, k), Some(&QueryValue::Int(42)));
        // cap hit on a NEW key → dropped + truncated.
        t.insert(4, k, QueryValue::Int(99));
        assert!(t.truncated());
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(4, k), None);
        // updating an existing key does not trip the cap.
        t.insert(3, k, QueryValue::Int(7));
        assert_eq!(t.get(3, k), Some(&QueryValue::Int(7)));
    }

    /// Two different tails off the SAME walked object must not overwrite each
    /// other (previously one slot per object: `n.val.a` and `n.val.b` both read
    /// whichever field was captured last).
    #[test]
    fn refwalk_tails_distinct_kinds_do_not_collide() {
        use crate::query::model::QueryValue;
        let mut t = RefWalkTails::new(usize::MAX);
        t.insert(5, field_kind("a"), QueryValue::Int(1));
        t.insert(5, field_kind("b"), QueryValue::Int(2));
        t.insert(5, TAIL_KIND_ADDRESS, QueryValue::Int(0x10));
        t.insert(5, TAIL_KIND_LENGTH, QueryValue::Int(9));
        assert_eq!(t.get(5, field_kind("a")), Some(&QueryValue::Int(1)));
        assert_eq!(t.get(5, field_kind("b")), Some(&QueryValue::Int(2)));
        assert_eq!(t.get(5, TAIL_KIND_ADDRESS), Some(&QueryValue::Int(0x10)));
        assert_eq!(t.get(5, TAIL_KIND_LENGTH), Some(&QueryValue::Int(9)));
        assert_ne!(field_kind("a"), TAIL_KIND_ADDRESS);
        assert_eq!(field_kind("x") & 0x8000_0000, 0);
    }

    #[test]
    fn refwalk_field_names_includes_group_by_hops() {
        // GROUP BY s.value.@objectAddress uses the "value" hop; must appear in field names.
        let q = crate::query::parse::parse(
            "SELECT s.value.@objectAddress, COUNT(*) FROM java.lang.String s \
             GROUP BY s.value.@objectAddress",
        )
        .unwrap();
        let names = refwalk_field_names(&q);
        assert!(
            names.contains(&"value".to_string()),
            "expected 'value' in field names for GROUP BY RefPath, got: {:?}",
            names
        );
    }

    #[test]
    fn refwalk_has_address_tail_true_for_group_by_refpath() {
        let q = crate::query::parse::parse(
            "SELECT s.value.@objectAddress, COUNT(*) FROM java.lang.String s \
             GROUP BY s.value.@objectAddress",
        )
        .unwrap();
        assert!(
            refwalk_has_address_tail(&q),
            "GROUP BY s.value.@objectAddress must trigger address-tail capture"
        );
    }

    #[test]
    fn refwalk_field_names_includes_entries_backing_fields_for_arraylist() {
        // FROM ENTRIES java.util.ArrayList must include "elementData" (the array_field)
        // so the forward CSR captures that edge during pass2.
        let q = crate::query::parse::parse("SELECT x.@objectId FROM ENTRIES java.util.ArrayList x")
            .unwrap();
        let names = refwalk_field_names(&q);
        assert!(
            names.contains(&"elementData".to_string()),
            "expected 'elementData' in field names for FROM ENTRIES ArrayList, got: {:?}",
            names
        );
    }

    #[test]
    fn refwalk_field_names_includes_entries_backing_fields_for_hashmap() {
        // FROM ENTRIES java.util.HashMap must include "table", "key", "value", "next".
        let q = crate::query::parse::parse(
            "SELECT k.@objectId, v.@objectId FROM ENTRIES java.util.HashMap",
        )
        .unwrap();
        let names = refwalk_field_names(&q);
        for expected in &["table", "key", "value", "next"] {
            assert!(
                names.contains(&expected.to_string()),
                "expected '{expected}' in field names for FROM ENTRIES HashMap, got: {:?}",
                names
            );
        }
    }
}
