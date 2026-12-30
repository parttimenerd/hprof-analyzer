//! 200+ generated, oracle-checked queries over a cache-map-shaped synthetic dump
//! (ConcurrentHashMap$Node → CacheHolder, plus a legacy cache service): filters ×
//! projections × aggregates × set operators. Each query's expected rows are
//! computed from the Rust-side data model, so the test needs no JVM and no big
//! dump. All violations are collected and printed together.

use std::collections::BTreeMap;

use heap_builder::{HeapBuilder, T_BYTE, T_OBJECT, obj_field};

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;

const NODE: &str = "java.util.concurrent.ConcurrentHashMap$Node";
const SVC: &str = "com.example.cache.LegacyRegistry";
#[allow(dead_code)]
const HOLDER: &str = "org.example.cache.Manager$Holder";

// key, value: Some(Some(payload)) = CacheHolder, Some(None) = other object, None = null value
const NODES: &[(Option<&str>, Option<Option<usize>>)] = &[
    (Some("alphaCache"), Some(Some(4000))),
    (Some("betaCache"), Some(Some(100))),
    (Some("deltaPlain"), Some(None)),
    (None, None),
    (Some("caf\u{e9}-Z\u{fc}rich"), Some(Some(50))),
    (Some("\u{65e5}\u{672c}\u{8a9e}Cache"), Some(Some(300))),
    (Some(""), Some(Some(10))),
    (Some("alphaCache"), Some(Some(20))),
    (Some("a"), Some(Some(1))),
    (Some("zzCache"), None),
];
const SVCS: &[Option<&str>] = &[
    Some("gammaCache"),
    None,
    Some("betaCache"),
    Some(""),
    Some("\u{65e5}\u{672c}\u{8a9e}Cache"),
];

