//! Joins over a heap class must see WHERE, GROUP BY, aggregates, windows and
//! ORDER BY *after* the join: `WHERE v.tag IS NULL`, `GROUP BY v.tag`,
//! `ON i.qty * 2 = v.k` all read columns of the JOIN source, which a heap scan
//! does not have.
//!
//! The heap scan only ever projects columns of the FROM object. So a query
//! `SELECT <exprs> FROM Class a JOIN (VALUES …) v ON … WHERE … GROUP BY …` is
//! rewritten, right after parsing, into the equivalent row-source query
//!
//! ```text
//! SELECT <exprs over __c0, __c1, …> FROM (
//!     SELECT <leaf0> AS __c0, <leaf1> AS __c1, … FROM Class a WHERE <lhs-only conjuncts>
//! ) a JOIN (VALUES …) v ON … WHERE … GROUP BY …
//! ```
//!
//! where every attribute of the FROM object (`a.count`, `toString(a.name)`,
//! `@retainedHeapSize`, a reference path, …) is one "leaf" column of the inner
//! heap query. The outer query then runs on rows (the same machinery that runs
//! `FROM (VALUES …)` and CTEs), where joins, filters, aggregates and windows
//! all see the joined row.

use std::collections::HashSet;

use crate::query::ast::{
    Attr, CompareOp, Expr, FromSource, JoinSource, Predicate, Query, SelectItem, Value,
};

