//! Oracle support, part 3: the check families (each is a named oracle). A check
//! registers the queries it needs and a closure that reads their results (default and
//! `--all` mode) and decides pass / skip / fail. See `docs/OQL-TESTING.md`.
//! The including crate must declare `oracle_model` and `oracle_run`.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::oracle_model::*;
use crate::oracle_run::*;
use crate::table_matcher::Table;

const FROM: &str = "FROM app.Item i";

type M = Rc<Model>;

fn row_cells(m: &Model, r: usize) -> Vec<String> {
    let it = &m.items[r];
    vec![it.qty.to_string(), it.price.to_string(), show_s(&it.name)]
}

fn mode_rows(m: &Model, mode: Mode) -> Vec<usize> {
    m.rows(mode == Mode::All)
}

/// Aggregates of a column of nullable ints: (count*, count, sum, min, max).
fn aggs(vals: &[Option<i64>]) -> (i64, i64, Option<i64>, Option<i64>, Option<i64>) {
    let nn: Vec<i64> = vals.iter().flatten().copied().collect();
    let sum = if nn.is_empty() {
        None
    } else {
        Some(nn.iter().sum())
    };
    (
        vals.len() as i64,
        nn.len() as i64,
        sum,
        nn.iter().copied().min(),
        nn.iter().copied().max(),
    )
}

fn pair(reg: &mut Reg, oracle: &'static str, a: Pred, b: Pred) {
    let qa = reg.q(
        format!(
            "SELECT i.price AS k FROM app.Item i WHERE {} ORDER BY i.price",
            a.oql()
        ),
        true,
    );
    let qb = reg.q(
        format!(
            "SELECT i.price AS k FROM app.Item i WHERE {} ORDER BY i.price",
            b.oql()
        ),
        true,
    );
    let (qa2, qb2) = (qa.clone(), qb.clone());
    reg.add(oracle, &qa, vec![qa.clone(), qb.clone()], move |env| {
        for mode in env.modes() {
            let (ta, tb) = (env.t(mode, &qa2)?, env.t(mode, &qb2)?);
            same_rows(
                ta,
                tb,
                true,
                &format!("[{mode:?}] equivalent predicates differ"),
            )?;
        }
        Ok(())
    });
}

// ================================================================ predicate families

fn fam_pred(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    for _ in 0..n {
        let p = g.pred(3);
        let po = p.oql();
        let total = reg.q("SELECT COUNT(*) AS n FROM app.Item i", false);

        // ---- gt_count: COUNT(*) WHERE p against the spec
        let qc = format!("SELECT COUNT(*) AS n FROM app.Item i WHERE {po}");
        {
            let (m, p, q) = (mc.clone(), p.clone(), qc.clone());
            reg.add("gt_count", &qc, vec![qc.clone()], move |env| {
                for mode in env.modes() {
                    let want = mode_rows(&m, mode)
                        .into_iter()
                        .filter(|&r| p.eval(&m, r) == Some(true))
                        .count() as i64;
                    let got = one_i(env.t(mode, &q)?)?;
                    if got != Some(want) {
                        return fail(format!(
                            "[{mode:?}] engine counts {} rows, spec says {want}",
                            si(got)
                        ));
                    }
                }
                Ok(())
            });
        }

        // ---- gt_proj: projection of WHERE p (multiset)
        let qp = format!(
            "SELECT i.qty AS a, i.price AS b, toString(i.name) AS n FROM app.Item i WHERE {po}"
        );
        {
            let (m, p, q) = (mc.clone(), p.clone(), qp.clone());
            reg.add("gt_proj", &qp, vec![qp.clone()], move |env| {
                for mode in env.modes() {
                    let want: Vec<Vec<String>> = mode_rows(&m, mode)
                        .into_iter()
                        .filter(|&r| p.eval(&m, r) == Some(true))
                        .map(|r| row_cells(&m, r))
                        .collect();
                    expect_rows(
                        env.t(mode, &q)?,
                        &want,
                        false,
                        &format!("[{mode:?}] rows of WHERE p"),
                    )?;
                }
                Ok(())
            });
        }

        // ---- NoREC: WHERE p vs aggregation over CASE
        let qa = qc.clone();
        let qb = format!("SELECT SUM(CASE WHEN {po} THEN 1 ELSE 0 END) AS n FROM app.Item i");
        let qd = format!("SELECT COUNT(CASE WHEN {po} THEN 1 END) AS n FROM app.Item i");
        let qf = format!("SELECT COUNT(*) FILTER (WHERE {po}) AS n FROM app.Item i");
        for (name, other) in [
            ("norec_sum_case", qb),
            ("norec_count_case", qd),
            ("norec_filter", qf),
        ] {
            let (qa, qo) = (qa.clone(), other.clone());
            let oracle: &'static str = match name {
                "norec_sum_case" => "norec_sum_case",
                "norec_count_case" => "norec_count_case",
                _ => "norec_filter",
            };
            reg.add(
                oracle,
                &qa.clone(),
                vec![qa.clone(), qo.clone()],
                move |env| {
                    for mode in env.modes() {
                        let a = one_i(env.t(mode, &qa)?)?;
                        let b = one_i(env.t(mode, &qo)?)?;
                        if a != b {
                            return fail(format!(
                                "[{mode:?}] WHERE form {} vs rewritten form {}",
                                si(a),
                                si(b)
                            ));
                        }
                    }
                    Ok(())
                },
            );
        }

        // ---- ternary logic partition: p / NOT p / unknown == all
        let qn = format!("SELECT COUNT(*) AS n FROM app.Item i WHERE (NOT {po})");
        let qk = format!(
            "SELECT CASE WHEN {po} THEN 1 WHEN (NOT {po}) THEN 2 ELSE 3 END AS c, COUNT(*) AS n FROM app.Item i GROUP BY c"
        );
        {
            let (qa, qn2, qk2, t2) = (qc.clone(), qn.clone(), qk.clone(), total.clone());
            reg.add("tlp", &qa.clone(), vec![qa.clone(), qn.clone(), qk.clone(), total], move |env| {
                for mode in env.modes() {
                    let a = one_i(env.t(mode, &qa)?)?.unwrap_or(-1);
                    let nn = one_i(env.t(mode, &qn2)?)?.unwrap_or(-1);
                    let t = one_i(env.t(mode, &t2)?)?.unwrap_or(-1);
                    let k = env.t(mode, &qk2)?;
                    let mut by = BTreeMap::new();
                    for r in &k.rows {
                        by.insert(r[0].clone(), cell_i(&r[1])?.unwrap_or(-1));
                    }
                    let c = |s: &str| by.get(s).copied().unwrap_or(0);
                    if a + nn + c("3") != t {
                        return fail(format!(
                            "[{mode:?}] p={a} NOT p={nn} unknown={} total={t} (CASE partition {by:?})",
                            c("3")
                        ));
                    }
                    if c("1") != a || c("2") != nn {
                        return fail(format!(
                            "[{mode:?}] CASE partition {by:?} disagrees with WHERE p={a} / WHERE NOT p={nn}"
                        ));
                    }
                }
                Ok(())
            });
        }

        // ---- monotonicity with a second predicate
        let q2 = g.pred(2);
        let (po2, pand, por) = (
            q2.oql(),
            p.clone().and(q2.clone()).oql(),
            p.clone().or(q2.clone()).oql(),
        );
        let c = |w: &str| format!("SELECT COUNT(*) AS n FROM app.Item i WHERE {w}");
        let (m_p, m_q, m_and, m_or) = (c(&po), c(&po2), c(&pand), c(&por));
        {
            let qs = vec![m_p.clone(), m_q.clone(), m_and.clone(), m_or.clone()];
            reg.add("mono", &m_and.clone(), qs, move |env| {
                for mode in env.modes() {
                    let (cp, cq) = (one_i(env.t(mode, &m_p)?)?.unwrap_or(0), one_i(env.t(mode, &m_q)?)?.unwrap_or(0));
                    let (ca, co) = (one_i(env.t(mode, &m_and)?)?.unwrap_or(0), one_i(env.t(mode, &m_or)?)?.unwrap_or(0));
                    if !(ca <= cp && ca <= cq && cp <= co && cq <= co) {
                        return fail(format!("[{mode:?}] counts p={cp} q={cq} AND={ca} OR={co} violate AND <= each <= OR"));
                    }
                    if ca + co != cp + cq {
                        return fail(format!("[{mode:?}] inclusion-exclusion: {ca}+{co} != {cp}+{cq}"));
                    }
                }
                Ok(())
            });
        }

        // ---- predicate algebra (3-valued logic) on row sets
        let r = g.pred(1);
        pair(
            reg,
            "predalg_demorgan",
            p.clone().and(q2.clone()).not(),
            p.clone().not().or(q2.clone().not()),
        );
        pair(
            reg,
            "predalg_demorgan",
            p.clone().or(q2.clone()).not(),
            p.clone().not().and(q2.clone().not()),
        );
        pair(reg, "predalg_double_neg", p.clone().not().not(), p.clone());
        pair(
            reg,
            "predalg_commute",
            p.clone().and(q2.clone()),
            q2.clone().and(p.clone()),
        );
        pair(
            reg,
            "predalg_commute",
            p.clone().or(q2.clone()),
            q2.clone().or(p.clone()),
        );
        pair(
            reg,
            "predalg_distrib",
            p.clone().and(q2.clone().or(r.clone())),
            p.clone().and(q2.clone()).or(p.clone().and(r.clone())),
        );
        pair(
            reg,
            "predalg_absorb",
            p.clone().or(p.clone().and(q2.clone())),
            p.clone(),
        );
        let always = Pred::Cmp(Op::Eq, IntE::Col(0, IF::Qty), IntE::Col(0, IF::Qty));
        let never = Pred::Cmp(Op::Ne, IntE::Col(0, IF::Qty), IntE::Col(0, IF::Qty));
        pair(reg, "predalg_identity", p.clone().and(always), p.clone());
        pair(reg, "predalg_identity", p.clone().or(never), p.clone());
    }
}

