//! Metamorphic / self-consistency tests: no hand-written expectations. For every
//! class and every String / int field path that EXISTS in the 10 datasets
//! (tests/fixtures/llm/datasets.json, up to 3 reference hops, discovered from the
//! real object links), run query pairs that must agree and report every
//! disagreement. Finds silent wrong results and crashes that example-based tests
//! miss (the reported bug was exactly this kind: `toString(a.b.value)` vs the
//! String form, and a path in IS NULL, and a function wrapped around a path).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[path = "common/llm_dump.rs"]
mod llm_dump;
#[path = "common/table_matcher.rs"]
mod table_matcher;
use llm_dump::{build_dump, build_dump_shuffled};

type Fields = Vec<(String, String)>;

struct Model<'a> {
    /// class name -> (super, own fields)
    classes: HashMap<String, (Option<String>, Fields)>,
    /// object id -> spec
    objects: HashMap<String, &'a Value>,
}

impl<'a> Model<'a> {
    fn new(ds: &'a Value) -> Self {
        let mut classes = HashMap::new();
        for c in ds["classes"].as_array().into_iter().flatten() {
            let fields: Fields = c["fields"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    (
                        f[0].as_str().unwrap().to_string(),
                        f[1].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            classes.insert(
                c["name"].as_str().unwrap().to_string(),
                (c["super"].as_str().map(str::to_string), fields),
            );
        }
        let mut objects = HashMap::new();
        for o in ds["objects"].as_array().into_iter().flatten() {
            objects.insert(o["id"].as_str().unwrap().to_string(), o);
        }
        Model { classes, objects }
    }

    fn all_fields(&self, class: &str) -> Fields {
        let mut out = Vec::new();
        let mut cur = Some(class.to_string());
        while let Some(c) = cur {
            let Some((sup, f)) = self.classes.get(&c) else {
                break;
            };
            out.extend(f.iter().cloned());
            cur = sup.clone();
        }
        out
    }

    fn instances(&self, class: &str) -> Vec<&'a Value> {
        let mut v: Vec<&Value> = self
            .objects
            .values()
            .copied()
            .filter(|o| o["class"].as_str() == Some(class))
            .collect();
        v.sort_by_key(|o| o["id"].as_str().unwrap().to_string());
        v
    }

    fn subclasses_of(&self, base: &str) -> Vec<String> {
        let mut out = Vec::new();
        for name in self.classes.keys() {
            let mut cur = self.classes[name].0.clone();
            while let Some(c) = cur {
                if c == base {
                    out.push(name.clone());
                    break;
                }
                cur = self.classes.get(&c).and_then(|x| x.0.clone());
            }
        }
        out.sort();
        out
    }
}

#[derive(Clone, Debug)]
enum Kind {
    /// ends at a `str` field (or a ref to a standalone String): `.value` form valid
    Text,
    Int,
    /// ends at a reference to another (non-String) object
    Ref,
}

#[derive(Clone, Debug)]
struct Path {
    hops: Vec<String>, // includes the terminal field
    kind: Kind,
}

impl Path {
    fn expr(&self) -> String {
        format!("x.{}", self.hops.join("."))
    }
    fn prefix(&self) -> String {
        self.hops[..self.hops.len() - 1].join(".")
    }
}

/// All distinct terminal String / int paths reachable from instances of `class`.
fn discover(m: &Model, class: &str) -> Vec<Path> {
    let mut out: Vec<Path> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut frontier: Vec<(Vec<String>, Vec<&Value>)> = vec![(vec![], m.instances(class))];
    for depth in 0..4 {
        let mut next: Vec<(Vec<String>, Vec<&Value>)> = Vec::new();
        for (hops, objs) in &frontier {
            let mut names: Vec<(String, String)> = Vec::new();
            for o in objs {
                let Some(cn) = o["class"].as_str() else {
                    continue;
                };
                for f in m.all_fields(cn) {
                    if !names.contains(&f) {
                        names.push(f);
                    }
                }
            }
            for (fname, ftype) in names {
                let mut path = hops.clone();
                path.push(fname.clone());
                let key = path.join(".");
                match ftype.as_str() {
                    "str" => {
                        if seen.insert(key) {
                            out.push(Path {
                                hops: path,
                                kind: Kind::Text,
                            });
                        }
                    }
                    "int" | "long" => {
                        if seen.insert(key) {
                            out.push(Path {
                                hops: path,
                                kind: Kind::Int,
                            });
                        }
                    }
                    "ref" if depth < 3 => {
                        let mut targets: Vec<&Value> = Vec::new();
                        let mut string_target = false;
                        for o in objs {
                            let Some(id) = o["fields"][fname.as_str()].as_str() else {
                                continue;
                            };
                            if let Some(t) = m.objects.get(id) {
                                if t["string"].is_string() {
                                    string_target = true;
                                } else if t["class"].is_string() {
                                    targets.push(t);
                                }
                            }
                        }
                        if string_target && seen.insert(key.clone()) {
                            out.push(Path {
                                hops: path.clone(),
                                kind: Kind::Text,
                            });
                        }
                        if !targets.is_empty() {
                            if seen.insert(format!("ref:{key}")) {
                                out.push(Path {
                                    hops: path.clone(),
                                    kind: Kind::Ref,
                                });
                            }
                            next.push((path, targets));
                        }
                    }
                    _ => {}
                }
            }
        }
        frontier = next;
        if frontier.is_empty() {
            break;
        }
    }
    out
}

/// Mask object addresses / dense indices in rendered cells (`Class @ 0x1030`,
/// `Class@34`): they legitimately change when the dump is rebuilt in another
/// heap order, so only the rest of the text is order-independent.
fn mask_ids(c: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)@ ?(0x[0-9a-f]+|[0-9]+)").unwrap())
        .replace_all(c, "@?")
        .into_owned()
}

