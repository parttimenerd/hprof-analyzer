//! Oracle support, part 1: the spec model, a tiny expression / predicate AST that
//! renders to OQL and SQL and evaluates over the spec with SQL NULL semantics (the
//! "ground truth"), plus a deterministic generator. Used by `oql_oracles` and
//! `oql_sqlite_diff`. Every item class is `app.Item` (name:str, qty:int, price:long,
//! next:ref); `price` is unique per object so it is a total-order tie-breaker and a
//! row key that does not depend on heap order.

use serde_json::Value;

// ---------------------------------------------------------------- model

#[derive(Clone, Debug)]
pub struct Item {
    pub qty: i64,
    pub price: i64,
    pub name: Option<String>,
    pub next: Option<usize>,
    pub reachable: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub items: Vec<Item>,
}

impl Model {
    pub fn from_spec(spec: &Value) -> Model {
        let objs = spec["objects"].as_array().cloned().unwrap_or_default();
        let mut strings = std::collections::HashMap::new();
        for o in &objs {
            if let (Some(id), Some(t)) = (o["id"].as_str(), o["string"].as_str()) {
                strings.insert(id.to_string(), t.to_string());
            }
        }
        let item_objs: Vec<&Value> = objs
            .iter()
            .filter(|o| o["class"].as_str() == Some("app.Item"))
            .collect();
        let index: std::collections::HashMap<String, usize> = item_objs
            .iter()
            .enumerate()
            .map(|(i, o)| (o["id"].as_str().unwrap().to_string(), i))
            .collect();
        let mut items = Vec::new();
        for o in &item_objs {
            let f = &o["fields"];
            let name = match &f["name"] {
                Value::String(s) => Some(s.clone()),
                v if v["ref"].is_string() => strings.get(v["ref"].as_str().unwrap()).cloned(),
                _ => None,
            };
            let next = f["next"]
                .as_str()
                .or_else(|| f["next"]["ref"].as_str())
                .and_then(|s| index.get(s).copied());
            items.push(Item {
                qty: f["qty"].as_i64().unwrap_or(0),
                price: f["price"].as_i64().unwrap_or(0),
                name,
                next,
                reachable: o["unreachable"].as_bool() != Some(true),
            });
        }
        // reachability closure along `next`
        let mut changed = true;
        while changed {
            changed = false;
            for i in 0..items.len() {
                if items[i].reachable {
                    if let Some(n) = items[i].next {
                        if !items[n].reachable {
                            items[n].reachable = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        Model { items }
    }

    pub fn rows(&self, all: bool) -> Vec<usize> {
        (0..self.items.len())
            .filter(|&i| all || self.items[i].reachable)
            .collect()
    }

    pub fn has_unreachable(&self) -> bool {
        self.items.iter().any(|i| !i.reachable)
    }

    pub fn follow(&self, row: usize, hops: u8) -> Option<usize> {
        let mut cur = row;
        for _ in 0..hops {
            cur = self.items[cur].next?;
        }
        Some(cur)
    }

    pub fn by_price(&self, p: i64) -> Option<usize> {
        self.items.iter().position(|i| i.price == p)
    }
}

// ---------------------------------------------------------------- AST

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum IF {
    Qty,
    Price,
}

impl IF {
    fn name(self) -> &'static str {
        match self {
            IF::Qty => "qty",
            IF::Price => "price",
        }
    }
}

#[derive(Clone, Debug)]
pub enum IntE {
    Col(u8, IF),
    Lit(i64),
    /// `+ - * /`
    Bin(char, Box<IntE>, Box<IntE>),
    Len(Box<StrE>),
    Coalesce(Box<IntE>, Box<IntE>),
    NullIf(Box<IntE>, Box<IntE>),
    Case(Box<Pred>, Box<IntE>, Box<IntE>),
}

#[derive(Clone, Debug)]
pub enum StrE {
    Name(u8),
    Upper(Box<StrE>),
    Lower(Box<StrE>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Op {
    pub const ALL: [Op; 6] = [Op::Eq, Op::Ne, Op::Lt, Op::Le, Op::Gt, Op::Ge];
    pub fn s(self) -> &'static str {
        match self {
            Op::Eq => "=",
            Op::Ne => "!=",
            Op::Lt => "<",
            Op::Le => "<=",
            Op::Gt => ">",
            Op::Ge => ">=",
        }
    }
    fn test(self, a: i64, b: i64) -> bool {
        match self {
            Op::Eq => a == b,
            Op::Ne => a != b,
            Op::Lt => a < b,
            Op::Le => a <= b,
            Op::Gt => a > b,
            Op::Ge => a >= b,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Operand {
    Int(IntE),
    Str(StrE),
    /// `i.next^h` as a reference (h >= 1)
    Ref(u8),
}

#[derive(Clone, Debug)]
pub enum Pred {
    Cmp(Op, IntE, IntE),
    /// `x IS NULL` (false) / `x IS NOT NULL` (true)
    IsNull(Operand, bool),
    StrEq(StrE, String, bool),
    Like(StrE, String, bool),
    In(IntE, Vec<i64>, bool),
    Between(IntE, i64, i64, bool),
    And(Box<Pred>, Box<Pred>),
    Or(Box<Pred>, Box<Pred>),
    Not(Box<Pred>),
}

fn path_oql(a: &str, h: u8, f: &str) -> String {
    format!("{a}.{}{f}", "next.".repeat(h as usize))
}

/// SQL: id of the row reached after `h` hops from alias row `a`.
fn sql_ref(a: &str, h: u8) -> String {
    if h == 0 {
        format!("{a}.id")
    } else {
        let inner = sql_ref(a, h - 1);
        format!("(SELECT t{h}.next_id FROM item t{h} WHERE t{h}.id = {inner})")
    }
}

fn sql_col(a: &str, h: u8, f: &str) -> String {
    if h == 0 {
        format!("{a}.{f}")
    } else {
        format!(
            "(SELECT c{h}.{f} FROM item c{h} WHERE c{h}.id = {})",
            sql_ref(a, h)
        )
    }
}

fn lit_oql(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}
fn lit_sql(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl IntE {
    pub fn oql(&self) -> String {
        self.oql_a("i")
    }
    pub fn oql_a(&self, a: &str) -> String {
        match self {
            IntE::Col(h, f) => path_oql(a, *h, f.name()),
            IntE::Lit(v) => {
                if *v < 0 {
                    format!("(0 - {})", -v)
                } else {
                    v.to_string()
                }
            }
            IntE::Bin(op, x, y) => format!("({} {} {})", x.oql_a(a), op, y.oql_a(a)),
            IntE::Len(s) => format!("length({})", s.oql_a(a)),
            IntE::Coalesce(x, y) => format!("COALESCE({}, {})", x.oql_a(a), y.oql_a(a)),
            IntE::NullIf(x, y) => format!("NULLIF({}, {})", x.oql_a(a), y.oql_a(a)),
            IntE::Case(p, x, y) => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                p.oql_a(a),
                x.oql_a(a),
                y.oql_a(a)
            ),
        }
    }
    pub fn sql_a(&self, a: &str) -> String {
        match self {
            IntE::Col(h, f) => sql_col(a, *h, f.name()),
            IntE::Lit(v) => {
                if *v < 0 {
                    format!("(0 - {})", -v)
                } else {
                    v.to_string()
                }
            }
            IntE::Bin(op, x, y) => format!("({} {} {})", x.sql_a(a), op, y.sql_a(a)),
            IntE::Len(s) => format!("length({})", s.sql_a(a)),
            IntE::Coalesce(x, y) => format!("COALESCE({}, {})", x.sql_a(a), y.sql_a(a)),
            IntE::NullIf(x, y) => format!("NULLIF({}, {})", x.sql_a(a), y.sql_a(a)),
            IntE::Case(p, x, y) => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                p.sql_a(a),
                x.sql_a(a),
                y.sql_a(a)
            ),
        }
    }
    pub fn eval(&self, m: &Model, row: usize) -> Option<i64> {
        match self {
            IntE::Col(h, f) => {
                let t = m.follow(row, *h)?;
                Some(match f {
                    IF::Qty => m.items[t].qty,
                    IF::Price => m.items[t].price,
                })
            }
            IntE::Lit(v) => Some(*v),
            IntE::Bin(op, x, y) => {
                let (a, b) = (x.eval(m, row)?, y.eval(m, row)?);
                match op {
                    '+' => Some(a.wrapping_add(b)),
                    '-' => Some(a.wrapping_sub(b)),
                    '*' => Some(a.wrapping_mul(b)),
                    _ => {
                        if b == 0 {
                            None
                        } else {
                            Some(a.wrapping_div(b))
                        }
                    }
                }
            }
            IntE::Len(s) => s.eval(m, row).map(|t| t.chars().count() as i64),
            IntE::Coalesce(x, y) => x.eval(m, row).or_else(|| y.eval(m, row)),
            IntE::NullIf(x, y) => {
                let a = x.eval(m, row)?;
                match y.eval(m, row) {
                    Some(b) if a == b => None,
                    _ => Some(a),
                }
            }
            IntE::Case(p, x, y) => {
                if p.eval(m, row) == Some(true) {
                    x.eval(m, row)
                } else {
                    y.eval(m, row)
                }
            }
        }
    }
    /// True when the expression can be NULL for a row whose own fields are set
    /// (it follows a path, divides, or uses NULLIF / a nullable string).
    pub fn nullable(&self) -> bool {
        match self {
            IntE::Col(h, _) => *h > 0,
            IntE::Lit(_) => false,
            IntE::Bin(op, x, y) => *op == '/' || x.nullable() || y.nullable(),
            IntE::Len(_) => true,
            IntE::Coalesce(x, y) => x.nullable() && y.nullable(),
            IntE::NullIf(..) => true,
            IntE::Case(_, x, y) => x.nullable() || y.nullable(),
        }
    }
}

impl StrE {
    pub fn oql_a(&self, a: &str) -> String {
        match self {
            StrE::Name(h) => format!("toString({})", path_oql(a, *h, "name")),
            StrE::Upper(s) => format!("upper({})", s.oql_a(a)),
            StrE::Lower(s) => format!("lower({})", s.oql_a(a)),
        }
    }
    pub fn sql_a(&self, a: &str) -> String {
        match self {
            StrE::Name(h) => sql_col(a, *h, "name"),
            StrE::Upper(s) => format!("upper({})", s.sql_a(a)),
            StrE::Lower(s) => format!("lower({})", s.sql_a(a)),
        }
    }
    pub fn eval(&self, m: &Model, row: usize) -> Option<String> {
        match self {
            StrE::Name(h) => {
                let t = m.follow(row, *h)?;
                m.items[t].name.clone()
            }
            StrE::Upper(s) => s.eval(m, row).map(|t| t.to_uppercase()),
            StrE::Lower(s) => s.eval(m, row).map(|t| t.to_lowercase()),
        }
    }
}

impl Operand {
    fn oql_a(&self, a: &str) -> String {
        match self {
            Operand::Int(e) => e.oql_a(a),
            Operand::Str(s) => s.oql_a(a),
            Operand::Ref(h) => path_oql(a, *h, "").trim_end_matches('.').to_string(),
        }
    }
    fn sql_a(&self, a: &str) -> String {
        match self {
            Operand::Int(e) => e.sql_a(a),
            Operand::Str(s) => s.sql_a(a),
            Operand::Ref(h) => sql_ref(a, *h),
        }
    }
    fn is_null(&self, m: &Model, row: usize) -> bool {
        match self {
            Operand::Int(e) => e.eval(m, row).is_none(),
            Operand::Str(s) => s.eval(m, row).is_none(),
            Operand::Ref(h) => m.follow(row, *h).is_none(),
        }
    }
}

/// SQL-style glob: `%` any sequence, `_` any single character.
pub fn like_match(text: &str, pat: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pat.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '%' {
            dp[i][0] = dp[i - 1][0];
        }
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '%' => dp[i - 1][j] || dp[i][j - 1],
                '_' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

pub fn and3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}
pub fn or3(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

impl Pred {
    pub fn oql(&self) -> String {
        self.oql_a("i")
    }
    pub fn oql_a(&self, a: &str) -> String {
        match self {
            Pred::Cmp(op, x, y) => format!("({} {} {})", guard(x.oql_a(a)), op.s(), y.oql_a(a)),
            Pred::IsNull(o, notnull) => format!(
                "({} IS {}NULL)",
                guard(o.oql_a(a)),
                if *notnull { "NOT " } else { "" }
            ),
            Pred::StrEq(s, l, neg) => format!(
                "({} {} {})",
                s.oql_a(a),
                if *neg { "!=" } else { "=" },
                lit_oql(l)
            ),
            Pred::Like(s, l, neg) => format!(
                "({} {}LIKE {})",
                s.oql_a(a),
                if *neg { "NOT " } else { "" },
                lit_oql(l)
            ),
            Pred::In(x, vs, neg) => format!(
                "({} {}IN ({}))",
                guard(x.oql_a(a)),
                if *neg { "NOT " } else { "" },
                vs.iter()
                    .map(|v| lit_int(*v))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Pred::Between(x, lo, hi, neg) => format!(
                "({} {}BETWEEN {} AND {})",
                guard(x.oql_a(a)),
                if *neg { "NOT " } else { "" },
                lit_int(*lo),
                lit_int(*hi)
            ),
            Pred::And(x, y) => format!("({} AND {})", x.oql_a(a), y.oql_a(a)),
            Pred::Or(x, y) => format!("({} OR {})", x.oql_a(a), y.oql_a(a)),
            Pred::Not(x) => format!("(NOT {})", x.oql_a(a)),
        }
    }
    pub fn sql_a(&self, a: &str) -> String {
        match self {
            Pred::Cmp(op, x, y) => format!("({} {} {})", x.sql_a(a), op.s(), y.sql_a(a)),
            Pred::IsNull(o, notnull) => format!(
                "({} IS {}NULL)",
                o.sql_a(a),
                if *notnull { "NOT " } else { "" }
            ),
            Pred::StrEq(s, l, neg) => format!(
                "({} {} {})",
                s.sql_a(a),
                if *neg { "!=" } else { "=" },
                lit_sql(l)
            ),
            Pred::Like(s, l, neg) => format!(
                "({} {}LIKE {})",
                s.sql_a(a),
                if *neg { "NOT " } else { "" },
                lit_sql(l)
            ),
            Pred::In(x, vs, neg) => format!(
                "({} {}IN ({}))",
                x.sql_a(a),
                if *neg { "NOT " } else { "" },
                vs.iter()
                    .map(|v| lit_int(*v))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Pred::Between(x, lo, hi, neg) => format!(
                "({} {}BETWEEN {} AND {})",
                x.sql_a(a),
                if *neg { "NOT " } else { "" },
                lit_int(*lo),
                lit_int(*hi)
            ),
            Pred::And(x, y) => format!("({} AND {})", x.sql_a(a), y.sql_a(a)),
            Pred::Or(x, y) => format!("({} OR {})", x.sql_a(a), y.sql_a(a)),
            Pred::Not(x) => format!("(NOT {})", x.sql_a(a)),
        }
    }
    pub fn eval(&self, m: &Model, row: usize) -> Option<bool> {
        match self {
            Pred::Cmp(op, x, y) => Some(op.test(x.eval(m, row)?, y.eval(m, row)?)),
            Pred::IsNull(o, notnull) => Some(o.is_null(m, row) != *notnull),
            Pred::StrEq(s, l, neg) => s.eval(m, row).map(|t| (t == *l) != *neg),
            Pred::Like(s, l, neg) => s.eval(m, row).map(|t| like_match(&t, l) != *neg),
            Pred::In(x, vs, neg) => x.eval(m, row).map(|v| vs.contains(&v) != *neg),
            Pred::Between(x, lo, hi, neg) => x.eval(m, row).map(|v| (v >= *lo && v <= *hi) != *neg),
            Pred::And(x, y) => and3(x.eval(m, row), y.eval(m, row)),
            Pred::Or(x, y) => or3(x.eval(m, row), y.eval(m, row)),
            Pred::Not(x) => x.eval(m, row).map(|b| !b),
        }
    }
    pub fn and(self, o: Pred) -> Pred {
        Pred::And(Box::new(self), Box::new(o))
    }
    pub fn or(self, o: Pred) -> Pred {
        Pred::Or(Box::new(self), Box::new(o))
    }
    pub fn not(self) -> Pred {
        Pred::Not(Box::new(self))
    }
}

/// Literal in a top-level position (IN list, BETWEEN bound): a plain `-3` (OQL does not
/// accept a parenthesised expression inside an IN list).
fn lit_int(v: i64) -> String {
    v.to_string()
}

/// OQL cannot start a comparison / IS NULL / IN / BETWEEN operand with `(` (it reads a
/// predicate group): prefix `0 + `, which keeps NULL semantics.
fn guard(s: String) -> String {
    if s.starts_with('(') {
        format!("0 + {s}")
    } else {
        s
    }
}

// ---------------------------------------------------------------- generator

pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        ((self.next() >> 11) % (n.max(1) as u64)) as usize
    }
    pub fn chance(&mut self, pct: usize) -> bool {
        self.below(100) < pct
    }
    pub fn pick<'a, T>(&mut self, s: &'a [T]) -> &'a T {
        &s[self.below(s.len())]
    }
}

pub struct Gen<'a> {
    pub r: Rng,
    pub m: &'a Model,
    ints: Vec<i64>,
    strs: Vec<String>,
    /// CASE expressions are only accepted in SELECT lists (not inside predicates)
    pub case_ok: bool,
}

impl<'a> Gen<'a> {
    pub fn new(seed: u64, m: &'a Model) -> Gen<'a> {
        let mut ints: Vec<i64> = m.items.iter().flat_map(|i| [i.qty, i.price]).collect();
        ints.extend([-3, -1, 0, 1, 2, 3, 5, 7, 10, 20]);
        ints.sort();
        ints.dedup();
        let mut strs: Vec<String> = m.items.iter().filter_map(|i| i.name.clone()).collect();
        strs.extend(["alpha", "beta", "zzz", ""].map(String::from));
        strs.sort();
        strs.dedup();
        Gen {
            r: Rng::new(seed),
            m,
            ints,
            strs,
            case_ok: false,
        }
    }

    pub fn hops(&mut self) -> u8 {
        *self.r.pick(&[0u8, 0, 0, 0, 1, 1, 1, 2, 2, 3])
    }
    pub fn small_lit(&mut self) -> i64 {
        let ints = self.ints.clone();
        if self.r.chance(70) {
            *self.r.pick(&ints)
        } else {
            self.r.below(25) as i64 - 4
        }
    }
    pub fn str_lit(&mut self) -> String {
        let s = self.strs.clone();
        self.r.pick(&s).clone()
    }
    pub fn field(&mut self) -> IF {
        if self.r.chance(65) {
            IF::Qty
        } else {
            IF::Price
        }
    }
    pub fn str_e(&mut self, d: u32) -> StrE {
        let base = StrE::Name(self.hops());
        if d > 0 && self.r.chance(25) {
            if self.r.chance(50) {
                StrE::Upper(Box::new(base))
            } else {
                StrE::Lower(Box::new(base))
            }
        } else {
            base
        }
    }
    pub fn int_e(&mut self, d: u32) -> IntE {
        let k = self.r.below(100);
        if d == 0 || k < 40 {
            if k % 5 == 0 {
                IntE::Lit(self.small_lit())
            } else {
                let h = self.hops();
                IntE::Col(h, self.field())
            }
        } else if k < 70 {
            let op = *self.r.pick(&['+', '-', '*', '+', '-']);
            let a = self.int_e(d - 1);
            let b = if self.r.chance(50) {
                IntE::Lit(self.r.below(7) as i64 - 2)
            } else {
                self.int_e(d - 1)
            };
            IntE::Bin(op, Box::new(a), Box::new(b))
        } else if k < 82 {
            // (`/` is float division in OQL, not an integer operation: not generated)
            let s = self.str_e(0);
            IntE::Len(Box::new(s))
        } else if k < 89 {
            let a = self.int_e(d - 1);
            IntE::Coalesce(Box::new(a), Box::new(IntE::Lit(self.small_lit())))
        } else if k < 94 {
            let a = self.int_e(d - 1);
            IntE::NullIf(Box::new(a), Box::new(IntE::Lit(self.small_lit())))
        } else if self.case_ok {
            let ok = std::mem::replace(&mut self.case_ok, false);
            let p = self.pred(0);
            let a = self.int_e(d - 1);
            let b = self.int_e(d - 1);
            self.case_ok = ok;
            IntE::Case(Box::new(p), Box::new(a), Box::new(b))
        } else {
            let h = self.hops();
            IntE::Col(h, self.field())
        }
    }
    pub fn leaf(&mut self) -> Pred {
        match self.r.below(14) {
            0..=3 => {
                let op = *self.r.pick(&Op::ALL);
                let a = self.int_e(1);
                let b = if self.r.chance(65) {
                    IntE::Lit(self.small_lit())
                } else {
                    self.int_e(1)
                };
                Pred::Cmp(op, a, b)
            }
            4 => {
                let h = 1 + self.r.below(3) as u8;
                Pred::IsNull(Operand::Ref(h), self.r.chance(40))
            }
            5 => {
                let h = self.hops();
                Pred::IsNull(Operand::Str(StrE::Name(h)), self.r.chance(40))
            }
            6 => {
                let e = self.int_e(1);
                Pred::IsNull(Operand::Int(e), self.r.chance(40))
            }
            7 | 8 => {
                let s = self.str_e(1);
                Pred::StrEq(s, self.str_lit(), self.r.chance(30))
            }
            9 | 10 => {
                let s = self.str_e(1);
                let pats = [
                    "a%", "%a", "%ph%", "_eta", "%", "al_ha", "%\u{e9}%", "x%", "%_x", "%e%",
                ];
                Pred::Like(s, self.r.pick(&pats).to_string(), self.r.chance(30))
            }
            11 => {
                let e = self.int_e(1);
                let n = 1 + self.r.below(3);
                let vs: Vec<i64> = (0..n).map(|_| self.small_lit()).collect();
                Pred::In(e, vs, self.r.chance(30))
            }
            _ => {
                let e = self.int_e(1);
                let (a, b) = (self.small_lit(), self.small_lit());
                Pred::Between(e, a.min(b), a.max(b), self.r.chance(30))
            }
        }
    }
    pub fn pred(&mut self, d: u32) -> Pred {
        if d == 0 || self.r.chance(35) {
            return self.leaf();
        }
        match self.r.below(5) {
            0 | 1 => {
                let (a, b) = (self.pred(d - 1), self.pred(d - 1));
                a.and(b)
            }
            2 | 3 => {
                let (a, b) = (self.pred(d - 1), self.pred(d - 1));
                a.or(b)
            }
            _ => self.pred(d - 1).not(),
        }
    }
}

// ---------------------------------------------------------------- display helpers

pub fn show_i(v: Option<i64>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "null".into())
}
pub fn show_s(v: &Option<String>) -> String {
    v.clone().unwrap_or_else(|| "null".into())
}