/// Rewrite `q` (and its UNION / INTERSECT / EXCEPT branches) when it joins a
/// VALUES table to a heap class. Leaves every other query untouched.
pub(crate) fn lift(q: &mut Query) {
    for b in q
        .union_branches
        .iter_mut()
        .chain(q.intersect_branches.iter_mut())
        .chain(q.except_branches.iter_mut())
    {
        lift(b);
    }
    if q.joins.is_empty() || !matches!(q.from, FromSource::Class(_)) || q.retained_set {
        return;
    }
    let mut rhs_aliases: Vec<String> = Vec::new();
    let mut rhs_cols: HashSet<String> = HashSet::new();
    for j in &q.joins {
        match &j.source {
            JoinSource::Values { alias, columns, .. } => {
                rhs_aliases.push(alias.clone());
                rhs_cols.extend(columns.iter().cloned());
            }
            _ => return,
        }
    }
    // `SELECT *` (or the bare alias): the FROM object itself, then every column of the JOIN
    // sources, like the joined row it stands for.
    if let Some(al) = q.alias.clone() {
        if q.select.iter().any(|s| matches!(s, SelectItem::Star)) {
            if q.select_aliases.len() < q.select.len() {
                q.select_aliases.resize(q.select.len(), None);
            }
            let mut new_sel: Vec<SelectItem> = Vec::new();
            let mut new_al: Vec<Option<String>> = Vec::new();
            for (it, a) in q.select.iter().zip(q.select_aliases.iter()) {
                if matches!(it, SelectItem::Star) {
                    new_sel.push(SelectItem::Attr(Attr::Field(al.clone())));
                    new_al.push(Some(al.clone()));
                    for j in &q.joins {
                        if let JoinSource::Values { alias, columns, .. } = &j.source {
                            for c in columns {
                                new_sel.push(SelectItem::Attr(Attr::Field(format!("{alias}.{c}"))));
                                new_al.push(Some(c.clone()));
                            }
                        }
                    }
                } else {
                    new_sel.push(it.clone());
                    new_al.push(a.clone());
                }
            }
            q.select = new_sel;
            q.select_aliases = new_al;
        }
    }
    if q.select.iter().any(|s| {
        !matches!(
            s,
            SelectItem::Attr(_)
                | SelectItem::Expr(_)
                | SelectItem::Aggregate { .. }
                | SelectItem::Window { .. }
        )
    }) {
        return;
    }
    let aliases: HashSet<String> = q.select_aliases.iter().flatten().cloned().collect();
    let cx = Cx {
        rhs_aliases,
        rhs_cols,
        aliases,
        from_refs: q.from_refs.iter().cloned().collect(),
    };
    // Constructs the rewrite cannot carry (identity-based predicates) are fine in
    // a conjunct that reads only the FROM object (it runs in the inner heap
    // query); mixed with a JOIN column the query keeps its heap-scan path.
    if let Some(w) = &q.where_ {
        let mut conj = Vec::new();
        split_and(w.clone(), &mut conj);
        if conj
            .iter()
            .any(|c| pred_has_unliftable(c) && pred_touches_rhs(c, &cx))
        {
            return;
        }
    }
    if let Some(h) = &q.having {
        if pred_has_unliftable(h) {
            return;
        }
    }

    // The parser does not alias-strip / path-lower JOIN `ON` expressions or
    // window keys; do it here so their leaves match the select list's.
    let alias = q.alias.clone();
    for j in q.joins.iter_mut() {
        crate::query::parse::normalize_expr(&mut j.on.lhs, alias.as_deref());
        crate::query::parse::normalize_expr(&mut j.on.rhs, alias.as_deref());
    }
    for it in q.select.iter_mut() {
        if let SelectItem::Window { arg, over, .. } = it {
            if let Some(a) = arg {
                crate::query::parse::normalize_expr(a, alias.as_deref());
            }
            for e in over.partition_by.iter_mut() {
                crate::query::parse::normalize_expr(e, alias.as_deref());
            }
            for (e, _) in over.order_by.iter_mut() {
                crate::query::parse::normalize_expr(e, alias.as_deref());
            }
        }
    }

    // WHERE conjuncts that read only the FROM object run in the inner heap query.
    let mut pushed: Vec<Predicate> = Vec::new();
    let mut kept: Vec<Predicate> = Vec::new();
    if let Some(w) = q.where_.take() {
        let mut conj = Vec::new();
        split_and(w, &mut conj);
        for c in conj {
            if pred_touches_rhs(&c, &cx) {
                kept.push(c);
            } else {
                pushed.push(c);
            }
        }
    }

    let mut leaves: Vec<Leaf> = Vec::new();
    let mut rw = Rewriter {
        cx: &cx,
        leaves: &mut leaves,
        alias_ok: false,
    };

    // Keep every output column's name: an item that is rewritten is aliased
    // with the name it had before.
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    for (i, it) in q.select.iter_mut().enumerate() {
        let before = it.clone();
        rw.select_item(it);
        if q.select_aliases[i].is_none() {
            let name = crate::query::execute::column_name(&before);
            if *it != before {
                q.select_aliases[i] = Some(name);
            } else {
                // A JOIN-source column keeps its bare name (`v.label` -> `label`),
                // as the heap-scan join always projected it.
                for al in &cx.rhs_aliases {
                    if let Some(rest) = name.strip_prefix(&format!("{al}.")) {
                        q.select_aliases[i] = Some(rest.to_string());
                    }
                }
            }
        }
    }
    let mut new_where: Option<Predicate> = None;
    for mut c in kept {
        rw.pred(&mut c);
        new_where = Some(match new_where {
            None => c,
            Some(p) => Predicate::And(Box::new(p), Box::new(c)),
        });
    }
    q.where_ = new_where;
    for e in q.group_by.iter_mut() {
        rw.expr(e);
    }
    for j in q.joins.iter_mut() {
        rw.expr(&mut j.on.lhs);
        rw.expr(&mut j.on.rhs);
    }
    // Only HAVING / ORDER BY may name a SELECT alias (`ORDER BY n`).
    rw.alias_ok = true;
    if let Some(h) = q.having.as_mut() {
        rw.pred(h);
    }
    if let Some(ob) = q.order_by.as_mut() {
        for (e, _) in ob.keys.iter_mut() {
            rw.expr(e);
        }
    }

    // The inner heap query: one column per leaf.
    let mut inner_select: Vec<SelectItem> = Vec::new();
    let mut inner_aliases: Vec<Option<String>> = Vec::new();
    for (i, leaf) in leaves.iter().enumerate() {
        inner_select.push(match leaf {
            Leaf::Attr(a) => SelectItem::Attr(a.clone()),
            // `x INSTANCEOF C` next to a JOIN column (`.. OR v.tag = "five"`): the
            // heap query computes the truth value, the outer row query tests it.
            Leaf::InstanceOf(c) => SelectItem::Expr(Box::new(Expr::Case {
                branches: vec![(
                    Predicate::InstanceOf(c.clone()),
                    Expr::Lit(Value::Bool(true)),
                )],
                else_: Some(Box::new(Expr::Lit(Value::Bool(false)))),
            })),
        });
        inner_aliases.push(Some(format!("__c{i}")));
    }
    if inner_select.is_empty() {
        inner_select.push(SelectItem::Attr(Attr::ObjectId));
        inner_aliases.push(Some("__c0".to_string()));
    }
    let mut inner_where: Option<Predicate> = None;
    for c in pushed {
        inner_where = Some(match inner_where {
            None => c,
            Some(p) => Predicate::And(Box::new(p), Box::new(c)),
        });
    }
    let inner = Query {
        ctes: Vec::new(),
        distinct: false,
        select: inner_select,
        select_aliases: inner_aliases,
        retained_set: false,
        from: q.from.clone(),
        alias: q.alias.clone(),
        joins: Vec::new(),
        where_: inner_where,
        order_by: None,
        limit: None,
        offset: None,
        union_branches: Vec::new(),
        union_all: false,
        union_limit: None,
        union_order_by: None,
        from_refs: Vec::new(),
        group_by: Vec::new(),
        having: None,
        intersect_branches: Vec::new(),
        except_branches: Vec::new(),
    };
    q.from = FromSource::Subquery(Box::new(inner));
}