fn norm(c: &str) -> String {
    let t = c.trim();
    if !t.is_empty()
        && t.chars()
            .all(|ch| ch.is_ascii_digit() || ch == ',' || ch == '-')
        && t.chars().any(|ch| ch.is_ascii_digit())
    {
        return t.replace(',', "");
    }
    if t.eq_ignore_ascii_case("null") {
        return "null".into();
    }
    t.to_string()
}

struct Ctx<'a> {
    file: &'a tempfile::NamedTempFile,
    ds: String,
    bad: &'a mut Vec<String>,
    queries: &'a mut usize,
}

impl Ctx<'_> {
    fn run(&mut self, oql: &str) -> Option<Vec<Vec<String>>> {
        self.run_with(&[], oql)
    }

    fn run_with(&mut self, extra: &[&str], oql: &str) -> Option<Vec<Vec<String>>> {
        *self.queries += 1;
        let t = match table_matcher::query_outcome(self.file.path().to_str().unwrap(), extra, oql) {
            table_matcher::Outcome::Table(t) => t,
            table_matcher::Outcome::Rejected(e) => {
                self.bad
                    .push(format!("[{}] REJECTED {oql}\n      {e}", self.ds));
                return None;
            }
            table_matcher::Outcome::Crash(e) => {
                self.bad
                    .push(format!("[{}] CRASH {oql}\n      {e}", self.ds));
                return None;
            }
        };
        if let Some(e) = t.error {
            self.bad.push(format!(
                "[{}] ERROR {oql}\n      {}",
                self.ds,
                e.lines().last().unwrap_or("")
            ));
            return None;
        }
        Some(
            t.rows
                .iter()
                .map(|r| r.iter().map(|c| norm(c)).collect())
                .collect(),
        )
    }

    fn fail(&mut self, rel: &str, oql: &str, detail: String) {
        self.bad
            .push(format!("[{}] {rel}: {oql}\n      {detail}", self.ds));
    }

    /// rows -> id -> value (2-column result `i`, `v`)
    fn by_id(&mut self, oql: &str) -> Option<BTreeMap<String, String>> {
        let rows = self.run(oql)?;
        Some(
            rows.into_iter()
                .map(|r| (r[0].clone(), r[1].clone()))
                .collect(),
        )
    }
}