fn fam_pred_forms(reg: &mut Reg, g: &mut Gen, n: usize) {
    for _ in 0..n {
        let e = g.int_e(1);
        let vals: Vec<i64> = (0..2 + g.r.below(2)).map(|_| g.small_lit()).collect();
        let eq_chain = vals
            .iter()
            .map(|v| Pred::Cmp(Op::Eq, e.clone(), IntE::Lit(*v)))
            .reduce(|a, b| a.or(b))
            .unwrap();
        let ne_chain = vals
            .iter()
            .map(|v| Pred::Cmp(Op::Ne, e.clone(), IntE::Lit(*v)))
            .reduce(|a, b| a.and(b))
            .unwrap();
        pair(
            reg,
            "predalg_in",
            Pred::In(e.clone(), vals.clone(), false),
            eq_chain.clone(),
        );
        pair(
            reg,
            "predalg_in",
            Pred::In(e.clone(), vals.clone(), true),
            ne_chain,
        );
        pair(
            reg,
            "predalg_in",
            Pred::In(e.clone(), vals.clone(), true),
            eq_chain.not(),
        );
        let (a, b) = (g.small_lit(), g.small_lit());
        let (lo, hi) = (a.min(b), a.max(b));
        let between = Pred::And(
            Box::new(Pred::Cmp(Op::Ge, e.clone(), IntE::Lit(lo))),
            Box::new(Pred::Cmp(Op::Le, e.clone(), IntE::Lit(hi))),
        );
        pair(
            reg,
            "predalg_between",
            Pred::Between(e.clone(), lo, hi, false),
            between.clone(),
        );
        pair(
            reg,
            "predalg_between",
            Pred::Between(e.clone(), lo, hi, true),
            Pred::Or(
                Box::new(Pred::Cmp(Op::Lt, e.clone(), IntE::Lit(lo))),
                Box::new(Pred::Cmp(Op::Gt, e.clone(), IntE::Lit(hi))),
            ),
        );
        pair(
            reg,
            "predalg_between",
            Pred::Between(e.clone(), lo, hi, true),
            between.not(),
        );
        // IS NULL / IS NOT NULL duality, LIKE / NOT LIKE
        let o = if g.r.chance(50) {
            Operand::Int(e.clone())
        } else {
            Operand::Str(g.str_e(1))
        };
        pair(
            reg,
            "predalg_isnull",
            Pred::IsNull(o.clone(), false),
            Pred::IsNull(o.clone(), true).not(),
        );
        let s = g.str_e(1);
        let pats = ["a%", "%a", "_eta", "%e%", "al_ha", "%"];
        let pat = pats[g.r.below(pats.len())].to_string();
        pair(
            reg,
            "predalg_like",
            Pred::Like(s.clone(), pat.clone(), true),
            Pred::Like(s.clone(), pat.clone(), false).not(),
        );
        pair(
            reg,
            "predalg_like",
            Pred::StrEq(s.clone(), "alpha".into(), true),
            Pred::StrEq(s, "alpha".into(), false).not(),
        );
    }
}

// ================================================================ expression ground truth

fn fam_expr(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    for _ in 0..n {
        g.case_ok = true;
        let e = g.int_e(2);
        g.case_ok = false;
        let eo = e.oql();
        let p = g.pred(2);
        let po = p.oql();

        // projection of an expression
        let q = reg.q(
            format!("SELECT i.price AS k, {eo} AS v FROM app.Item i ORDER BY i.price"),
            true,
        );
        {
            let (m, e, q2) = (mc.clone(), e.clone(), q.clone());
            reg.add("gt_expr", &q, vec![q.clone()], move |env| {
                for mode in env.modes() {
                    let mut rows: Vec<usize> = mode_rows(&m, mode);
                    rows.sort_by_key(|&r| m.items[r].price);
                    let want: Vec<Vec<String>> = rows
                        .iter()
                        .map(|&r| vec![m.items[r].price.to_string(), si(e.eval(&m, r))])
                        .collect();
                    expect_rows(
                        env.t(mode, &q2)?,
                        &want,
                        true,
                        &format!("[{mode:?}] expression values"),
                    )?;
                }
                Ok(())
            });
        }

        // aggregates over the expression
        let qa = format!(
            "SELECT COUNT(*) AS c, COUNT({eo}) AS ce, SUM({eo}) AS s, MIN({eo}) AS mn, MAX({eo}) AS mx FROM app.Item i WHERE {po}"
        );
        {
            let (m, e, p, q2) = (mc.clone(), e.clone(), p.clone(), qa.clone());
            reg.add("gt_agg", &qa, vec![qa.clone()], move |env| {
                for mode in env.modes() {
                    let vals: Vec<Option<i64>> = mode_rows(&m, mode)
                        .into_iter()
                        .filter(|&r| p.eval(&m, r) == Some(true))
                        .map(|r| e.eval(&m, r))
                        .collect();
                    let (c, ce, s, mn, mx) = aggs(&vals);
                    let want = vec![vec![c.to_string(), ce.to_string(), si(s), si(mn), si(mx)]];
                    expect_rows(
                        env.t(mode, &q2)?,
                        &want,
                        true,
                        &format!("[{mode:?}] COUNT/COUNT(e)/SUM/MIN/MAX"),
                    )?;
                }
                Ok(())
            });
        }

        // FILTER aggregates + COUNT(DISTINCT)
        let p2 = g.pred(1);
        let qf = format!(
            "SELECT COUNT(*) FILTER (WHERE {po}) AS a, SUM({eo}) FILTER (WHERE {}) AS b, COUNT(DISTINCT {eo}) AS d, MAX({eo}) FILTER (WHERE {po}) AS m FROM app.Item i",
            p2.oql()
        );
        {
            let (m, e, p, p2, q2) = (mc.clone(), e.clone(), p.clone(), p2.clone(), qf.clone());
            reg.add("gt_filter_agg", &qf, vec![qf.clone()], move |env| {
                for mode in env.modes() {
                    let rows = mode_rows(&m, mode);
                    let a = rows
                        .iter()
                        .filter(|&&r| p.eval(&m, r) == Some(true))
                        .count();
                    let bv: Vec<Option<i64>> = rows
                        .iter()
                        .filter(|&&r| p2.eval(&m, r) == Some(true))
                        .map(|&r| e.eval(&m, r))
                        .collect();
                    let d: BTreeSet<i64> = rows.iter().filter_map(|&r| e.eval(&m, r)).collect();
                    let mv: Vec<Option<i64>> = rows
                        .iter()
                        .filter(|&&r| p.eval(&m, r) == Some(true))
                        .map(|&r| e.eval(&m, r))
                        .collect();
                    let want = vec![vec![
                        a.to_string(),
                        si(aggs(&bv).2),
                        d.len().to_string(),
                        si(aggs(&mv).4),
                    ]];
                    expect_rows(
                        env.t(mode, &q2)?,
                        &want,
                        true,
                        &format!("[{mode:?}] FILTER aggregates"),
                    )?;
                }
                Ok(())
            });
        }

        // DISTINCT of the expression
        let qd = format!("SELECT DISTINCT {eo} AS v FROM app.Item i WHERE {po}");
        {
            let (m, e, p, q2) = (mc.clone(), e.clone(), p.clone(), qd.clone());
            reg.add("gt_distinct", &qd, vec![qd.clone()], move |env| {
                for mode in env.modes() {
                    let set: BTreeSet<Option<i64>> = mode_rows(&m, mode)
                        .into_iter()
                        .filter(|&r| p.eval(&m, r) == Some(true))
                        .map(|r| e.eval(&m, r))
                        .collect();
                    let want: Vec<Vec<String>> = set.into_iter().map(|v| vec![si(v)]).collect();
                    expect_rows(
                        env.t(mode, &q2)?,
                        &want,
                        false,
                        &format!("[{mode:?}] DISTINCT values"),
                    )?;
                }
                Ok(())
            });
        }

        // ORDER BY expression (+ alias), LIMIT / OFFSET against the spec, NULL placement tolerant
        let desc = g.r.chance(50);
        let (lim, off) = (1 + g.r.below(6), g.r.below(4));
        let d = if desc { " DESC" } else { "" };
        let qo = reg.q(
            format!(
                "SELECT i.price AS k, {eo} AS v FROM app.Item i WHERE {po} ORDER BY v{d}, k LIMIT {lim} OFFSET {off}"
            ),
            true,
        );
        {
            let (m, e, p, q2) = (mc.clone(), e.clone(), p.clone(), qo.clone());
            reg.add("gt_order_limit", &qo, vec![qo.clone()], move |env| {
                for mode in env.modes() {
                    let base: Vec<(i64, Option<i64>)> = mode_rows(&m, mode)
                        .into_iter()
                        .filter(|&r| p.eval(&m, r) == Some(true))
                        .map(|r| (m.items[r].price, e.eval(&m, r)))
                        .collect();
                    let t = env.t(mode, &q2)?;
                    let mut ok = false;
                    for nulls_small in [true, false] {
                        let mut v = base.clone();
                        v.sort_by(|a, b| {
                            let key = |x: &Option<i64>| match (x, nulls_small) {
                                (None, true) => i64::MIN,
                                (None, false) => i64::MAX,
                                (Some(v), _) => *v,
                            };
                            // a null and the extreme real value never tie in the spec data
                            let o = key(&a.1).cmp(&key(&b.1));
                            let o = if desc { o.reverse() } else { o };
                            o.then(a.0.cmp(&b.0))
                        });
                        let want: Vec<Vec<String>> = v
                            .into_iter()
                            .skip(off)
                            .take(lim)
                            .map(|(k, x)| vec![k.to_string(), si(x)])
                            .collect();
                        if rows_eq(&t.rows, &want, true) {
                            ok = true;
                            break;
                        }
                    }
                    if !ok {
                        return fail(format!(
                            "[{mode:?}] ORDER BY/LIMIT/OFFSET result {} matches neither NULLs-first nor NULLs-last spec ordering",
                            show_table(t)
                        ));
                    }
                }
                Ok(())
            });
        }
    }
}