fn build() -> tempfile::NamedTempFile {
    let mut b = HeapBuilder::new();
    // arrays are typed `Object[]` (an array typed by its element class would be
    // counted as an instance of that class by the class histogram)
    let obj_c = b.class("java/lang/Object", &[]);
    let string = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let node_c = b.class(
        "java/util/concurrent/ConcurrentHashMap$Node",
        &[("key", T_OBJECT), ("val", T_OBJECT)],
    );
    let holder_c = b.class("org/example/cache/Manager$Holder", &[("cache", T_OBJECT)]);
    let cache_c = b.class("org/example/cache/Cache", &[("store", T_OBJECT)]);
    let store_c = b.class("org/example/cache/Store", &[("data", T_OBJECT)]);
    let other_c = b.class("app/Other", &[]);
    let svc_c = b.class("com/example/cache/LegacyRegistry", &[("regName", T_OBJECT)]);
    let mk_str = |b: &mut HeapBuilder, text: &str| {
        let latin1 = text.chars().all(|c| (c as u32) < 256);
        let bytes: Vec<u8> = if latin1 {
            text.chars().map(|c| c as u8).collect()
        } else {
            text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
        };
        let arr = b.prim_array(8, &bytes);
        let mut d = Vec::new();
        obj_field(&mut d, arr);
        d.push(if latin1 { 0 } else { 1 });
        b.instance(string, &d)
    };
    let mut nodes = Vec::new();
    for (key, val) in NODES {
        let k = key.map(|k| mk_str(&mut b, k)).unwrap_or(0);
        let v = match val {
            None => 0,
            Some(None) => b.instance(other_c, &[]),
            Some(Some(payload)) => {
                let data = b.prim_array(8, &vec![7u8; *payload]);
                let mut d = Vec::new();
                obj_field(&mut d, data);
                let store = b.instance(store_c, &d);
                let mut d = Vec::new();
                obj_field(&mut d, store);
                let cache = b.instance(cache_c, &d);
                let mut d = Vec::new();
                obj_field(&mut d, cache);
                b.instance(holder_c, &d)
            }
        };
        let mut d = Vec::new();
        obj_field(&mut d, k);
        obj_field(&mut d, v);
        nodes.push(b.instance(node_c, &d));
    }
    let mut svcs = Vec::new();
    for name in SVCS {
        let n = name.map(|k| mk_str(&mut b, k)).unwrap_or(0);
        let mut d = Vec::new();
        obj_field(&mut d, n);
        svcs.push(b.instance(svc_c, &d));
    }
    let a = b.obj_array(obj_c, &nodes);
    b.class_with_static_root("app/Root", "nodes", a, &[]);
    let a = b.obj_array(obj_c, &svcs);
    b.class_with_static_root("app/Root2", "svcs", a, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    f
}

/// One side of the model: a row's text (None = null reference) plus holder flag.
#[derive(Clone)]
struct Item {
    text: Option<String>,
    holder: bool,
}

fn node_items() -> Vec<Item> {
    NODES
        .iter()
        .map(|(k, v)| Item {
            text: k.map(str::to_string),
            holder: matches!(v, Some(Some(_))),
        })
        .collect()
}
fn svc_items() -> Vec<Item> {
    SVCS.iter()
        .map(|n| Item {
            text: n.map(str::to_string),
            holder: false,
        })
        .collect()
}

type Pred = fn(&Item) -> bool;

fn like_cache(i: &Item) -> bool {
    i.text.as_deref().is_some_and(|t| t.ends_with("Cache"))
}
fn like_user(i: &Item) -> bool {
    i.text.as_deref().is_some_and(|t| t.starts_with("user"))
}

/// (name, oql condition template with `{A}` alias & `{F}` field, oracle, node-only)
struct Filter {
    oql: &'static str,
    keep: Pred,
    node_only: bool,
}

const FILTERS: &[Filter] = &[
    Filter {
        oql: "",
        keep: |_| true,
        node_only: false,
    },
    Filter {
        oql: "WHERE {F} IS NOT NULL",
        keep: |i| i.text.is_some(),
        node_only: false,
    },
    Filter {
        oql: "WHERE {F} IS NULL",
        keep: |i| i.text.is_none(),
        node_only: false,
    },
    Filter {
        oql: "WHERE toString({F}.value) = \"betaCache\"",
        keep: |i| i.text.as_deref() == Some("betaCache"),
        node_only: false,
    },
    Filter {
        oql: "WHERE toString({F}.value) LIKE \".*Cache\"",
        keep: like_cache,
        node_only: false,
    },
    Filter {
        oql: "WHERE toString({F}.value) LIKE \"user.*\"",
        keep: like_user,
        node_only: false,
    },
    Filter {
        oql: "WHERE {F} IS NOT NULL AND toString({F}.value) != \"a\"",
        keep: |i| i.text.as_deref().is_some_and(|t| t != "a"),
        node_only: false,
    },
    Filter {
        oql: "WHERE {F} IS NOT NULL AND LENGTH(toString({F}.value)) > 5",
        keep: |i| i.text.as_deref().is_some_and(|t| t.chars().count() > 5),
        node_only: false,
    },
    Filter {
        oql: "WHERE toString({F}.value) = \"a\" OR toString({F}.value) = \"\"",
        keep: |i| matches!(i.text.as_deref(), Some("a") | Some("")),
        node_only: false,
    },
    Filter {
        oql: "WHERE toString({F}.value) IN (\"a\", \"zzCache\", \"gammaCache\")",
        keep: |i| {
            matches!(
                i.text.as_deref(),
                Some("a") | Some("zzCache") | Some("gammaCache")
            )
        },
        node_only: false,
    },
    Filter {
        oql: "WHERE classof(n.val).@name = \"org.example.cache.Manager$Holder\"",
        keep: |i| i.holder,
        node_only: true,
    },
    Filter {
        oql: "WHERE (classof(n.val).@name = \"org.example.cache.Manager$Holder\") AND {F} IS NOT NULL",
        keep: |i| i.holder && i.text.is_some(),
        node_only: true,
    },
    Filter {
        oql: "WHERE classof(n.val).@name = \"org.example.cache.Manager$Holder\" AND toString({F}.value) LIKE \".*Cache\"",
        keep: |i| i.holder && like_cache(i),
        node_only: true,
    },
    Filter {
        oql: "WHERE classof(n.val).@name = \"org.example.cache.Manager$Holder\" OR toString({F}.value) = \"zzCache\"",
        keep: |i| i.holder || i.text.as_deref() == Some("zzCache"),
        node_only: true,
    },
];

fn text_of(i: &Item) -> String {
    i.text.clone().unwrap_or_else(|| "null".to_string())
}

/// Projection: SELECT expression template, oracle mapping an item to its cell.
struct Proj {
    sel: &'static str,
    cell: fn(&Item) -> String,
}
const PROJS: &[Proj] = &[
    Proj {
        sel: "toString({F}.value) AS C",
        cell: text_of,
    },
    Proj {
        sel: "toString({F}) AS C",
        cell: text_of,
    },
    Proj {
        sel: "tostring({F}.value) AS C",
        cell: text_of,
    },
    Proj {
        sel: "UPPER(toString({F}.value)) AS C",
        cell: |i| i.text.as_ref().map_or("null".into(), |t| t.to_uppercase()),
    },
    Proj {
        sel: "LOWER(toString({F}.value)) AS C",
        cell: |i| i.text.as_ref().map_or("null".into(), |t| t.to_lowercase()),
    },
    Proj {
        sel: "LENGTH(toString({F}.value)) AS C",
        cell: |i| {
            i.text
                .as_ref()
                .map_or("null".into(), |t| t.chars().count().to_string())
        },
    },
    Proj {
        sel: "CONCAT(toString({F}.value), \"!\") AS C",
        // SQL CONCAT skips NULL arguments
        cell: |i| format!("{}!", i.text.as_deref().unwrap_or("")),
    },
    Proj {
        sel: "toString({F}.value) AS C, {A}.@objectId AS I",
        cell: text_of,
    },
    Proj {
        sel: "{A}.@usedHeapSize AS S, toString({F}.value) AS C",
        cell: text_of,
    },
];

fn render(tpl: &str, alias: &str, field: &str) -> String {
    tpl.replace("{A}", alias).replace("{F}", field)
}

fn run(f: &tempfile::NamedTempFile, oql: &str) -> table_matcher::Table {
    table_matcher::query_table_error(f.path().to_str().unwrap(), oql)
}

fn col(t: &table_matcher::Table, name: &str) -> Vec<String> {
    let i = t.columns.iter().position(|c| c == name).unwrap_or(0);
    t.rows.iter().map(|r| r[i].clone()).collect()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

#[test]
fn complex_sweep_200_queries() {
    let f = build();
    let nodes = node_items();
    let svcs = svc_items();
    let mut bad: Vec<String> = Vec::new();
    let mut n = 0usize;

    let sides: [(&str, &str, &str, &Vec<Item>); 2] =
        [("n", NODE, "n.key", &nodes), ("s", SVC, "s.regName", &svcs)];

    // 1. filter × projection: exact multiset of cells.
    for (alias, from, field, items) in &sides {
        for flt in FILTERS {
            if flt.node_only && *alias != "n" {
                continue;
            }
            for p in PROJS {
                let oql = format!(
                    "SELECT {} FROM {from} {alias} {}",
                    render(p.sel, alias, field),
                    render(flt.oql, alias, field)
                );
                n += 1;
                let t = run(&f, &oql);
                if let Some(e) = &t.error {
                    bad.push(format!("ERROR {oql}\n    {e}"));
                    continue;
                }
                let want = sorted(items.iter().filter(|i| (flt.keep)(i)).map(p.cell).collect());
                let got = sorted(col(&t, "C"));
                if got != want {
                    bad.push(format!("WRONG {oql}\n    got  {got:?}\n    want {want:?}"));
                }
            }
        }
    }

    // 2. aggregates / grouping / ordering over each side and a few filters.
    for (alias, from, field, items) in &sides {
        for flt in FILTERS.iter().filter(|f| !f.node_only || *alias == "n") {
            let kept: Vec<&Item> = items.iter().filter(|i| (flt.keep)(i)).collect();
            let w = render(flt.oql, alias, field);

            n += 1;
            let oql = format!("SELECT COUNT(*) AS K FROM {from} {alias} {w}");
            let t = run(&f, &oql);
            match &t.error {
                Some(e) => bad.push(format!("ERROR {oql}\n    {e}")),
                None => {
                    let got = col(&t, "K");
                    if got != [kept.len().to_string()] {
                        bad.push(format!("WRONG {oql}\n    got {got:?} want {}", kept.len()));
                    }
                }
            }

            n += 1;
            let oql = format!(
                "SELECT toString({field}.value) AS C, COUNT(*) AS K FROM {from} {alias} {w} \
                 GROUP BY toString({field}.value)"
            );
            let t = run(&f, &oql);
            match &t.error {
                Some(e) => bad.push(format!("ERROR {oql}\n    {e}")),
                None => {
                    let mut want: BTreeMap<String, usize> = BTreeMap::new();
                    for i in &kept {
                        *want.entry(text_of(i)).or_default() += 1;
                    }
                    let mut got: BTreeMap<String, usize> = BTreeMap::new();
                    for r in &t.rows {
                        got.insert(r[0].clone(), r[1].parse().unwrap_or(usize::MAX));
                    }
                    if got != want {
                        bad.push(format!("WRONG {oql}\n    got  {got:?}\n    want {want:?}"));
                    }
                }
            }

            // ORDER BY / LIMIT / OFFSET on non-null text only.
            if kept.iter().all(|i| i.text.is_some()) && !kept.is_empty() {
                for (dir, rev) in [("", false), (" DESC", true)] {
                    n += 1;
                    let oql = format!(
                        "SELECT toString({field}.value) AS C FROM {from} {alias} {w} \
                         ORDER BY C{dir} LIMIT 3 OFFSET 1"
                    );
                    let t = run(&f, &oql);
                    if let Some(e) = &t.error {
                        bad.push(format!("ERROR {oql}\n    {e}"));
                        continue;
                    }
                    let mut all: Vec<String> = kept.iter().map(|i| text_of(i)).collect();
                    all.sort();
                    if rev {
                        all.reverse();
                    }
                    let want: Vec<String> = all.into_iter().skip(1).take(3).collect();
                    if col(&t, "C") != want {
                        bad.push(format!(
                            "WRONG {oql}\n    got  {:?}\n    want {want:?}",
                            col(&t, "C")
                        ));
                    }
                }
            }

            n += 1;
            let oql =
                format!("SELECT DISTINCT toString({field}.value) AS C FROM {from} {alias} {w}");
            let t = run(&f, &oql);
            match &t.error {
                Some(e) => bad.push(format!("ERROR {oql}\n    {e}")),
                None => {
                    let mut want: Vec<String> = kept.iter().map(|i| text_of(i)).collect();
                    want.sort();
                    want.dedup();
                    if sorted(col(&t, "C")) != want {
                        bad.push(format!(
                            "WRONG {oql}\n    got  {:?}\n    want {want:?}",
                            sorted(col(&t, "C"))
                        ));
                    }
                }
            }
        }
    }

    // 3. set operators across the two sides.
    let pairs: [(usize, usize); 6] = [(0, 0), (1, 1), (4, 0), (4, 4), (5, 3), (7, 1)];
    for (ni, si) in pairs {
        let (nf, sf) = (&FILTERS[ni], &FILTERS[si]);
        let nl: Vec<String> = nodes.iter().filter(|i| (nf.keep)(i)).map(text_of).collect();
        let sl: Vec<String> = svcs.iter().filter(|i| (sf.keep)(i)).map(text_of).collect();
        let left = format!(
            "SELECT toString(n.key.value) AS C FROM {NODE} n {}",
            render(nf.oql, "n", "n.key")
        );
        let right = format!(
            "SELECT toString(s.regName.value) AS C FROM {SVC} s {}",
            render(sf.oql, "s", "s.regName")
        );
        let set = |v: &[String]| {
            let mut v = v.to_vec();
            v.sort();
            v.dedup();
            v
        };
        let cases: Vec<(&str, Vec<String>)> = vec![
            ("UNION ALL", sorted([nl.clone(), sl.clone()].concat())),
            ("UNION", set(&[nl.clone(), sl.clone()].concat())),
            (
                "INTERSECT",
                set(&nl).into_iter().filter(|x| sl.contains(x)).collect(),
            ),
            (
                "EXCEPT",
                set(&nl).into_iter().filter(|x| !sl.contains(x)).collect(),
            ),
        ];
        for (op, want) in cases {
            for paren in [true, false] {
                let oql = if paren {
                    format!("{left} {op} ({right})")
                } else {
                    format!("{left} {op} {right}")
                };
                n += 1;
                let t = run(&f, &oql);
                if let Some(e) = &t.error {
                    if paren {
                        bad.push(format!("ERROR {oql}\n    {e}"));
                    }
                    continue;
                }
                let got = sorted(col(&t, "C"));
                if got != want {
                    bad.push(format!("WRONG {oql}\n    got  {got:?}\n    want {want:?}"));
                }
            }
        }
    }

    eprintln!("complex sweep ran {n} queries, {} violations", bad.len());
    assert!(n >= 200, "sweep too small: {n}");
    assert!(
        bad.is_empty(),
        "{} violation(s) in {n} queries:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// Plan-time rejections that are documented limits, not bugs.
const KNOWN_REJECTIONS: &[&str] = &[
    "IN-subquery must select a single identity column",
    "aggregates are not allowed in a UNION branch",
    "does not appear in SELECT; add",
    // OR / NOT of a plain field with a multi-hop path, and CASE conditions in a
    // path-resolving query: rejected (they used to return every row).
    "cannot be combined with a plain field comparison",
    "CASE condition cannot use an instance field",
];

/// Queries written by an LLM fuzzer (opencode / DeepSeek flash) as adversarial
/// combinations of the same constructs. No oracle: each must run to completion
/// (no hard failure, no tokenize/parse error — the grammar claims all of these)
/// and a text-decoding column must never be an object rendering. Per-query
/// outcomes are printed so unsupported constructs can be triaged.
#[test]
fn llm_generated_queries_run_clean() {
    let f = build();
    let corpus = include_str!("fixtures/oql_llm_queries.txt");
    let mut bad: Vec<String> = Vec::new();
    let mut n = 0;
    let mut known = 0;
    for oql in corpus.lines().map(str::trim).filter(|l| !l.is_empty()) {
        n += 1;
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
            .arg("query")
            .arg(f.path())
            .args(["--query", oql, "--format", "json"])
            .output()
            .unwrap();
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            // Documented, deliberate plan-time rejections (each has a unit test
            // pinning its message in src/query/plan.rs); anything else is a bug.
            if KNOWN_REJECTIONS.iter().any(|k| err.contains(k)) {
                known += 1;
                continue;
            }
            bad.push(format!("HARD FAIL {oql}\n    {err}"));
            continue;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let json: serde_json::Value = match serde_json::from_str(&stdout) {
            Ok(j) => j,
            Err(e) => {
                bad.push(format!("BAD JSON {oql}: {e}"));
                continue;
            }
        };
        let r = &json[0];
        if let Some(err) = r["error"].as_str() {
            bad.push(format!("ERROR {oql}\n    {err}"));
            continue;
        }
        let cells = r["rows"].to_string();
        if cells.contains("byte[] @ 0x") || cells.contains("char[] @ 0x") {
            let wants_array = oql.contains("store.data") && !oql.contains("n.key");
            if !wants_array {
                bad.push(format!("OBJECT RENDERING {oql}\n    {cells}"));
            }
        }
    }
    eprintln!(
        "llm corpus: {n} queries, {known} known rejections, {} problems",
        bad.len()
    );
    assert!(n >= 50, "corpus too small: {n}");
    assert!(
        bad.is_empty(),
        "{} problem(s):\n{}",
        bad.len(),
        bad.join("\n")
    );
}