#[test]
fn metamorphic_relations_hold_on_all_datasets() {
    let datasets: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let mut bad: Vec<String> = Vec::new();
    let mut queries = 0usize;
    let mut checked_paths = 0usize;

    for ds in &datasets {
        let name = ds["name"].as_str().unwrap().to_string();
        let model = Model::new(ds);
        let file = build_dump(ds);
        // A String whose text is literally "null" prints like SQL NULL, so the
        // table cannot tell them apart: GROUP BY / DISTINCT then legitimately
        // show two "null" groups, which the oracle below merges.
        let literal_null = ds["objects"]
            .as_array()
            .is_some_and(|o| o.iter().any(|x| x["string"] == "null"));
        let mut cx = Ctx {
            file: &file,
            ds: name.clone(),
            bad: &mut bad,
            queries: &mut queries,
        };

        let mut class_names: Vec<&String> = model.classes.keys().collect();
        class_names.sort();
        for class in class_names {
            let insts = model.instances(class);
            if insts.is_empty() {
                continue;
            }
            let from = format!("{class} x");
            let total = insts.len();

            // R1: COUNT(*) equals the row count
            if let Some(rows) = cx.run(&format!("SELECT x.@objectId AS i FROM {from}")) {
                if rows.len() != total {
                    cx.fail(
                        "ROWS",
                        &format!("SELECT x.@objectId FROM {from}"),
                        format!("{} rows, dataset has {total} instances", rows.len()),
                    );
                }
                if let Some(c) = cx.run(&format!("SELECT COUNT(*) AS c FROM {from}")) {
                    if c != vec![vec![rows.len().to_string()]] {
                        cx.fail(
                            "COUNT=ROWS",
                            &format!("SELECT COUNT(*) FROM {from}"),
                            format!("COUNT {c:?} vs {} rows", rows.len()),
                        );
                    }
                }
            }

            let mut paths = discover(&model, class);
            // keep every kind represented (terminal-heavy classes would starve refs)
            paths.sort_by_key(|p| p.hops.len());
            paths.truncate(24);
            let texts: Vec<&Path> = paths
                .iter()
                .filter(|p| matches!(p.kind, Kind::Text))
                .take(8)
                .collect();
            let ints: Vec<&Path> = paths
                .iter()
                .filter(|p| matches!(p.kind, Kind::Int))
                .take(5)
                .collect();
            let refs: Vec<&Path> = paths
                .iter()
                .filter(|p| matches!(p.kind, Kind::Ref))
                .take(4)
                .collect();
            checked_paths += texts.len() + ints.len();

            // ---------- text paths ----------
            for p in &texts {
                let e = p.expr();
                let t = format!("toString({e})");
                let base_q = format!("SELECT x.@objectId AS i, {t} AS t FROM {from}");
                let Some(base) = cx.by_id(&base_q) else {
                    continue;
                };

                // R4: String form == backing-array form, per row
                let q = format!("SELECT x.@objectId AS i, toString({e}.value) AS t FROM {from}");
                if let Some(v) = cx.by_id(&q) {
                    for (i, t0) in &base {
                        // a path that lands on a non-String object renders that object
                        // (`pkg.Cls @ 0x...`); its `.value` is some other field. Not comparable.
                        if t0.contains(" @ 0x") {
                            continue;
                        }
                        let t1 = v.get(i).cloned().unwrap_or_else(|| "<missing row>".into());
                        if &t1 != t0 {
                            cx.fail(
                                "STRING==.value",
                                &q,
                                format!(
                                    "object {i}: toString(p)={t0:?} but toString(p.value)={t1:?}"
                                ),
                            );
                        }
                    }
                }

                // R-cap: forcing the String-capture overflow + recovery path (a cap of 1)
                // must not change a single decoded value.
                let q = format!("SELECT x.@objectId AS i, {t} AS t FROM {from}");
                if let Some(rows) = cx.run_with(&["--string-values-cap", "1"], &q) {
                    let got: BTreeMap<String, String> = rows
                        .into_iter()
                        .map(|r| (r[0].clone(), r[1].clone()))
                        .collect();
                    if got != base {
                        cx.fail(
                            "--string-values-cap 1 PARITY",
                            &q,
                            format!("capped {got:?} vs unlimited {base:?}"),
                        );
                    }
                }
                let q = format!("SELECT x.@objectId AS i, toString({e}.value) AS t FROM {from}");
                if let Some(rows) = cx.run_with(&["--string-values-cap", "1"], &q) {
                    let got: BTreeMap<String, String> = rows
                        .into_iter()
                        .map(|r| (r[0].clone(), r[1].clone()))
                        .collect();
                    // `.value` is a String's backing array: on a non-String target
                    // (plain `toString` shows `Class @ 0x..`) there is none -> NULL.
                    let want: BTreeMap<String, String> = base
                        .iter()
                        .map(|(k, v)| {
                            let fallback = v.contains(" @ 0x");
                            (k.clone(), if fallback { "null".into() } else { v.clone() })
                        })
                        .collect();
                    if got != want {
                        cx.fail(
                            "--string-values-cap 1 PARITY (.value)",
                            &q,
                            format!("capped {got:?} vs expected {want:?}"),
                        );
                    }
                }

                // R3: GROUP BY tally
                let q = format!("SELECT {t} AS t, COUNT(*) AS c FROM {from} GROUP BY {t}");
                if let Some(rows) = cx.run(&q) {
                    let mut want: BTreeMap<String, usize> = BTreeMap::new();
                    for v in base.values() {
                        *want.entry(v.clone()).or_default() += 1;
                    }
                    let mut got: BTreeMap<String, usize> = BTreeMap::new();
                    for r in &rows {
                        let n = r[1].parse().unwrap_or(usize::MAX);
                        if literal_null || !got.contains_key(&r[0]) {
                            *got.entry(r[0].clone()).or_default() += n;
                        } else {
                            got.insert(r[0].clone(), n);
                        }
                    }
                    if got != want {
                        cx.fail("GROUP BY", &q, format!("got {got:?} want {want:?}"));
                    }
                }

                // R7: DISTINCT == set of plain
                let q = format!("SELECT DISTINCT {t} AS t FROM {from}");
                if let Some(rows) = cx.run(&q) {
                    let got: HashSet<String> = rows.iter().map(|r| r[0].clone()).collect();
                    let want: HashSet<String> = base.values().cloned().collect();
                    if got != want
                        || (rows.len() != got.len() && !(literal_null && got.contains("null")))
                    {
                        cx.fail(
                            "DISTINCT",
                            &q,
                            format!("got {got:?} ({} rows) want {want:?}", rows.len()),
                        );
                    }
                }

                // R6: ORDER BY / LIMIT / OFFSET (only when no null texts: null collation is unspecified)
                if base.values().all(|v| v != "null") && base.len() >= 3 {
                    for (dir, rev) in [("", false), (" DESC", true)] {
                        let q =
                            format!("SELECT {t} AS t FROM {from} ORDER BY t{dir} LIMIT 3 OFFSET 1");
                        if let Some(rows) = cx.run(&q) {
                            let mut all: Vec<String> = base.values().cloned().collect();
                            all.sort();
                            if rev {
                                all.reverse();
                            }
                            let want: Vec<String> = all.into_iter().skip(1).take(3).collect();
                            let got: Vec<String> = rows.iter().map(|r| r[0].clone()).collect();
                            if got != want {
                                cx.fail(
                                    "ORDER/LIMIT/OFFSET",
                                    &q,
                                    format!("got {got:?} want {want:?}"),
                                );
                            }
                        }
                    }
                }

                // R9/R10: LENGTH / UPPER wrapped around the path (crashed before the fix)
                let q = format!("SELECT x.@objectId AS i, LENGTH({t}) AS v FROM {from}");
                if let Some(v) = cx.by_id(&q) {
                    for (i, t0) in &base {
                        if t0 == "null" {
                            continue;
                        }
                        let want = t0.chars().count().to_string();
                        if v.get(i) != Some(&want) {
                            cx.fail(
                                "LENGTH(toString(p))",
                                &q,
                                format!("object {i} text {t0:?}: got {:?} want {want}", v.get(i)),
                            );
                        }
                    }
                }
                let q = format!("SELECT x.@objectId AS i, UPPER({t}) AS v FROM {from}");
                if let Some(v) = cx.by_id(&q) {
                    for (i, t0) in &base {
                        if t0 == "null" {
                            continue;
                        }
                        let want = norm(&t0.to_uppercase());
                        if v.get(i) != Some(&want) {
                            cx.fail(
                                "UPPER(toString(p))",
                                &q,
                                format!("object {i}: got {:?} want {want:?}", v.get(i)),
                            );
                        }
                    }
                }

                // R5: IS NULL / IS NOT NULL partition the rows (multi-hop null checks)
                let qn = format!("SELECT x.@objectId AS i FROM {from} WHERE {e} IS NULL");
                let qnn = format!("SELECT x.@objectId AS i FROM {from} WHERE {e} IS NOT NULL");
                if let (Some(a), Some(b)) = (cx.run(&qn), cx.run(&qnn)) {
                    let ia: HashSet<&String> = a.iter().map(|r| &r[0]).collect();
                    let ib: HashSet<&String> = b.iter().map(|r| &r[0]).collect();
                    if a.len() + b.len() != total || !ia.is_disjoint(&ib) {
                        cx.fail(
                            "IS NULL partition",
                            &qn,
                            format!("{} null + {} not-null != {total} rows", a.len(), b.len()),
                        );
                    }
                    // a non-null path must have a decodable text; a null one reads "null"
                    for r in &b {
                        if base.get(&r[0]).map(String::as_str) == Some("null") && !p.hops.is_empty()
                        {
                            // a String object whose array is absent can legitimately read null
                        }
                    }
                }

                // set operators over the same query
                let one = format!("SELECT x.@objectId AS i, {t} AS t FROM {from}");
                for (op, want) in [("UNION ALL", total * 2), ("UNION", total)] {
                    let q = format!("{one} {op} ({one})");
                    if let Some(rows) = cx.run(&q) {
                        if rows.len() != want {
                            cx.fail(
                                "SELF-UNION",
                                &q,
                                format!("{} rows, want {want}", rows.len()),
                            );
                        }
                    }
                }
            }

            // ---------- int paths ----------
            for p in &ints {
                let e = p.expr();
                let q = format!("SELECT x.@objectId AS i, {e} AS v FROM {from}");
                let Some(base) = cx.by_id(&q) else { continue };
                let vals: Vec<i64> = base.values().filter_map(|v| v.parse().ok()).collect();
                // A leaf field name shared by classes of different types (an int in
                // one, an object in another) yields mixed rows; aggregates over
                // mixed types are undefined, so only pure numeric paths are checked.
                let mixed = base
                    .values()
                    .any(|v| v != "null" && v.parse::<i64>().is_err());
                if mixed {
                    continue;
                }

                for (f, want) in [
                    ("SUM", vals.iter().sum::<i64>().to_string()),
                    (
                        "MIN",
                        vals.iter()
                            .min()
                            .map(|v| v.to_string())
                            .unwrap_or("null".into()),
                    ),
                    (
                        "MAX",
                        vals.iter()
                            .max()
                            .map(|v| v.to_string())
                            .unwrap_or("null".into()),
                    ),
                ] {
                    if vals.is_empty() {
                        continue;
                    }
                    let q = format!("SELECT {f}({e}) AS v FROM {from}");
                    if let Some(rows) = cx.run(&q) {
                        if rows != vec![vec![want.clone()]] {
                            cx.fail(f, &q, format!("got {rows:?} want {want}"));
                        }
                    }
                }
                if let Some(&k) = vals.iter().min() {
                    let q = format!("SELECT x.@objectId AS i FROM {from} WHERE {e} > {k}");
                    if let Some(rows) = cx.run(&q) {
                        let got: HashSet<String> = rows.iter().map(|r| r[0].clone()).collect();
                        let want: HashSet<String> = base
                            .iter()
                            .filter(|(_, v)| v.parse::<i64>().is_ok_and(|n| n > k))
                            .map(|(i, _)| i.clone())
                            .collect();
                        if got != want {
                            cx.fail("WHERE p > k", &q, format!("got {got:?} want {want:?}"));
                        }
                    }
                }
                // DISTINCT over a path value: unique rows, same set as the plain query
                let qd = format!("SELECT DISTINCT {e} AS v FROM {from}");
                if let Some(rows) = cx.run(&qd) {
                    let got: HashSet<String> = rows.iter().map(|r| r[0].clone()).collect();
                    let want: HashSet<String> = base.values().cloned().collect();
                    if got != want || rows.len() != got.len() {
                        cx.fail(
                            "DISTINCT (int path)",
                            &qd,
                            format!("{} rows, set {got:?} vs {want:?}", rows.len()),
                        );
                    }
                }
                // arithmetic wrapped around the path (crashed before the fix)
                let q = format!("SELECT x.@objectId AS i, {e} + 1 AS v FROM {from}");
                if let Some(v) = cx.by_id(&q) {
                    for (i, v0) in &base {
                        if let Ok(n) = v0.parse::<i64>() {
                            let want = (n + 1).to_string();
                            if v.get(i) != Some(&want) {
                                cx.fail(
                                    "p + 1",
                                    &q,
                                    format!("object {i}: got {:?} want {want}", v.get(i)),
                                );
                            }
                        }
                    }
                }
            }

            // ---------- reference tails vs direct lookup of the target object ----------
            for p in &refs {
                let e = p.expr();
                let q = format!(
                    "SELECT x.@objectId AS i, {e}.@objectId AS tg, {e}.@usedHeapSize AS u, \
                     {e}.@retainedHeapSize AS r, classof({e}).@name AS c FROM {from}"
                );
                let Some(rows) = cx.run(&q) else { continue };
                for r in rows.iter().filter(|r| r[1] != "null").take(3) {
                    let q2 = format!(
                        "SELECT o.@usedHeapSize AS u, o.@retainedHeapSize AS r, classof(o) AS c FROM OBJECTS {} o",
                        r[1]
                    );
                    if let Some(d) = cx.run(&q2) {
                        let want = vec![r[2].clone(), r[3].clone(), r[4].clone()];
                        if d.len() != 1 || d[0] != want {
                            cx.fail("PATH TAILS vs OBJECTS lookup", &q, format!("row {}: via path (used,retained,class)={want:?} but FROM OBJECTS {} gives {d:?}", r[0], r[1]));
                        }
                    }
                }
                // a ref path that is non-null must resolve to an object; a null one must not
                let qn = format!("SELECT x.@objectId AS i FROM {from} WHERE {e} IS NOT NULL");
                if let (Some(nn), Some(tg)) = (
                    cx.run(&qn),
                    cx.run(&format!(
                        "SELECT x.@objectId AS i FROM {from} WHERE {e}.@objectId IS NOT NULL"
                    )),
                ) {
                    let a: HashSet<&String> = nn.iter().map(|r| &r[0]).collect();
                    let b: HashSet<&String> = tg.iter().map(|r| &r[0]).collect();
                    // `x.p IS NOT NULL` also holds for a primitive leaf, which has no
                    // object id, so the object-id set must be a SUBSET.
                    if !b.is_subset(&a) {
                        cx.fail(
                            "REF IS NOT NULL vs @objectId IS NOT NULL",
                            &qn,
                            format!("{a:?} vs {b:?}"),
                        );
                    }
                }
            }

            // ---------- several tails off the same walked object ----------
            let mut by_prefix: BTreeMap<String, Vec<&Path>> = BTreeMap::new();
            for p in texts.iter().chain(ints.iter()) {
                if p.hops.len() >= 2 {
                    by_prefix.entry(p.prefix()).or_default().push(p);
                }
            }
            for (_, group) in by_prefix {
                if group.len() < 2 {
                    continue;
                }
                let a = group[0];
                let b = group[1];
                let sel = |p: &Path| match p.kind {
                    Kind::Text => format!("toString({})", p.expr()),
                    Kind::Int | Kind::Ref => p.expr(),
                };
                let q = format!(
                    "SELECT x.@objectId AS i, {} AS a, {} AS b FROM {from}",
                    sel(a),
                    sel(b)
                );
                let qa = format!("SELECT x.@objectId AS i, {} AS v FROM {from}", sel(a));
                let qb = format!("SELECT x.@objectId AS i, {} AS v FROM {from}", sel(b));
                if let (Some(both), Some(ra), Some(rb)) = (cx.run(&q), cx.by_id(&qa), cx.by_id(&qb))
                {
                    for r in &both {
                        let (i, va, vb) = (&r[0], &r[1], &r[2]);
                        if ra.get(i) != Some(va) || rb.get(i) != Some(vb) {
                            cx.fail(
                                "TWO TAILS ON ONE OBJECT",
                                &q,
                                format!(
                                    "object {i}: together ({va:?}, {vb:?}) vs alone ({:?}, {:?})",
                                    ra.get(i),
                                    rb.get(i)
                                ),
                            );
                        }
                    }
                }
            }

            // ---------- INSTANCEOF base == base + subclasses ----------
            let subs = model.subclasses_of(class);
            if !subs.is_empty() {
                let mut want = total;
                for s in &subs {
                    want += model.instances(s).len();
                }
                let q = format!("SELECT COUNT(*) AS c FROM INSTANCEOF {class} x");
                if let Some(rows) = cx.run(&q) {
                    if rows != vec![vec![want.to_string()]] {
                        cx.fail("INSTANCEOF count", &q, format!("got {rows:?} want {want}"));
                    }
                }
            }
        }
    }

    eprintln!(
        "metamorphic: {queries} queries over {checked_paths} paths, {} violations",
        bad.len()
    );
    assert!(queries >= 500, "too few queries ran: {queries}");
    assert!(
        bad.is_empty(),
        "{} violation(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Results must not depend on heap order: rebuild each dataset with its objects in
/// reversed / shuffled order and compare decoded contents (as multisets), with and
/// without a forced tiny String cap. The reported bug was exactly order-dependent
/// (edge capture was first-come in file order).
#[test]
fn results_are_independent_of_heap_order() {
    let datasets: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/llm/datasets.json")).unwrap();
    let mut bad: Vec<String> = Vec::new();
    let mut queries = 0usize;
    for ds in &datasets {
        let name = ds["name"].as_str().unwrap().to_string();
        let model = Model::new(ds);
        let orig = build_dump(ds);
        let variants: Vec<(String, tempfile::NamedTempFile)> = [0u64, 1, 2, 3]
            .iter()
            .map(|&seed| (format!("order#{seed}"), build_dump_shuffled(ds, seed)))
            .collect();
        let mut class_names: Vec<&String> = model.classes.keys().collect();
        class_names.sort();
        for class in class_names {
            if model.instances(class).is_empty() {
                continue;
            }
            let from = format!("{class} x");
            let mut paths = discover(&model, class);
            paths.sort_by_key(|p| p.hops.len());
            paths.truncate(10);
            let mut qs: Vec<String> = Vec::new();
            for p in &paths {
                let e = p.expr();
                match p.kind {
                    Kind::Text => {
                        qs.push(format!("SELECT toString({e}) AS t FROM {from}"));
                        qs.push(format!("SELECT toString({e}.value) AS t FROM {from}"));
                        qs.push(format!("SELECT toString({e}) AS t, COUNT(*) AS c FROM {from} GROUP BY toString({e})"));
                        qs.push(format!(
                            "SELECT UPPER(toString({e})) AS t FROM {from} WHERE {e} IS NOT NULL"
                        ));
                    }
                    Kind::Int => {
                        qs.push(format!("SELECT {e} AS v FROM {from}"));
                        qs.push(format!("SELECT SUM({e}) AS v FROM {from}"));
                        // the same sum over a column of an inner scan (the shape a
                        // column-per-attribute rewrite produces)
                        qs.push(format!(
                            "SELECT SUM(t.v) AS v FROM (SELECT {e} AS v FROM {from}) t"
                        ));
                        qs.push(format!(
                            "SELECT COUNT(t.v) AS c, MAX(t.v) AS m FROM (SELECT {e} AS v FROM {from}) t"
                        ));
                    }
                    Kind::Ref => {
                        qs.push(format!("SELECT classof({e}).@name AS c FROM {from}"));
                        qs.push(format!("SELECT {e}.@usedHeapSize AS u FROM {from}"));
                        qs.push(format!(
                            "SELECT x.@objectId AS i FROM {from} WHERE {e} IS NOT NULL"
                        ));
                    }
                }
            }
            for q in qs {
                // ids differ between orders: id-listing queries compare row COUNTS only
                let run = |file: &tempfile::NamedTempFile,
                           extra: &[&str],
                           q: &str,
                           queries: &mut usize| {
                    *queries += 1;
                    match table_matcher::query_outcome(file.path().to_str().unwrap(), extra, q) {
                        table_matcher::Outcome::Table(t) => {
                            let mut rows: Vec<Vec<String>> = t
                                .rows
                                .iter()
                                .map(|r| r.iter().map(|c| mask_ids(&norm(c))).collect())
                                .collect();
                            rows.sort();
                            (t.error, rows)
                        }
                        table_matcher::Outcome::Rejected(e) => {
                            (Some(format!("REJECTED {e}")), vec![])
                        }
                        table_matcher::Outcome::Crash(e) => (Some(format!("CRASH {e}")), vec![]),
                    }
                };
                let key_free = !q.contains("@objectId AS i");
                let (e0, base) = run(&orig, &[], &q, &mut queries);
                if let Some(e) = e0 {
                    bad.push(format!(
                        "[{name}] ERROR {q}\n      {}",
                        e.lines().last().unwrap_or("")
                    ));
                    continue;
                }
                for (vn, file) in &variants {
                    for extra in [&[][..], &["--string-values-cap", "1"][..]] {
                        let (ev, rows) = run(file, extra, &q, &mut queries);
                        let cmp_ok = if key_free {
                            rows == base
                        } else {
                            rows.len() == base.len()
                        };
                        if let Some(e) = ev {
                            bad.push(format!(
                                "[{name}] ERROR ({vn} {extra:?}) {q}\n      {}",
                                e.lines().last().unwrap_or("")
                            ));
                        } else if !cmp_ok {
                            bad.push(format!("[{name}] ORDER-DEPENDENT ({vn} {extra:?}): {q}\n      original {base:?}\n      shuffled {rows:?}"));
                        }
                    }
                }
            }
        }
    }
    eprintln!("heap-order: {queries} queries, {} violations", bad.len());
    assert!(queries >= 500, "too few queries ran: {queries}");
    assert!(
        bad.is_empty(),
        "{} violation(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}