struct Cx {
    rhs_aliases: Vec<String>,
    rhs_cols: HashSet<String>,
    aliases: HashSet<String>,
    /// Field names the query wrote qualified by the FROM alias (`i.qty`): such a
    /// bare name is the FROM object's field even when a JOIN column or a SELECT
    /// alias carries the same name.
    from_refs: HashSet<String>,
}

impl Cx {
    /// An attribute that does not read the FROM object: a column of a JOIN
    /// source (`v.tag`, or an unqualified column name of one) or a reference
    /// to a SELECT alias.
    ///
    /// `alias_ok`: a bare name may be a SELECT alias (only in ORDER BY / HAVING;
    /// elsewhere an alias is not visible, so a same-named bare field is the FROM
    /// object's).
    fn is_row_column(&self, a: &Attr, alias_ok: bool) -> bool {
        match a {
            Attr::Field(f) => {
                if let Some((head, _)) = f.split_once('.') {
                    self.rhs_aliases.iter().any(|al| al == head)
                } else if self.from_refs.contains(f) {
                    false
                } else {
                    self.rhs_cols.contains(f) || (alias_ok && self.aliases.contains(f))
                }
            }
            Attr::RefPath { hops, .. } => hops
                .first()
                .is_some_and(|h| self.rhs_aliases.iter().any(|al| al == h)),
            _ => false,
        }
    }
}

/// One column of the inner heap query.
#[derive(PartialEq)]
enum Leaf {
    Attr(Attr),
    /// The truth value of `INSTANCEOF <class>` on the FROM object.
    InstanceOf(String),
}

struct Rewriter<'a> {
    cx: &'a Cx,
    leaves: &'a mut Vec<Leaf>,
    alias_ok: bool,
}

impl Rewriter<'_> {
    fn leaf(&mut self, a: &mut Attr) {
        if self.cx.is_row_column(a, self.alias_ok) {
            return;
        }
        let idx = self.leaf_index(Leaf::Attr(a.clone()));
        *a = Attr::Field(format!("__c{idx}"));
    }

    fn leaf_index(&mut self, leaf: Leaf) -> usize {
        match self.leaves.iter().position(|l| *l == leaf) {
            Some(i) => i,
            None => {
                self.leaves.push(leaf);
                self.leaves.len() - 1
            }
        }
    }

    fn select_item(&mut self, it: &mut SelectItem) {
        match it {
            SelectItem::Attr(a) => self.leaf(a),
            SelectItem::Expr(e) => self.expr(e),
            SelectItem::Aggregate { arg, filter, .. } => {
                self.select_item(arg);
                if let Some(p) = filter {
                    self.pred(p);
                }
            }
            SelectItem::Window { arg, over, .. } => {
                if let Some(a) = arg {
                    self.expr(a);
                }
                for e in over.partition_by.iter_mut() {
                    self.expr(e);
                }
                for (e, _) in over.order_by.iter_mut() {
                    self.expr(e);
                }
            }
            _ => {}
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        match e {
            Expr::Attr(a) => self.leaf(a),
            Expr::Lit(_) => {}
            Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            Expr::Unary { arg, .. } => self.expr(arg),
            Expr::Method { receiver, args, .. } => {
                self.expr(receiver);
                for a in args.iter_mut() {
                    self.expr(a);
                }
            }
            Expr::Aggregate { arg, .. } => self.select_item(arg),
            Expr::Case { branches, else_ } => {
                for (p, t) in branches.iter_mut() {
                    self.pred(p);
                    self.expr(t);
                }
                if let Some(e2) = else_ {
                    self.expr(e2);
                }
            }
            Expr::Coalesce(args) => {
                for a in args.iter_mut() {
                    self.expr(a);
                }
            }
            Expr::Cast { expr, .. } => self.expr(expr),
        }
    }

    fn pred(&mut self, p: &mut Predicate) {
        match p {
            Predicate::And(a, b) | Predicate::Or(a, b) => {
                self.pred(a);
                self.pred(b);
            }
            Predicate::Not(a) => self.pred(a),
            Predicate::Compare { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            Predicate::InstanceOf(c) => {
                let idx = self.leaf_index(Leaf::InstanceOf(c.clone()));
                *p = Predicate::Compare {
                    lhs: Expr::Attr(Attr::Field(format!("__c{idx}"))),
                    op: CompareOp::Eq,
                    rhs: Expr::Lit(Value::Bool(true)),
                };
            }
            Predicate::Bool(_) | Predicate::InSubquery { .. } | Predicate::Exists { .. } => {}
        }
    }
}

fn split_and(p: Predicate, out: &mut Vec<Predicate>) {
    match p {
        Predicate::And(a, b) => {
            split_and(*a, out);
            split_and(*b, out);
        }
        other => out.push(other),
    }
}

fn pred_has_unliftable(p: &Predicate) -> bool {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            pred_has_unliftable(a) || pred_has_unliftable(b)
        }
        Predicate::Not(a) => pred_has_unliftable(a),
        Predicate::InSubquery { .. } | Predicate::Exists { .. } => true,
        // `INSTANCEOF` on the FROM object is carried as a boolean leaf column.
        Predicate::InstanceOf(_) | Predicate::Compare { .. } | Predicate::Bool(_) => false,
    }
}