// ================================================================ GROUP BY / HAVING / aggregate decomposition

fn fam_group(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    for _ in 0..n {
        let key = g.int_e(1);
        let e = g.int_e(1);
        let p = g.pred(2);
        let (ko, eo, po) = (key.oql(), e.oql(), p.oql());
        let having = g.r.below(4);
        let thr = g.small_lit();
        let having_sql = match having {
            0 => String::new(),
            1 => " HAVING COUNT(*) > 1".to_string(),
            2 => format!(" HAVING SUM({eo}) >= {}", lit_i(thr)),
            _ => format!(" HAVING MIN({eo}) < {} AND COUNT(*) >= 1", lit_i(thr)),
        };
        let q = format!(
            "SELECT {ko} AS k, COUNT(*) AS c, SUM({eo}) AS s, MIN({eo}) AS mn, MAX({eo}) AS mx FROM app.Item i WHERE {po} GROUP BY {ko}{having_sql}"
        );
        {
            let (m, key, e, p, q2) = (mc.clone(), key.clone(), e.clone(), p.clone(), q.clone());
            reg.add("gt_group", &q, vec![q.clone()], move |env| {
                for mode in env.modes() {
                    let mut groups: BTreeMap<Option<i64>, Vec<Option<i64>>> = BTreeMap::new();
                    for r in mode_rows(&m, mode) {
                        if p.eval(&m, r) == Some(true) {
                            groups
                                .entry(key.eval(&m, r))
                                .or_default()
                                .push(e.eval(&m, r));
                        }
                    }
                    let mut want = Vec::new();
                    for (k, vals) in groups {
                        let (c, _ce, s, mn, mx) = aggs(&vals);
                        let keep = match having {
                            0 => true,
                            1 => c > 1,
                            2 => s.map(|s| s >= thr).unwrap_or(false),
                            _ => mn.map(|v| v < thr).unwrap_or(false) && c >= 1,
                        };
                        if keep {
                            want.push(vec![si(k), c.to_string(), si(s), si(mn), si(mx)]);
                        }
                    }
                    expect_rows(
                        env.t(mode, &q2)?,
                        &want,
                        false,
                        &format!("[{mode:?}] GROUP BY groups"),
                    )?;
                }
                Ok(())
            });
        }
        // GROUP BY alias == GROUP BY expression
        let qa = format!(
            "SELECT {ko} AS k, COUNT(*) AS c, SUM({eo}) AS s FROM app.Item i WHERE {po} GROUP BY {ko}"
        );
        let qb = format!(
            "SELECT {ko} AS k, COUNT(*) AS c, SUM({eo}) AS s FROM app.Item i WHERE {po} GROUP BY k"
        );
        {
            let (a2, b2) = (qa.clone(), qb.clone());
            reg.add("group_alias", &qa, vec![qa.clone(), qb], move |env| {
                for mode in env.modes() {
                    same_rows(
                        env.t(mode, &a2)?,
                        env.t(mode, &b2.clone())?,
                        false,
                        &format!("[{mode:?}] GROUP BY expr vs alias"),
                    )?;
                }
                Ok(())
            });
        }
        // DISTINCT == GROUP BY all selected columns (two columns)
        let e2 = g.int_e(1);
        let qd = format!(
            "SELECT DISTINCT {eo} AS a, {} AS b FROM app.Item i WHERE {po}",
            e2.oql()
        );
        let qg = format!(
            "SELECT {eo} AS a, {} AS b FROM app.Item i WHERE {po} GROUP BY {eo}, {}",
            e2.oql(),
            e2.oql()
        );
        {
            let (d2, g2) = (qd.clone(), qg.clone());
            reg.add("distinct_groupby", &qd, vec![qd.clone(), qg], move |env| {
                for mode in env.modes() {
                    same_rows(
                        env.t(mode, &d2)?,
                        env.t(mode, &g2)?,
                        false,
                        &format!("[{mode:?}] DISTINCT vs GROUP BY"),
                    )?;
                }
                Ok(())
            });
        }

        // aggregate decomposition
        let qt = reg.q(
            format!("SELECT COUNT(*) AS c, COUNT({eo}) AS ce, SUM({eo}) AS s, MIN({eo}) AS mn, MAX({eo}) AS mx, AVG({eo}) AS av, COUNT(DISTINCT {eo}) AS cd FROM app.Item i"),
            false,
        );
        let qg2 = format!(
            "SELECT {ko} AS k, COUNT(*) AS c, COUNT({eo}) AS ce, SUM({eo}) AS s FROM app.Item i GROUP BY {ko}"
        );
        let qdv = format!("SELECT DISTINCT {eo} AS v FROM app.Item i WHERE {eo} IS NOT NULL");
        let qnull = format!("SELECT COUNT(*) AS n FROM app.Item i WHERE {eo} IS NULL");
        let qmin = reg.q(
            format!(
                "SELECT {eo} AS v FROM app.Item i WHERE {eo} IS NOT NULL ORDER BY v ASC LIMIT 1"
            ),
            true,
        );
        let qmax = reg.q(
            format!(
                "SELECT {eo} AS v FROM app.Item i WHERE {eo} IS NOT NULL ORDER BY v DESC LIMIT 1"
            ),
            true,
        );
        {
            let (t, g2) = (qt.clone(), qg2.clone());
            reg.add("agg_sum_of_groups", &qt, vec![qt.clone(), qg2.clone()], move |env| {
                for mode in env.modes() {
                    let tt = env.t(mode, &t)?;
                    let gg = env.t(mode, &g2)?;
                    if tt.rows.len() != 1 {
                        return fail(format!("total row count {}", tt.rows.len()));
                    }
                    let (c, ce) = (cell_i(&tt.rows[0][0])?, cell_i(&tt.rows[0][1])?);
                    let tot_s = cell_i(&tt.rows[0][2])?;
                    let sc: i64 = col_i(gg, 1)?.iter().flatten().sum();
                    let sce: i64 = col_i(gg, 2)?.iter().flatten().sum();
                    let ss = col_i(gg, 3)?;
                    let ss_sum: Option<i64> = if ss.iter().all(|x| x.is_none()) {
                        None
                    } else {
                        Some(ss.iter().flatten().sum())
                    };
                    if Some(sc) != c || Some(sce) != ce || ss_sum != tot_s {
                        return fail(format!(
                            "[{mode:?}] totals c={} ce={} sum={} vs sums of groups c={sc} ce={sce} sum={}",
                            si(c), si(ce), si(tot_s), si(ss_sum)
                        ));
                    }
                }
                Ok(())
            });
        }
        {
            let t = qt.clone();
            reg.add("agg_avg", &qt.clone(), vec![qt.clone()], move |env| {
                for mode in env.modes() {
                    let r = &env.t(mode, &t)?.rows[0];
                    let (ce, s) = (cell_i(&r[1])?, cell_i(&r[2])?);
                    match (ce, s) {
                        (Some(ce), Some(s)) if ce > 0 => {
                            let want = s as f64 / ce as f64;
                            let got: f64 = r[5].parse().map_err(|_| {
                                Stop::Fail(format!("AVG cell `{}` not numeric", r[5]))
                            })?;
                            if (got - want).abs() > 1e-9 * want.abs().max(1.0) {
                                return fail(format!(
                                    "[{mode:?}] AVG {got} != SUM/COUNT {s}/{ce} = {want}"
                                ));
                            }
                        }
                        _ => {
                            if r[5] != "null" {
                                return fail(format!(
                                    "[{mode:?}] AVG over no non-null values is {} (expected null)",
                                    r[5]
                                ));
                            }
                        }
                    }
                }
                Ok(())
            });
        }
        {
            let (t, nq) = (qt.clone(), qnull.clone());
            reg.add("agg_count_vs_null", &qt.clone(), vec![qt.clone(), qnull.clone()], move |env| {
                for mode in env.modes() {
                    let r = &env.t(mode, &t)?.rows[0];
                    let (c, ce) = (cell_i(&r[0])?, cell_i(&r[1])?);
                    let nn = one_i(env.t(mode, &nq)?)?;
                    if let (Some(c), Some(ce), Some(nn)) = (c, ce, nn) {
                        if ce != c - nn {
                            return fail(format!("[{mode:?}] COUNT(e)={ce} but COUNT(*)={c} minus rows with e IS NULL={nn}"));
                        }
                    }
                }
                Ok(())
            });
        }
        {
            let (t, mn, mx) = (qt.clone(), qmin.clone(), qmax.clone());
            reg.add("agg_minmax_order", &qt.clone(), vec![qt.clone(), qmin.clone(), qmax.clone()], move |env| {
                for mode in env.modes() {
                    let r = &env.t(mode, &t)?.rows[0];
                    let first = |q: &str| -> Result<Option<i64>, Stop> {
                        let t = env.t(mode, q)?;
                        match t.rows.first() {
                            Some(row) => cell_i(&row[0]),
                            None => Ok(None),
                        }
                    };
                    let (a, b) = (first(&mn)?, first(&mx)?);
                    if cell_i(&r[3])? != a || cell_i(&r[4])? != b {
                        return fail(format!(
                            "[{mode:?}] MIN/MAX = {}/{} but ORDER BY ASC/DESC LIMIT 1 give {}/{}",
                            r[3], r[4], si(a), si(b)
                        ));
                    }
                }
                Ok(())
            });
        }
        {
            let (t, dv) = (qt.clone(), qdv.clone());
            reg.add("agg_count_distinct", &qt.clone(), vec![qt.clone(), qdv.clone()], move |env| {
                for mode in env.modes() {
                    let r = &env.t(mode, &t)?.rows[0];
                    let cd = cell_i(&r[6])?;
                    let n = env.t(mode, &dv)?.rows.len() as i64;
                    if cd != Some(n) {
                        return fail(format!("[{mode:?}] COUNT(DISTINCT e)={} but SELECT DISTINCT e returns {n} non-null rows", si(cd)));
                    }
                }
                Ok(())
            });
        }
    }
}

fn lit_i(v: i64) -> String {
    if v < 0 {
        format!("(0 - {})", -v)
    } else {
        v.to_string()
    }
}

// ================================================================ pagination / ordering

const COLS: &str = "i.qty AS a, i.price AS k, toString(i.name) AS n, i.next.qty AS nq";

fn order_sql(parts: &[(&str, bool)], flip: bool) -> String {
    let v: Vec<String> = parts
        .iter()
        .map(|(e, d)| format!("{e}{}", if *d != flip { " DESC" } else { "" }))
        .collect();
    format!("ORDER BY {}", v.join(", "))
}

fn fam_pagination(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    let variants: Vec<Vec<(&str, bool)>> = vec![
        vec![("i.price", false)],
        vec![("k", true)],
        vec![("i.qty", false), ("i.price", false)],
        vec![("a", true), ("k", false)],
        vec![("(i.qty * 2)", true), ("i.price", true)],
        vec![("i.next.qty", false), ("i.price", false)],
        vec![("toString(i.name)", false), ("i.price", false)],
        vec![("n", false), ("k", true)],
    ];
    let total_items = mc.items.len();
    for t in 0..n {
        let ord = &variants[t % variants.len()];
        let wh = if g.r.chance(50) {
            format!(" WHERE {}", g.pred(2).oql())
        } else {
            String::new()
        };
        let size = 2 + g.r.below(3);
        let full = reg.q(
            format!(
                "SELECT {COLS} FROM app.Item i{wh} {}",
                order_sql(ord, false)
            ),
            true,
        );
        let rev = reg.q(
            format!("SELECT {COLS} FROM app.Item i{wh} {}", order_sql(ord, true)),
            true,
        );
        let mut pages = Vec::new();
        let mut off = 0;
        while off < total_items + size {
            pages.push(reg.q(
                format!(
                    "SELECT {COLS} FROM app.Item i{wh} {} LIMIT {size} OFFSET {off}",
                    order_sql(ord, false)
                ),
                true,
            ));
            off += size;
        }
        let l1 = reg.q(
            format!(
                "SELECT {COLS} FROM app.Item i{wh} {} LIMIT {size}",
                order_sql(ord, false)
            ),
            true,
        );
        let l2 = reg.q(
            format!(
                "SELECT {COLS} FROM app.Item i{wh} {} LIMIT {}",
                order_sql(ord, false),
                size + 1
            ),
            true,
        );
        let mut all = vec![full.clone(), rev.clone(), l1.clone(), l2.clone()];
        all.extend(pages.clone());
        let (f2, p2) = (full.clone(), pages.clone());
        reg.add("page_concat", &full.clone(), all.clone(), move |env| {
            for mode in env.modes() {
                let f = env.t(mode, &f2)?;
                let mut got: Vec<Vec<String>> = Vec::new();
                for q in &p2 {
                    got.extend(env.t(mode, q)?.rows.clone());
                }
                if !rows_eq(&got, &f.rows, true) {
                    return fail(format!(
                        "[{mode:?}] concatenated LIMIT/OFFSET pages {} != full result {}",
                        show_rows(&got),
                        show_table(f)
                    ));
                }
            }
            Ok(())
        });
        let (f3, r3) = (full.clone(), rev.clone());
        reg.add(
            "order_reverse",
            &full.clone(),
            vec![full.clone(), rev.clone()],
            move |env| {
                for mode in env.modes() {
                    let f = env.t(mode, &f3)?;
                    let r = env.t(mode, &r3)?;
                    let mut fr = f.rows.clone();
                    fr.reverse();
                    if !rows_eq(&fr, &r.rows, true) {
                        return fail(format!(
                            "[{mode:?}] reversed ORDER BY {} is not the reverse of {}",
                            show_table(r),
                            show_table(f)
                        ));
                    }
                }
                Ok(())
            },
        );
        let (f4, a4, b4) = (full.clone(), l1.clone(), l2.clone());
        reg.add("limit_prefix", &full.clone(), vec![full.clone(), l1, l2], move |env| {
            for mode in env.modes() {
                let f = env.t(mode, &f4)?;
                let a = env.t(mode, &a4)?;
                let b = env.t(mode, &b4)?;
                let pre = |x: &Table, y: &Table| {
                    x.rows.len() <= y.rows.len() && rows_eq(&x.rows, &y.rows[..x.rows.len()], true)
                };
                if !(pre(a, b) && pre(b, f)) {
                    return fail(format!(
                        "[{mode:?}] LIMIT n / n+1 are not prefixes of the full result: {} | {} | {}",
                        show_table(a),
                        show_table(b),
                        show_table(f)
                    ));
                }
            }
            Ok(())
        });
    }
}

// ================================================================ set algebra