fn pred_touches_rhs(p: &Predicate, cx: &Cx) -> bool {
    let mut found = false;
    let mut probe = |a: &Attr| {
        if cx.is_row_column(a, false) {
            found = true;
        }
    };
    visit_pred_attrs(p, &mut probe);
    found
}

pub(crate) fn visit_pred_attrs(p: &Predicate, f: &mut dyn FnMut(&Attr)) {
    match p {
        Predicate::And(a, b) | Predicate::Or(a, b) => {
            visit_pred_attrs(a, f);
            visit_pred_attrs(b, f);
        }
        Predicate::Not(a) => visit_pred_attrs(a, f),
        Predicate::Compare { lhs, rhs, .. } => {
            visit_expr_attrs(lhs, f);
            visit_expr_attrs(rhs, f);
        }
        _ => {}
    }
}

pub(crate) fn visit_expr_attrs(e: &Expr, f: &mut dyn FnMut(&Attr)) {
    match e {
        Expr::Attr(a) => f(a),
        Expr::Lit(_) => {}
        Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
            visit_expr_attrs(lhs, f);
            visit_expr_attrs(rhs, f);
        }
        Expr::Unary { arg, .. } => visit_expr_attrs(arg, f),
        Expr::Method { receiver, args, .. } => {
            visit_expr_attrs(receiver, f);
            for a in args {
                visit_expr_attrs(a, f);
            }
        }
        Expr::Aggregate { .. } => {}
        Expr::Case { branches, else_ } => {
            for (p, t) in branches {
                visit_pred_attrs(p, f);
                visit_expr_attrs(t, f);
            }
            if let Some(e2) = else_ {
                visit_expr_attrs(e2, f);
            }
        }
        Expr::Coalesce(args) => {
            for a in args {
                visit_expr_attrs(a, f);
            }
        }
        Expr::Cast { expr, .. } => visit_expr_attrs(expr, f),
    }
}

// ── Expressions that wrap an aggregate ────────────────────────────────────────

fn expr_has_aggregate(e: &Expr) -> bool {
    match e {
        Expr::Aggregate { .. } => true,
        Expr::Attr(_) | Expr::Lit(_) => false,
        Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
            expr_has_aggregate(lhs) || expr_has_aggregate(rhs)
        }
        Expr::Unary { arg, .. } => expr_has_aggregate(arg),
        Expr::Method { receiver, args, .. } => {
            expr_has_aggregate(receiver) || args.iter().any(expr_has_aggregate)
        }
        Expr::Case { branches, else_ } => {
            branches.iter().any(|(_, t)| expr_has_aggregate(t))
                || else_.as_deref().is_some_and(expr_has_aggregate)
        }
        Expr::Coalesce(args) => args.iter().any(expr_has_aggregate),
        Expr::Cast { expr, .. } => expr_has_aggregate(expr),
    }
}