fn fam_sets(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    let cols = "i.qty AS a, toString(i.name) AS n";
    for _ in 0..n {
        let (p, q) = (g.pred(2), g.pred(2));
        let sel = |w: &Pred| format!("SELECT {cols} FROM app.Item i WHERE {}", w.oql());
        let (a, b) = (sel(&p), sel(&q));
        let u = reg.q(format!("{a} UNION {b}"), false);
        let ua = reg.q(format!("{a} UNION ALL {b}"), false);
        let ix = reg.q(format!("{a} INTERSECT {b}"), false);
        let ex = reg.q(format!("{a} EXCEPT {b}"), false);
        let u2 = reg.q(format!("{b} UNION {a}"), false);
        let ix2 = reg.q(format!("{b} INTERSECT {a}"), false);
        let da = reg.q(
            format!("SELECT DISTINCT {cols} FROM app.Item i WHERE {}", p.oql()),
            false,
        );
        let qa = reg.q(a.clone(), false);

        // ground truth for each set operation
        {
            let (m, p2, q2) = (mc.clone(), p.clone(), q.clone());
            let (u, ua, ix, ex) = (u.clone(), ua.clone(), ix.clone(), ex.clone());
            reg.add(
                "gt_setops",
                &u.clone(),
                vec![u.clone(), ua.clone(), ix.clone(), ex.clone()],
                move |env| {
                    for mode in env.modes() {
                        let rows = |pr: &Pred| -> Vec<Vec<String>> {
                            mode_rows(&m, mode)
                                .into_iter()
                                .filter(|&r| pr.eval(&m, r) == Some(true))
                                .map(|r| vec![m.items[r].qty.to_string(), show_s(&m.items[r].name)])
                                .collect()
                        };
                        let (ra, rb) = (rows(&p2), rows(&q2));
                        let (sa, sb) = (set_of(&ra), set_of(&rb));
                        let uni: Vec<Vec<String>> = sa.union(&sb).cloned().collect();
                        let mut all = ra.clone();
                        all.extend(rb.clone());
                        let int: Vec<Vec<String>> = sa.intersection(&sb).cloned().collect();
                        let dif: Vec<Vec<String>> = sa.difference(&sb).cloned().collect();
                        expect_rows(env.t(mode, &u)?, &uni, false, &format!("[{mode:?}] UNION"))?;
                        expect_rows(
                            env.t(mode, &ua)?,
                            &all,
                            false,
                            &format!("[{mode:?}] UNION ALL"),
                        )?;
                        expect_rows(
                            env.t(mode, &ix)?,
                            &int,
                            false,
                            &format!("[{mode:?}] INTERSECT"),
                        )?;
                        expect_rows(
                            env.t(mode, &ex)?,
                            &dif,
                            false,
                            &format!("[{mode:?}] EXCEPT"),
                        )?;
                    }
                    Ok(())
                },
            );
        }
        // UNION == DISTINCT(UNION ALL); no duplicate rows in UNION
        {
            let (u3, ua3) = (u.clone(), ua.clone());
            reg.add(
                "set_union",
                &u.clone(),
                vec![u.clone(), ua.clone()],
                move |env| {
                    for mode in env.modes() {
                        let (tu, tua) = (env.t(mode, &u3)?, env.t(mode, &ua3)?);
                        if set_of(&tu.rows) != set_of(&tua.rows)
                            || set_of(&tu.rows).len() != tu.rows.len()
                        {
                            return fail(format!(
                                "[{mode:?}] UNION {} vs DISTINCT of UNION ALL {}",
                                show_table(tu),
                                show_table(tua)
                            ));
                        }
                    }
                    Ok(())
                },
            );
        }
        // (A EXCEPT B) + (A INTERSECT B) == DISTINCT A, disjoint
        {
            let (ix3, ex3, da3) = (ix.clone(), ex.clone(), da.clone());
            reg.add(
                "set_partition",
                &ix.clone(),
                vec![ix.clone(), ex.clone(), da.clone()],
                move |env| {
                    for mode in env.modes() {
                        let (ti, te, td) =
                            (env.t(mode, &ix3)?, env.t(mode, &ex3)?, env.t(mode, &da3)?);
                        let mut both = ti.rows.clone();
                        both.extend(te.rows.clone());
                        if !rows_eq(&both, &td.rows, false) {
                            return fail(format!(
                                "[{mode:?}] EXCEPT {} + INTERSECT {} != DISTINCT A {}",
                                show_table(te),
                                show_table(ti),
                                show_table(td)
                            ));
                        }
                    }
                    Ok(())
                },
            );
        }
        // commutativity (as sets)
        {
            let (u4, u24, ix4, ix24) = (u.clone(), u2.clone(), ix.clone(), ix2.clone());
            reg.add(
                "set_commute",
                &u.clone(),
                vec![u.clone(), u2, ix.clone(), ix2],
                move |env| {
                    for mode in env.modes() {
                        same_rows(
                            env.t(mode, &u4)?,
                            env.t(mode, &u24)?,
                            false,
                            &format!("[{mode:?}] A UNION B vs B UNION A"),
                        )?;
                        same_rows(
                            env.t(mode, &ix4)?,
                            env.t(mode, &ix24)?,
                            false,
                            &format!("[{mode:?}] A INTERSECT B vs B INTERSECT A"),
                        )?;
                    }
                    Ok(())
                },
            );
        }
        // plain query result vs DISTINCT: DISTINCT is the set of plain rows
        {
            let (qa3, da4) = (qa.clone(), da.clone());
            reg.add(
                "distinct_is_set",
                &qa.clone(),
                vec![qa.clone(), da.clone()],
                move |env| {
                    for mode in env.modes() {
                        let (ta, td) = (env.t(mode, &qa3)?, env.t(mode, &da4)?);
                        if set_of(&ta.rows) != set_of(&td.rows)
                            || set_of(&td.rows).len() != td.rows.len()
                        {
                            return fail(format!(
                                "[{mode:?}] DISTINCT {} vs set of rows {}",
                                show_table(td),
                                show_table(ta)
                            ));
                        }
                    }
                    Ok(())
                },
            );
        }
        // three branches; parenthesised branches with ORDER BY / LIMIT
        let r3 = g.pred(1);
        let c3 = reg.q(format!("{a} UNION ALL {b} UNION ALL {}", sel(&r3)), false);
        {
            let (m, p2, q2, r2, qq) = (mc.clone(), p.clone(), q.clone(), r3.clone(), c3.clone());
            reg.add("gt_union3", &c3.clone(), vec![c3.clone()], move |env| {
                for mode in env.modes() {
                    let mut want = Vec::new();
                    for pr in [&p2, &q2, &r2] {
                        for r in mode_rows(&m, mode) {
                            if pr.eval(&m, r) == Some(true) {
                                want.push(vec![
                                    m.items[r].qty.to_string(),
                                    show_s(&m.items[r].name),
                                ]);
                            }
                        }
                    }
                    expect_rows(
                        env.t(mode, &qq)?,
                        &want,
                        false,
                        &format!("[{mode:?}] three-branch UNION ALL"),
                    )?;
                }
                Ok(())
            });
        }
        let lim = 1 + g.r.below(3);
        let pl = reg.q(
            format!(
                "(SELECT i.price AS k, i.qty AS a FROM app.Item i WHERE {} ORDER BY k LIMIT {lim}) UNION ALL (SELECT i.price AS k, i.qty AS a FROM app.Item i WHERE {} ORDER BY k DESC LIMIT {lim})",
                p.oql(),
                q.oql()
            ),
            false,
        );
        {
            let (m, p2, q2, qq) = (mc.clone(), p.clone(), q.clone(), pl.clone());
            reg.add(
                "gt_union_limit",
                &pl.clone(),
                vec![pl.clone()],
                move |env| {
                    for mode in env.modes() {
                        let pick = |pr: &Pred, desc: bool| -> Vec<Vec<String>> {
                            let mut v: Vec<usize> = mode_rows(&m, mode)
                                .into_iter()
                                .filter(|&r| pr.eval(&m, r) == Some(true))
                                .collect();
                            v.sort_by_key(|&r| m.items[r].price);
                            if desc {
                                v.reverse();
                            }
                            v.into_iter()
                                .take(lim)
                                .map(|r| {
                                    vec![m.items[r].price.to_string(), m.items[r].qty.to_string()]
                                })
                                .collect()
                        };
                        let mut want = pick(&p2, false);
                        want.extend(pick(&q2, true));
                        expect_rows(
                            env.t(mode, &qq)?,
                            &want,
                            false,
                            &format!(
                                "[{mode:?}] (A ORDER BY LIMIT) UNION ALL (B ORDER BY DESC LIMIT)"
                            ),
                        )?;
                    }
                    Ok(())
                },
            );
        }
    }
}

// ================================================================ windows

fn fam_windows(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    let okeys = [
        IntE::Col(0, IF::Qty),
        IntE::Col(0, IF::Price),
        IntE::Bin('*', Box::new(IntE::Col(0, IF::Qty)), Box::new(IntE::Lit(2))),
        IntE::Bin(
            '-',
            Box::new(IntE::Col(0, IF::Qty)),
            Box::new(IntE::Col(0, IF::Price)),
        ),
    ];
    let pkeys = [
        None,
        Some(IntE::Col(0, IF::Qty)),
        Some(IntE::Col(1, IF::Qty)),
        Some(IntE::Bin(
            '+',
            Box::new(IntE::Col(0, IF::Qty)),
            Box::new(IntE::Lit(1)),
        )),
    ];
    for t in 0..n {
        let ok = okeys[g.r.below(okeys.len())].clone();
        let pk = pkeys[t % pkeys.len()].clone();
        let where_p = if g.r.chance(40) {
            Some(g.pred(1))
        } else {
            None
        };
        let (oo, desc) = (ok.oql(), g.r.chance(40));
        let d = if desc { " DESC" } else { "" };
        let part = match &pk {
            Some(k) => format!("PARTITION BY {} ", k.oql()),
            None => String::new(),
        };
        let wh = match &where_p {
            Some(p) => format!(" WHERE {}", p.oql()),
            None => String::new(),
        };
        let q = reg.q(
            format!(
                "SELECT i.price AS k, ROW_NUMBER() OVER ({part}ORDER BY {oo}{d}, i.price) AS rn, RANK() OVER ({part}ORDER BY {oo}{d}) AS rk, DENSE_RANK() OVER ({part}ORDER BY {oo}{d}) AS dr, LAG(i.qty) OVER ({part}ORDER BY {oo}{d}, i.price) AS lg, LEAD(i.qty) OVER ({part}ORDER BY {oo}{d}, i.price) AS ld FROM app.Item i{wh} ORDER BY i.price"
            ),
            true,
        );
        {
            let (m, pk, ok, wp, qq) = (
                mc.clone(),
                pk.clone(),
                ok.clone(),
                where_p.clone(),
                q.clone(),
            );
            reg.add("gt_window", &q, vec![q.clone()], move |env| {
                for mode in env.modes() {
                    let mut groups: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
                    for r in mode_rows(&m, mode) {
                        if wp
                            .as_ref()
                            .map(|p| p.eval(&m, r) == Some(true))
                            .unwrap_or(true)
                        {
                            let key = pk.as_ref().and_then(|k| k.eval(&m, r));
                            groups
                                .entry(if pk.is_some() { key } else { Some(0) })
                                .or_default()
                                .push(r);
                        }
                    }
                    let mut want: BTreeMap<i64, Vec<String>> = BTreeMap::new();
                    for (_, mut rows) in groups {
                        rows.sort_by(|&a, &b| {
                            let o = ok.eval(&m, a).cmp(&ok.eval(&m, b));
                            let o = if desc { o.reverse() } else { o };
                            o.then(m.items[a].price.cmp(&m.items[b].price))
                        });
                        for (idx, &r) in rows.iter().enumerate() {
                            let key = ok.eval(&m, r);
                            let rk = 1 + rows
                                .iter()
                                .filter(|&&o2| {
                                    if desc {
                                        ok.eval(&m, o2) > key
                                    } else {
                                        ok.eval(&m, o2) < key
                                    }
                                })
                                .count();
                            let dist: BTreeSet<Option<i64>> = rows
                                .iter()
                                .map(|&o2| ok.eval(&m, o2))
                                .filter(|v| if desc { *v > key } else { *v < key })
                                .collect();
                            let lg = if idx > 0 {
                                Some(m.items[rows[idx - 1]].qty)
                            } else {
                                None
                            };
                            let ld = rows.get(idx + 1).map(|&x| m.items[x].qty);
                            want.insert(
                                m.items[r].price,
                                vec![
                                    m.items[r].price.to_string(),
                                    (idx + 1).to_string(),
                                    rk.to_string(),
                                    (dist.len() + 1).to_string(),
                                    si(lg),
                                    si(ld),
                                ],
                            );
                        }
                    }
                    let want: Vec<Vec<String>> = want.into_values().collect();
                    expect_rows(
                        env.t(mode, &qq)?,
                        &want,
                        true,
                        &format!("[{mode:?}] ROW_NUMBER/RANK/DENSE_RANK/LAG/LEAD"),
                    )?;
                }
                Ok(())
            });
        }
        // window columns stay the same when other columns / ORDER BY / LIMIT change
        let q2 = reg.q(
            format!(
                "SELECT @usedHeapSize AS zz, ROW_NUMBER() OVER ({part}ORDER BY {oo}{d}, i.price) AS rn, i.price AS k FROM app.Item i{wh} ORDER BY i.price DESC LIMIT 5"
            ),
            true,
        );
        {
            let (a, b) = (q.clone(), q2.clone());
            reg.add("win_stable", &q.clone(), vec![q.clone(), q2.clone()], move |env| {
                for mode in env.modes() {
                    let base = env.t(mode, &a)?;
                    let other = env.t(mode, &b)?;
                    let map: BTreeMap<&str, &str> = base.rows.iter().map(|r| (r[0].as_str(), r[1].as_str())).collect();
                    for r in &other.rows {
                        if map.get(r[2].as_str()) != Some(&r[1].as_str()) {
                            return fail(format!(
                                "[{mode:?}] ROW_NUMBER of price {} is {} with extra column/ORDER BY/LIMIT but {:?} in the plain query",
                                r[2], r[1], map.get(r[2].as_str())
                            ));
                        }
                    }
                }
                Ok(())
            });
        }
    }
}

// ================================================================ rewrites: projection, extra column, subqueries, joins