/// Replace group-by sub-expressions by `__gk<j>` and aggregates by `__ag<k>`
/// (collecting the aggregates in `aggs`, deduplicated).
fn rewrite_over_groups(e: &mut Expr, groups: &[Expr], aggs: &mut Vec<SelectItem>) {
    if let Some(j) = groups.iter().position(|g| g == e) {
        *e = Expr::Attr(Attr::Field(format!("__gk{j}")));
        return;
    }
    match e {
        Expr::Aggregate { func, arg } => {
            let item = SelectItem::Aggregate {
                func: *func,
                arg: arg.clone(),
                filter: None,
            };
            let k = aggs.iter().position(|a| *a == item).unwrap_or_else(|| {
                aggs.push(item);
                aggs.len() - 1
            });
            *e = Expr::Attr(Attr::Field(format!("__ag{k}")));
        }
        Expr::Attr(_) | Expr::Lit(_) => {}
        Expr::Binary { lhs, rhs, .. } | Expr::NullIf { lhs, rhs } => {
            rewrite_over_groups(lhs, groups, aggs);
            rewrite_over_groups(rhs, groups, aggs);
        }
        Expr::Unary { arg, .. } => rewrite_over_groups(arg, groups, aggs),
        Expr::Method { receiver, args, .. } => {
            rewrite_over_groups(receiver, groups, aggs);
            for a in args.iter_mut() {
                rewrite_over_groups(a, groups, aggs);
            }
        }
        Expr::Case { branches, else_ } => {
            for (_, t) in branches.iter_mut() {
                rewrite_over_groups(t, groups, aggs);
            }
            if let Some(x) = else_ {
                rewrite_over_groups(x, groups, aggs);
            }
        }
        Expr::Coalesce(args) => {
            for a in args.iter_mut() {
                rewrite_over_groups(a, groups, aggs);
            }
        }
        Expr::Cast { expr, .. } => rewrite_over_groups(expr, groups, aggs),
    }
}

fn attr_or_expr_item(e: Expr) -> SelectItem {
    match e {
        Expr::Attr(a) => SelectItem::Attr(a),
        other => SelectItem::Expr(Box::new(other)),
    }
}

/// `SELECT CAST(COUNT(*) AS FLOAT) AS n FROM C` (an expression that wraps an
/// aggregate): the heap scan folds aggregates per group, but evaluates an
/// expression item per object, so the wrapped aggregate read NULL and the
/// query returned one NULL row per object. The query is rewritten into the
/// aggregate itself (an inner query that computes the group keys and every
/// aggregate) and a row-level outer query that evaluates the expressions over
/// those columns:
///
/// ```text
/// SELECT CAST(__ag0 AS FLOAT) AS n FROM (SELECT COUNT(*) AS __ag0 FROM C) __agg
/// ```
pub(crate) fn lift_aggregate_exprs(q: &mut Query) {
    for b in q
        .union_branches
        .iter_mut()
        .chain(q.intersect_branches.iter_mut())
        .chain(q.except_branches.iter_mut())
    {
        lift_aggregate_exprs(b);
    }
    let wraps = q
        .select
        .iter()
        .any(|it| matches!(it, SelectItem::Expr(e) if expr_has_aggregate(e)));
    let source_ok = matches!(
        q.from,
        FromSource::Class(_) | FromSource::Subquery(_) | FromSource::Values { .. }
    );
    if !wraps || !source_ok || !q.joins.is_empty() || q.retained_set {
        return;
    }
    if q.select_aliases.len() < q.select.len() {
        q.select_aliases.resize(q.select.len(), None);
    }
    let groups: Vec<Expr> = q.group_by.clone();
    let mut aggs: Vec<SelectItem> = Vec::new();
    let mut outer_select: Vec<SelectItem> = Vec::new();
    let mut outer_aliases: Vec<Option<String>> = Vec::new();
    for (it, al) in q.select.iter().zip(q.select_aliases.iter()) {
        let name = al
            .clone()
            .unwrap_or_else(|| crate::query::execute::column_name(it));
        let new = match it {
            SelectItem::Aggregate { .. } => {
                let k = aggs.iter().position(|a| a == it).unwrap_or_else(|| {
                    aggs.push(it.clone());
                    aggs.len() - 1
                });
                SelectItem::Attr(Attr::Field(format!("__ag{k}")))
            }
            SelectItem::Expr(e) => {
                let mut e2 = (**e).clone();
                rewrite_over_groups(&mut e2, &groups, &mut aggs);
                attr_or_expr_item(e2)
            }
            SelectItem::Attr(a) => {
                let mut e2 = Expr::Attr(a.clone());
                rewrite_over_groups(&mut e2, &groups, &mut aggs);
                attr_or_expr_item(e2)
            }
            other => other.clone(),
        };
        outer_select.push(new);
        outer_aliases.push(Some(name));
    }
    let mut outer_order = q.order_by.clone();
    if let Some(ob) = outer_order.as_mut() {
        for (k, _) in ob.keys.iter_mut() {
            rewrite_over_groups(k, &groups, &mut aggs);
        }
    }

    let mut inner_select: Vec<SelectItem> = Vec::new();
    let mut inner_aliases: Vec<Option<String>> = Vec::new();
    for (j, g) in groups.iter().enumerate() {
        inner_select.push(attr_or_expr_item(g.clone()));
        inner_aliases.push(Some(format!("__gk{j}")));
    }
    for (k, a) in aggs.into_iter().enumerate() {
        inner_select.push(a);
        inner_aliases.push(Some(format!("__ag{k}")));
    }
    let inner = Query {
        ctes: Vec::new(),
        distinct: false,
        select: inner_select,
        select_aliases: inner_aliases,
        retained_set: false,
        from: q.from.clone(),
        alias: q.alias.clone(),
        joins: Vec::new(),
        where_: q.where_.take(),
        order_by: None,
        limit: None,
        offset: None,
        union_branches: Vec::new(),
        union_all: false,
        union_limit: None,
        union_order_by: None,
        from_refs: Vec::new(),
        group_by: std::mem::take(&mut q.group_by),
        having: q.having.take(),
        intersect_branches: Vec::new(),
        except_branches: Vec::new(),
    };
    q.select = outer_select;
    q.select_aliases = outer_aliases;
    q.order_by = outer_order;
    q.from = FromSource::Subquery(Box::new(inner));
    q.alias = Some("__agg".to_string());
}

/// Field names a (not yet alias-stripped) query writes as `<from alias>.<field>`.
/// Recorded before normalization erases the qualifier, so the JOIN lift can tell
/// `i.qty` (the FROM object's field) from a JOIN column or SELECT alias `qty`.
pub(crate) fn collect_from_refs(q: &Query) -> Vec<String> {
    let Some(alias) = q.alias.as_deref() else {
        return Vec::new();
    };
    let prefix = format!("{alias}.");
    let mut out: Vec<String> = Vec::new();
    let mut note = |a: &Attr| {
        if let Attr::Field(n) = a {
            if let Some(f) = n.strip_prefix(&prefix) {
                if !f.contains('.') && !out.iter().any(|o| o == f) {
                    out.push(f.to_string());
                }
            }
        }
    };
    fn item(it: &SelectItem, f: &mut dyn FnMut(&Attr)) {
        match it {
            SelectItem::Attr(a) => f(a),
            SelectItem::Expr(e) => visit_expr_attrs(e, f),
            SelectItem::Aggregate { arg, filter, .. } => {
                item(arg, f);
                if let Some(p) = filter {
                    visit_pred_attrs(p, f);
                }
            }
            SelectItem::Window { arg, over, .. } => {
                if let Some(a) = arg {
                    visit_expr_attrs(a, f);
                }
                for e in &over.partition_by {
                    visit_expr_attrs(e, f);
                }
                for (e, _) in &over.order_by {
                    visit_expr_attrs(e, f);
                }
            }
            _ => {}
        }
    }
    for it in &q.select {
        item(it, &mut note);
    }
    if let Some(w) = &q.where_ {
        visit_pred_attrs(w, &mut note);
    }
    for e in &q.group_by {
        visit_expr_attrs(e, &mut note);
    }
    if let Some(h) = &q.having {
        visit_pred_attrs(h, &mut note);
    }
    if let Some(ob) = &q.order_by {
        for (e, _) in &ob.keys {
            visit_expr_attrs(e, &mut note);
        }
    }
    for j in &q.joins {
        visit_expr_attrs(&j.on.lhs, &mut note);
        visit_expr_attrs(&j.on.rhs, &mut note);
    }
    out
}