fn fam_rewrites(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    for _ in 0..n {
        let p = g.pred(2);
        let po = p.oql();
        let pj = p.oql_a("j");

        // projection / alias invariance
        let exprs: Vec<String> = vec![g.int_e(1).oql(), g.str_e(1).oql_a("i"), g.int_e(1).oql()];
        let sel = |idx: &[usize], names: &[&str]| -> String {
            idx.iter()
                .map(|&j| format!("{} AS {}", exprs[j], names[j]))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let names = ["x0", "x1", "x2"];
        let full = reg.q(
            format!(
                "SELECT {} FROM app.Item i WHERE {po} ORDER BY i.price",
                sel(&[0, 1, 2], &names)
            ),
            true,
        );
        let single: Vec<String> = (0..3)
            .map(|j| {
                reg.q(
                    format!(
                        "SELECT {} FROM app.Item i WHERE {po} ORDER BY i.price",
                        sel(&[j], &names)
                    ),
                    true,
                )
            })
            .collect();
        let perm = reg.q(
            format!(
                "SELECT {} FROM app.Item i WHERE {po} ORDER BY i.price",
                sel(&[2, 0, 1], &names)
            ),
            true,
        );
        let renamed = reg.q(
            format!(
                "SELECT {} FROM app.Item i WHERE {po} ORDER BY i.price",
                sel(&[0, 1, 2], &["y0", "y1", "y2"])
            ),
            true,
        );
        {
            let (f, s) = (full.clone(), single.clone());
            let mut qs = vec![full.clone()];
            qs.extend(single.clone());
            reg.add("proj_single", &full.clone(), qs, move |env| {
                for mode in env.modes() {
                    let ft = env.t(mode, &f)?;
                    for (j, sq) in s.iter().enumerate() {
                        let st = env.t(mode, sq)?;
                        let a: Vec<String> = ft.rows.iter().map(|r| r[j].clone()).collect();
                        let b: Vec<String> = st.rows.iter().map(|r| r[0].clone()).collect();
                        if a.len() != b.len() || !a.iter().zip(&b).all(|(x, y)| cell_eq(x, y)) {
                            return fail(format!("[{mode:?}] column {j} of the 3-column query {a:?} != the 1-column query {b:?}"));
                        }
                    }
                }
                Ok(())
            });
        }
        {
            let (f, pm, rn) = (full.clone(), perm.clone(), renamed.clone());
            reg.add("proj_perm_alias", &full.clone(), vec![full.clone(), perm.clone(), renamed.clone()], move |env| {
                for mode in env.modes() {
                    let ft = env.t(mode, &f)?;
                    let pt = env.t(mode, &pm)?;
                    let rt = env.t(mode, &rn)?;
                    let permuted: Vec<Vec<String>> = ft.rows.iter().map(|r| vec![r[2].clone(), r[0].clone(), r[1].clone()]).collect();
                    if !rows_eq(&permuted, &pt.rows, true) {
                        return fail(format!("[{mode:?}] permuting the select list does not permute the rows: {} vs {}", show_table(pt), show_table(ft)));
                    }
                    if !rows_eq(&ft.rows, &rt.rows, true) {
                        return fail(format!("[{mode:?}] renaming aliases changed values: {} vs {}", show_table(rt), show_table(ft)));
                    }
                    if rt.columns != vec!["y0", "y1", "y2"] || ft.columns != vec!["x0", "x1", "x2"] {
                        return fail(format!("[{mode:?}] headers {:?} / {:?} do not follow the aliases", ft.columns, rt.columns));
                    }
                }
                Ok(())
            });
        }

        // extra harmless column
        let base = reg.q(format!("SELECT i.qty AS a, i.price AS k, toString(i.name) AS n FROM app.Item i WHERE {po} ORDER BY i.price"), true);
        for (oracle, extra) in [
            ("extra_col_used", "@usedHeapSize AS zz"),
            ("extra_col_retained", "@retainedHeapSize AS zz"),
        ] {
            let ext = reg.q(
                format!("SELECT i.qty AS a, i.price AS k, toString(i.name) AS n, {extra} FROM app.Item i WHERE {po} ORDER BY i.price"),
                true,
            );
            let (b, e) = (base.clone(), ext.clone());
            reg.add(oracle, &base.clone(), vec![base.clone(), ext], move |env| {
                for mode in env.modes() {
                    let bt = env.t(mode, &b)?;
                    let et = env.t(mode, &e)?;
                    let cut: Vec<Vec<String>> = et
                        .rows
                        .iter()
                        .map(|r| r[..3.min(r.len())].to_vec())
                        .collect();
                    if !rows_eq(&bt.rows, &cut, true) {
                        return fail(format!(
                            "[{mode:?}] extra column changed the others: {} vs {}",
                            show_table(et),
                            show_table(bt)
                        ));
                    }
                }
                Ok(())
            });
        }

        // subquery / CTE / FROM-subquery equivalents
        let direct = reg.q(
            format!("SELECT i.price AS k, i.qty AS q FROM app.Item i WHERE {po} ORDER BY k"),
            true,
        );
        let forms: Vec<(&'static str, String)> = vec![
            (
                "sub_from",
                format!(
                    "SELECT t.price AS k, t.qty AS q FROM (SELECT * FROM app.Item i WHERE {po}) t ORDER BY k"
                ),
            ),
            (
                "sub_from_cols",
                format!(
                    "SELECT t.k AS k, t.q AS q FROM (SELECT i.price AS k, i.qty AS q FROM app.Item i WHERE {po}) t ORDER BY k"
                ),
            ),
            (
                "sub_cte",
                format!(
                    "WITH c AS (SELECT * FROM app.Item i WHERE {po}) SELECT x.price AS k, x.qty AS q FROM c x ORDER BY k"
                ),
            ),
            (
                "sub_cte_unused",
                format!(
                    "WITH c AS (SELECT * FROM app.Item i WHERE {po}), d AS (SELECT * FROM app.Item i WHERE {po}) SELECT x.price AS k, x.qty AS q FROM c x ORDER BY k"
                ),
            ),
            (
                "sub_in_attr",
                format!(
                    "SELECT i.price AS k, i.qty AS q FROM app.Item i WHERE @objectAddress IN (SELECT @objectAddress FROM app.Item j WHERE {pj}) ORDER BY k"
                ),
            ),
            (
                "sub_in_alias",
                format!(
                    "SELECT i.price AS k, i.qty AS q FROM app.Item i WHERE i IN (SELECT @objectAddress FROM app.Item j WHERE {pj}) ORDER BY k"
                ),
            ),
            (
                "sub_not_in_attr",
                format!(
                    "SELECT i.price AS k, i.qty AS q FROM app.Item i WHERE @objectAddress NOT IN (SELECT @objectAddress FROM app.Item j WHERE {})  AND {po} ORDER BY k",
                    Pred::Cmp(Op::Eq, IntE::Col(0, IF::Qty), IntE::Lit(123456)).oql_a("j")
                ),
            ),
        ];
        for (oracle, text) in forms {
            let alt = reg.q(text, true);
            let (d, a) = (direct.clone(), alt.clone());
            reg.add(
                oracle,
                &direct.clone(),
                vec![direct.clone(), alt],
                move |env| {
                    for mode in env.modes() {
                        same_rows(
                            env.t(mode, &a)?,
                            env.t(mode, &d)?,
                            true,
                            &format!("[{mode:?}] equivalent form differs from the plain query"),
                        )?;
                    }
                    Ok(())
                },
            );
        }
        // EXISTS / NOT EXISTS (non-correlated)
        {
            let ex = reg.q(format!("SELECT COUNT(*) AS n FROM app.Item i WHERE EXISTS (SELECT * FROM app.Item j WHERE {pj})"), false);
            let nex = reg.q(format!("SELECT COUNT(*) AS n FROM app.Item i WHERE NOT EXISTS (SELECT * FROM app.Item j WHERE {pj})"), false);
            let inner = reg.q(
                format!("SELECT COUNT(*) AS n FROM app.Item j WHERE {pj}"),
                false,
            );
            let tot = reg.q("SELECT COUNT(*) AS n FROM app.Item i", false);
            let (e2, n2, i2, t2) = (ex.clone(), nex.clone(), inner.clone(), tot.clone());
            reg.add("sub_exists", &ex.clone(), vec![ex, nex, inner, tot], move |env| {
                for mode in env.modes() {
                    let (e, nn, i, t) = (
                        one_i(env.t(mode, &e2)?)?,
                        one_i(env.t(mode, &n2)?)?,
                        one_i(env.t(mode, &i2)?)?.unwrap_or(0),
                        one_i(env.t(mode, &t2)?)?.unwrap_or(0),
                    );
                    let (we, wn) = if i > 0 { (t, 0) } else { (0, t) };
                    if e != Some(we) || nn != Some(wn) {
                        return fail(format!(
                            "[{mode:?}] EXISTS count {} / NOT EXISTS count {} but subquery has {i} rows over {t} outer rows",
                            si(e), si(nn)
                        ));
                    }
                }
                Ok(())
            });
        }
        // value IN (SELECT ...) against the spec
        {
            let q = reg.q(format!("SELECT i.price AS k FROM app.Item i WHERE i.qty IN (SELECT j.qty FROM app.Item j WHERE {pj}) ORDER BY k"), true);
            let (m, p2, qq) = (mc.clone(), p.clone(), q.clone());
            reg.add("gt_in_subquery", &q.clone(), vec![q], move |env| {
                for mode in env.modes() {
                    let rows = mode_rows(&m, mode);
                    let set: BTreeSet<i64> = rows
                        .iter()
                        .filter(|&&r| p2.eval(&m, r) == Some(true))
                        .map(|&r| m.items[r].qty)
                        .collect();
                    let mut want: Vec<i64> = rows
                        .iter()
                        .filter(|&&r| set.contains(&m.items[r].qty))
                        .map(|&r| m.items[r].price)
                        .collect();
                    want.sort();
                    let want: Vec<Vec<String>> =
                        want.into_iter().map(|v| vec![v.to_string()]).collect();
                    expect_rows(
                        env.t(mode, &qq)?,
                        &want,
                        true,
                        &format!("[{mode:?}] qty IN (SELECT qty ...)"),
                    )?;
                }
                Ok(())
            });
        }
    }
}

fn fam_joins(reg: &mut Reg, g: &mut Gen, mc: &M, n: usize) {
    let mut qtys: Vec<i64> = mc.items.iter().map(|i| i.qty).collect();
    qtys.sort();
    qtys.dedup();
    for t in 0..n {
        // random subset, plus one that covers every key
        let subset: Vec<i64> = if t % 4 == 0 {
            qtys.clone()
        } else {
            let k = 1 + g.r.below(4);
            let mut s: Vec<i64> = (0..k).map(|_| qtys[g.r.below(qtys.len())]).collect();
            s.push(777);
            s.sort();
            s.dedup();
            s
        };
        let values = subset
            .iter()
            .map(|v| format!("({}, \"L{}\")", lit_i(*v), v))
            .collect::<Vec<_>>()
            .join(", ");
        for (oracle, kind) in [("gt_join_inner", "JOIN"), ("gt_join_left", "LEFT JOIN")] {
            let q = reg.q(
                format!("SELECT i.price AS k, t.lbl AS l FROM app.Item i {kind} (VALUES {values}) AS t(n, lbl) ON i.qty = t.n ORDER BY k"),
                true,
            );
            let (m, sub, qq, left) = (mc.clone(), subset.clone(), q.clone(), kind == "LEFT JOIN");
            reg.add(oracle, &q.clone(), vec![q], move |env| {
                for mode in env.modes() {
                    let mut rows = mode_rows(&m, mode);
                    rows.sort_by_key(|&r| m.items[r].price);
                    let mut want = Vec::new();
                    for r in rows {
                        let q = m.items[r].qty;
                        if sub.contains(&q) {
                            want.push(vec![m.items[r].price.to_string(), format!("L{q}")]);
                        } else if left {
                            want.push(vec![m.items[r].price.to_string(), "null".to_string()]);
                        }
                    }
                    expect_rows(
                        env.t(mode, &qq)?,
                        &want,
                        true,
                        &format!("[{mode:?}] join with VALUES"),
                    )?;
                }
                Ok(())
            });
        }
        // aggregation over a join
        let qa = reg.q(
            format!("SELECT t.lbl AS l, COUNT(*) AS c FROM app.Item i JOIN (VALUES {values}) AS t(n, lbl) ON i.qty = t.n GROUP BY t.lbl"),
            false,
        );
        {
            let (m, sub, qq) = (mc.clone(), subset.clone(), qa.clone());
            reg.add("gt_join_group", &qa.clone(), vec![qa], move |env| {
                for mode in env.modes() {
                    let mut by: BTreeMap<String, i64> = BTreeMap::new();
                    for r in mode_rows(&m, mode) {
                        if sub.contains(&m.items[r].qty) {
                            *by.entry(format!("L{}", m.items[r].qty)).or_default() += 1;
                        }
                    }
                    let want: Vec<Vec<String>> = by
                        .into_iter()
                        .map(|(k, v)| vec![k, v.to_string()])
                        .collect();
                    expect_rows(
                        env.t(mode, &qq)?,
                        &want,
                        false,
                        &format!("[{mode:?}] GROUP BY over join"),
                    )?;
                }
                Ok(())
            });
        }
    }
}

// ================================================================ paths, reachability, text, retained size

fn fam_fixed(reg: &mut Reg, mc: &M) {
    // ---- paths 1..3 hops, nulls, cycles against the spec; and path vs manual lookup
    let qp = reg.q(
        "SELECT i.price AS k, i.next.price AS p1, i.next.next.price AS p2, i.next.next.next.price AS p3, i.next.qty AS q1, toString(i.next.next.name) AS n2 FROM app.Item i ORDER BY i.price".to_string(),
        true,
    );
    {
        let (m, q) = (mc.clone(), qp.clone());
        reg.add("gt_paths", &qp.clone(), vec![qp.clone()], move |env| {
            for mode in env.modes() {
                let mut rows = mode_rows(&m, mode);
                rows.sort_by_key(|&r| m.items[r].price);
                let want: Vec<Vec<String>> = rows
                    .iter()
                    .map(|&r| {
                        let pr = |h: u8| m.follow(r, h).map(|t| m.items[t].price);
                        vec![
                            m.items[r].price.to_string(),
                            si(pr(1)),
                            si(pr(2)),
                            si(pr(3)),
                            si(m.follow(r, 1).map(|t| m.items[t].qty)),
                            m.follow(r, 2)
                                .map(|t| show_s(&m.items[t].name))
                                .unwrap_or_else(|| "null".into()),
                        ]
                    })
                    .collect();
                expect_rows(
                    env.t(mode, &q)?,
                    &want,
                    true,
                    &format!("[{mode:?}] 1-3 hop paths"),
                )?;
            }
            Ok(())
        });
        let q = qp.clone();
        reg.add("path_vs_manual", &qp.clone(), vec![qp.clone()], move |env| {
            for mode in env.modes() {
                let t = env.t(mode, &q)?;
                let mut next: BTreeMap<String, String> = BTreeMap::new();
                for r in &t.rows {
                    next.insert(r[0].clone(), r[1].clone());
                }
                for r in &t.rows {
                    // p2 must equal following p1 twice by hand, p3 three times
                    let hop = |k: &str| next.get(k).cloned().unwrap_or_else(|| "null".into());
                    let p2 = if r[1] == "null" { "null".to_string() } else { hop(&r[1]) };
                    let p3 = if p2 == "null" { "null".to_string() } else { hop(&p2) };
                    if r[2] != p2 || r[3] != p3 {
                        return fail(format!(
                            "[{mode:?}] price {}: next.next={} next.next.next={} but manual lookup gives {p2} / {p3}",
                            r[0], r[2], r[3]
                        ));
                    }
                }
            }
            Ok(())
        });
    }

    // ---- retained size sanity
    let qr = reg.q("SELECT i.price AS k, @usedHeapSize AS u, @retainedHeapSize AS r FROM app.Item i ORDER BY i.price".to_string(), true);
    {
        let q = qr.clone();
        reg.add(
            "retained_ge_used",
            &qr.clone(),
            vec![qr.clone()],
            move |env| {
                for mode in env.modes() {
                    let t = env.t(mode, &q)?;
                    for r in &t.rows {
                        let (u, ret) = (cell_i(&r[1])?, cell_i(&r[2])?);
                        match (u, ret) {
                            (Some(u), Some(ret)) if ret >= u && u > 0 => {}
                            _ => {
                                return fail(format!(
                                    "[{mode:?}] price {}: used={} retained={}",
                                    r[0], r[1], r[2]
                                ));
                            }
                        }
                    }
                }
                Ok(())
            },
        );
    }

    // ---- text ground truth (the spec is the truth): Latin-1 / UTF-16 / non-BMP / shared arrays
    let qt = reg.q(
        "SELECT i.price AS k, toString(i.name) AS n, length(toString(i.name)) AS l, upper(toString(i.name)) AS u, lower(toString(i.name)) AS lo, upper(lower(toString(i.name))) AS ul FROM app.Item i ORDER BY i.price".to_string(),
        true,
    );
    {
        let (m, q) = (mc.clone(), qt.clone());
        reg.add("gt_text", &qt.clone(), vec![qt.clone()], move |env| {
            for mode in env.modes() {
                let mut rows = mode_rows(&m, mode);
                rows.sort_by_key(|&r| m.items[r].price);
                let t = env.t(mode, &q)?;
                if t.rows.len() != rows.len() {
                    return fail(format!("[{mode:?}] {} rows, spec has {}", t.rows.len(), rows.len()));
                }
                for (r, got) in rows.iter().zip(&t.rows) {
                    let name = &m.items[*r].name;
                    let ascii = name.as_ref().map(|s| s.is_ascii()).unwrap_or(true);
                    let want = [
                        m.items[*r].price.to_string(),
                        show_s(name),
                        si(name.as_ref().map(|s| s.chars().count() as i64)),
                        show_s(&name.as_ref().map(|s| s.to_uppercase())),
                        show_s(&name.as_ref().map(|s| s.to_lowercase())),
                        show_s(&name.as_ref().map(|s| s.to_uppercase())),
                    ];
                    let cmp_to = if ascii { 6 } else { 5 };
                    if !row_eq(&got[..cmp_to], &want[..cmp_to]) {
                        return fail(format!(
                            "[{mode:?}] price {}: engine {:?} but the spec text {:?} gives {:?} (name, code-point length, upper, lower)",
                            got[0], &got[1..cmp_to], name, &want[1..cmp_to]
                        ));
                    }
                }
            }
            Ok(())
        });
    }
    // substring / concat identities
    let qs = reg.q(
        "SELECT i.price AS k, toString(i.name) AS n, concat(substring(toString(i.name), 1, 2), substring(toString(i.name), 3)) AS c, length(substring(toString(i.name), 1, 2)) AS l2 FROM app.Item i ORDER BY i.price".to_string(),
        true,
    );
    {
        let (m, q) = (mc.clone(), qs.clone());
        reg.add("text_substring", &qs.clone(), vec![qs.clone()], move |env| {
            for mode in env.modes() {
                let t = env.t(mode, &q)?;
                for r in &t.rows {
                    if r[1] != "null" && r[2] != r[1] {
                        return fail(format!("[{mode:?}] price {}: concat(substring(s,1,2), substring(s,3)) = {:?} != s = {:?}", r[0], r[2], r[1]));
                    }
                    if r[1] != "null" {
                        let want = r[1].chars().count().min(2) as i64;
                        if cell_i(&r[3])? != Some(want) {
                            return fail(format!("[{mode:?}] price {}: length(substring(s,1,2)) = {} expected {want}", r[0], r[3]));
                        }
                    }
                }
                let _ = &m;
            }
            Ok(())
        });
    }

    // ---- reachability (only meaningful with unreachable objects)
    if mc.has_unreachable() {
        let qids = reg.q(
            "SELECT @objectId AS id, i.price AS k, i.qty AS q FROM app.Item i ORDER BY i.price"
                .to_string(),
            true,
        );
        let qcnt = reg.q(
            "SELECT COUNT(*) AS n, SUM(i.qty) AS s FROM app.Item i".to_string(),
            false,
        );
        let qgrp = reg.q(
            "SELECT i.qty AS k, COUNT(*) AS c FROM app.Item i GROUP BY i.qty".to_string(),
            false,
        );
        let (m, a, b, c) = (mc.clone(), qids.clone(), qcnt.clone(), qgrp.clone());
        reg.add("reachability", &qids.clone(), vec![qids.clone(), qcnt.clone(), qgrp.clone()], move |env| {
            let (def, all) = (env.t(Mode::Def, &a)?, env.t(Mode::All, &a)?);
            let n_unreach = m.items.iter().filter(|i| !i.reachable).count();
            if def.rows.len() + n_unreach != all.rows.len() {
                return fail(format!("default {} rows + {n_unreach} unreachable objects != --all {} rows", def.rows.len(), all.rows.len()));
            }
            // reachable-only == --all restricted to the reachable ids
            let ids: BTreeSet<&String> = def.rows.iter().map(|r| &r[0]).collect();
            let restricted: Vec<Vec<String>> = all.rows.iter().filter(|r| ids.contains(&r[0])).cloned().collect();
            if !rows_eq(&restricted, &def.rows, true) {
                return fail(format!("default rows {} != --all rows restricted to the same object ids {}", show_table(def), show_rows(&restricted)));
            }
            let unreach_rows = all.rows.iter().filter(|r| !ids.contains(&r[0])).count();
            if unreach_rows != n_unreach {
                return fail(format!("{unreach_rows} --all rows are outside the default set but the spec has {n_unreach} unreachable objects"));
            }
            // COUNT/SUM: reachable + only-unreachable == all
            let (cd, ca) = (env.t(Mode::Def, &b)?, env.t(Mode::All, &b)?);
            let (nd, na) = (cell_i(&cd.rows[0][0])?.unwrap_or(0), cell_i(&ca.rows[0][0])?.unwrap_or(0));
            if na - nd != n_unreach as i64 {
                return fail(format!("COUNT default {nd}, --all {na}, unreachable objects {n_unreach}"));
            }
            let unreach_sum: i64 = m.items.iter().filter(|i| !i.reachable).map(|i| i.qty).sum();
            let (sd, sa) = (cell_i(&cd.rows[0][1])?.unwrap_or(0), cell_i(&ca.rows[0][1])?.unwrap_or(0));
            if sa - sd != unreach_sum {
                return fail(format!("SUM(qty) default {sd}, --all {sa}, unreachable total {unreach_sum}"));
            }
            // GROUP BY counts: per key default <= all, differences add up
            let (gd, ga) = (env.t(Mode::Def, &c)?, env.t(Mode::All, &c)?);
            let md: BTreeMap<&String, i64> = gd.rows.iter().map(|r| (&r[0], r[1].parse().unwrap_or(-1))).collect();
            let mut diff = 0;
            for r in &ga.rows {
                let all_c: i64 = r[1].parse().unwrap_or(-1);
                let def_c = md.get(&r[0]).copied().unwrap_or(0);
                if def_c > all_c {
                    return fail(format!("group {}: default count {def_c} > --all count {all_c}", r[0]));
                }
                diff += all_c - def_c;
            }
            if diff != n_unreach as i64 {
                return fail(format!("group count differences add up to {diff}, unreachable objects {n_unreach}"));
            }
            Ok(())
        });
    }
}

// ================================================================ entry point

pub fn build(m: &Model, seed: u64, scale: usize) -> Reg {
    let mc: M = Rc::new(m.clone());
    let mut g = Gen::new(seed, m);
    let mut reg = Reg::default();
    let s = scale.max(1);
    fam_fixed(&mut reg, &mc);
    fam_pred(&mut reg, &mut g, &mc, 14 * s);
    fam_pred_forms(&mut reg, &mut g, 8 * s);
    fam_expr(&mut reg, &mut g, &mc, 14 * s);
    fam_group(&mut reg, &mut g, &mc, 10 * s);
    fam_pagination(&mut reg, &mut g, &mc, 8 * s);
    fam_sets(&mut reg, &mut g, &mc, 8 * s);
    fam_windows(&mut reg, &mut g, &mc, 8 * s);
    fam_rewrites(&mut reg, &mut g, &mc, 8 * s);
    fam_joins(&mut reg, &mut g, &mc, 8 * s);
    reg
}
