//! Reported query (cache sizes UNION a legacy cache service), run verbatim
//! against a synthetic dump shaped like the report. Regression for
//! `toString(n.key.value)` (the String's backing array) projecting NULL /
//! `byte[] @ 0x...` instead of the text, alone and inside a UNION.

use heap_builder::{HeapBuilder, T_BYTE, T_OBJECT, obj_field};

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;
use table_matcher::query_table;

const REPORTED_QUERY: &str = r#"SELECT toString(n.key.value) as KIND,
      n.val.cache.store.@retainedHeapSize as SIZE
FROM java.util.concurrent.ConcurrentHashMap$Node n
WHERE (classof(n.val).@name = "org.example.cache.Manager$Holder")
UNION
  (SELECT toString(s.regName.value) as KIND,
         s.@retainedHeapSize as SIZE
  FROM com.example.cache.LegacyRegistry s)"#;

/// `coder` 0 = Latin-1 `byte[]` (JDK 9+); `None` = JDK 8 `char[]` (UTF-16BE, no coder).
struct Mk {
    jdk8: bool,
    /// Unrelated Strings allocated BEFORE everything else (heap order): a real
    /// dump has millions, which overflows the 500k scan-time String capture.
    filler: usize,
    /// Extra CacheHolder entries `bulkCache<i>` (a real cache map has thousands).
    extra_nodes: usize,
    /// Extra LegacyRegistry whose regName is a *different String
    /// instance sharing the backing array* of `alphaCache` (JVM string dedup).
    share_array: bool,
    /// Unrelated `java.util.HashMap$Node`-like objects (fields `key`, `value`) ahead
    /// of everything else. Reference-path capture is by field NAME across all
    /// classes, so these flood the shared edge table (a real dump has hundreds of
    /// millions of them) and starve the queried objects of their edges.
    flood: usize,
}

impl Mk {
    const fn plain(jdk8: bool) -> Self {
        Mk {
            jdk8,
            filler: 0,
            extra_nodes: 0,
            share_array: false,
            flood: 0,
        }
    }
}

fn build(m: &Mk) -> tempfile::NamedTempFile {
    let mut b = HeapBuilder::new();
    // arrays are typed `Object[]` (an array typed by its element class would be
    // counted as an instance of that class by the class histogram)
    let obj_c = b.class("java/lang/Object", &[]);
    let string = if m.jdk8 {
        b.class("java/lang/String", &[("value", T_OBJECT)])
    } else {
        b.class(
            "java/lang/String",
            &[("value", T_OBJECT), ("coder", T_BYTE)],
        )
    };
    let node_c = b.class(
        "java/util/concurrent/ConcurrentHashMap$Node",
        &[("key", T_OBJECT), ("val", T_OBJECT)],
    );
    let holder_c = b.class("org/example/cache/Manager$Holder", &[("cache", T_OBJECT)]);
    let cache_c = b.class("org/example/cache/Cache", &[("store", T_OBJECT)]);
    let store_c = b.class("org/example/cache/Store", &[("data", T_OBJECT)]);
    let other_c = b.class("app/Other", &[]);
    let svc_c = b.class("com/example/cache/LegacyRegistry", &[("regName", T_OBJECT)]);

    let last_arr = std::cell::Cell::new(0u64);
    let mk_str = |b: &mut HeapBuilder, text: &str| {
        let mut d = Vec::new();
        if m.jdk8 {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
            let arr = b.prim_array(5, &bytes);
            last_arr.set(arr);
            obj_field(&mut d, arr);
        } else {
            let arr = b.prim_array(8, text.as_bytes());
            last_arr.set(arr);
            obj_field(&mut d, arr);
            d.push(0);
        }
        b.instance(string, &d)
    };
    let mk_node = |b: &mut HeapBuilder, key: u64, val: u64| {
        let mut d = Vec::new();
        obj_field(&mut d, key);
        obj_field(&mut d, val);
        b.instance(node_c, &d)
    };
    let mk_cache = |b: &mut HeapBuilder, payload: usize| {
        let data = b.prim_array(8, &vec![7u8; payload]);
        let mut d = Vec::new();
        obj_field(&mut d, data);
        let store = b.instance(store_c, &d);
        let mut d = Vec::new();
        obj_field(&mut d, store);
        let cache = b.instance(cache_c, &d);
        let mut d = Vec::new();
        obj_field(&mut d, cache);
        b.instance(holder_c, &d)
    };

    if m.flood > 0 {
        let hm_node = b.class(
            "java/util/HashMap$Node",
            &[("key", T_OBJECT), ("value", T_OBJECT)],
        );
        let shared = b.instance(other_c, &[]);
        let mut d = Vec::new();
        obj_field(&mut d, shared);
        obj_field(&mut d, shared);
        let flood: Vec<u64> = (0..m.flood).map(|_| b.instance(hm_node, &d)).collect();
        let farr = b.obj_array(obj_c, &flood);
        b.class_with_static_root("app/Flood", "all", farr, &[]);
    }
    if m.filler > 0 {
        // Filler Strings (all sharing one array) come first in heap order.
        let shared = b.prim_array(8, b"filler");
        let mut d = Vec::new();
        obj_field(&mut d, shared);
        if !m.jdk8 {
            d.push(0);
        }
        let fillers: Vec<u64> = (0..m.filler).map(|_| b.instance(string, &d)).collect();
        let farr = b.obj_array(obj_c, &fillers);
        b.class_with_static_root("app/Fillers", "all", farr, &[]);
    }
    let k1 = mk_str(&mut b, "alphaCache");
    let k1_arr = last_arr.get();
    let k2 = mk_str(&mut b, "betaCache");
    let k3 = mk_str(&mut b, "deltaPlain");
    let h1 = mk_cache(&mut b, 4000);
    let h2 = mk_cache(&mut b, 100);
    let other = b.instance(other_c, &[]);
    let n1 = mk_node(&mut b, k1, h1);
    let n2 = mk_node(&mut b, k2, h2);
    let n3 = mk_node(&mut b, k3, other); // filtered out by classof(n.val)
    let n4 = mk_node(&mut b, 0, 0); // null key / null val: filtered out
    let mut all_nodes = vec![n1, n2, n3, n4];
    for i in 0..m.extra_nodes {
        let k = mk_str(&mut b, &format!("bulkCache{i}"));
        let h = mk_cache(&mut b, 64 + (i % 7));
        all_nodes.push(mk_node(&mut b, k, h));
    }

    let svc_name = mk_str(&mut b, "gammaCache");
    let mut d = Vec::new();
    obj_field(&mut d, svc_name);
    let svc = b.instance(svc_c, &d);
    let svc_null = {
        let mut d = Vec::new();
        obj_field(&mut d, 0);
        b.instance(svc_c, &d)
    };

    let arr = b.obj_array(obj_c, &all_nodes);
    b.class_with_static_root("app/Root", "nodes", arr, &[]);
    let mut svcs = vec![svc, svc_null];
    if m.share_array {
        // Second String instance over the SAME backing array as `k1`.
        let mut d = Vec::new();
        obj_field(&mut d, k1_arr);
        if !m.jdk8 {
            d.push(0);
        }
        let dup = b.instance(string, &d);
        let mut d = Vec::new();
        obj_field(&mut d, dup);
        svcs.push(b.instance(svc_c, &d));
    }
    let arr2 = b.obj_array(obj_c, &svcs);
    b.class_with_static_root("app/Root2", "svcs", arr2, &[]);

    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    f
}

const OLD_STRING_CAP: [&str; 2] = ["--string-values-cap", "500000"];

fn rows(f: &tempfile::NamedTempFile, oql: &str) -> Vec<Vec<String>> {
    let mut r = query_table(f.path().to_str().unwrap(), oql).rows;
    r.sort();
    r
}

fn rows_args(f: &tempfile::NamedTempFile, extra: &[&str], oql: &str) -> Vec<Vec<String>> {
    let mut r = table_matcher::query_table_args(f.path().to_str().unwrap(), extra, oql).rows;
    r.sort();
    r
}

fn check_reported(m: &Mk) {
    check_reported_with(m, &[]);
}

/// Run the reported query with extra CLI args (e.g. an explicit capture cap).
fn check_reported_with(m: &Mk, extra: &[&str]) {
    let f = build(m);
    let r = rows_args(&f, extra, REPORTED_QUERY);
    let mut want: Vec<String> = vec![
        "alphaCache".into(),
        "betaCache".into(),
        "gammaCache".into(),
        "null".into(),
    ];
    for i in 0..m.extra_nodes {
        want.push(format!("bulkCache{i}"));
    }
    if m.share_array {
        want.push("alphaCache".into()); // dedup'd String sharing alphaCache's array
    }
    want.sort();
    let names: Vec<String> = r.iter().map(|x| x[0].clone()).collect();
    assert_eq!(
        names, want,
        "KIND column must hold the decoded names (null only for the null regName)"
    );
    for row in &r {
        let size: i64 = row[1].replace(',', "").parse().unwrap_or_else(|_| {
            panic!("SIZE must be numeric, got {:?}", row[1]);
        });
        assert!(size > 0, "size {:?} for {:?}", row[1], row[0]);
    }
    // The bigger payload retains more than the smaller one.
    // (a dedup'd String can make the same name appear on two rows: take the largest)
    let size_of = |n: &str| -> i64 {
        r.iter()
            .filter(|x| x[0] == n)
            .map(|x| x[1].replace(',', "").parse::<i64>().unwrap())
            .max()
            .unwrap()
    };
    assert!(size_of("alphaCache") > size_of("betaCache"));
}

#[test]
fn reported_query_verbatim_jdk9_byte_array() {
    check_reported(&Mk::plain(false));
}

#[test]
fn reported_query_verbatim_jdk8_char_array() {
    check_reported(&Mk::plain(true));
}

/// Real dumps have millions of Strings, overflowing the 500k scan-time capture;
/// the verbatim query must still decode every name.
#[test]
fn reported_query_after_string_capture_overflow() {
    let mk = || Mk {
        jdk8: false,
        filler: 500_050,
        extra_nodes: 0,
        share_array: false,
        flood: 0,
    };
    check_reported(&mk()); // default: unlimited, no overflow
    check_reported_with(&mk(), &OLD_STRING_CAP); // finite cap: overflow recovery
}

#[test]
fn reported_query_after_overflow_jdk8() {
    let mk = || Mk {
        jdk8: true,
        filler: 500_050,
        extra_nodes: 0,
        share_array: false,
        flood: 0,
    };
    check_reported(&mk()); // default: unlimited, no overflow
    check_reported_with(&mk(), &OLD_STRING_CAP); // finite cap: overflow recovery
}

/// Fillers interleaved with many cache entries AND a dedup'd (array-sharing) String.
#[test]
fn reported_query_overflow_many_entries_shared_array() {
    let mk = || Mk {
        jdk8: false,
        filler: 500_050,
        extra_nodes: 300,
        share_array: true,
        flood: 0,
    };
    check_reported(&mk()); // default: unlimited, no overflow
    check_reported_with(&mk(), &OLD_STRING_CAP); // finite cap: overflow recovery
}

/// Many entries and a shared array, but no overflow.
#[test]
fn reported_query_many_entries_shared_array() {
    check_reported(&Mk {
        jdk8: false,
        filler: 0,
        extra_nodes: 300,
        share_array: true,
        flood: 0,
    });
}

/// A finite `--refwalk-edge-cap` that gets exceeded must never fail silently: the
/// result is flagged truncated (the edge table is first-come in heap order, so
/// later paths read `null`).
#[test]
fn explicit_refwalk_edge_cap_overflow_is_flagged() {
    let f = build(&Mk {
        jdk8: false,
        filler: 0,
        extra_nodes: 0,
        share_array: false,
        flood: 20_000,
    });
    let t = table_matcher::query_table_args(
        f.path().to_str().unwrap(),
        &["--refwalk-edge-cap", "2"],
        REPORTED_QUERY,
    );
    assert!(
        t.truncated || t.note.is_some(),
        "an exceeded edge cap must be reported, not silent: truncated={} note={:?} rows={:?}",
        t.truncated,
        t.note,
        t.rows
    );
}

/// Scoped capture records a path's edges only from the objects the path walks,
/// so 20k unrelated `HashMap$Node`s do not count against a small cap: the same
/// rows come back, and nothing is flagged truncated.
#[test]
fn scoped_capture_ignores_unrelated_flood_under_a_small_cap() {
    let f = build(&Mk {
        jdk8: false,
        filler: 0,
        extra_nodes: 0,
        share_array: false,
        flood: 20_000,
    });
    let path = f.path().to_str().unwrap();
    let uncapped = table_matcher::query_table_args(path, &[], REPORTED_QUERY);
    let capped =
        table_matcher::query_table_args(path, &["--refwalk-edge-cap", "1000"], REPORTED_QUERY);
    assert!(
        !capped.truncated && capped.note.is_none(),
        "{:?}",
        capped.note
    );
    let (mut a, mut b) = (uncapped.rows.clone(), capped.rows.clone());
    a.sort();
    b.sort();
    assert_eq!(a, b);
}

/// Unrelated `key`/`value` objects ahead of the queried ones must not starve it
/// (default: unlimited cap).
#[test]
fn reported_query_after_unrelated_key_value_objects() {
    check_reported(&Mk {
        jdk8: false,
        filler: 0,
        extra_nodes: 50,
        share_array: true,
        flood: 200_000,
    });
}

/// THE reported symptom: text column `null` while sizes are fine. 2.6M unrelated
/// `HashMap$Node`s (5.2M `key`/`value` edges) exceed the 5M reference-edge cap.
/// Heavy (~150 MB synthetic dump): run with `cargo test -- --ignored`.
#[test]
#[ignore = "heavy: builds a ~150 MB synthetic dump"]
fn reported_query_after_refwalk_edge_flood() {
    check_reported(&Mk {
        jdk8: false,
        filler: 0,
        extra_nodes: 0,
        share_array: false,
        flood: 2_600_000,
    });
}

#[test]
fn reported_query_branches_alone() {
    let f = build(&Mk::plain(false));
    let r = rows(
        &f,
        r#"SELECT toString(n.key.value) AS T FROM java.util.concurrent.ConcurrentHashMap$Node n
           WHERE classof(n.val).@name = "org.example.cache.Manager$Holder""#,
    );
    assert_eq!(r, [["alphaCache"], ["betaCache"]]);
    let r = rows(
        &f,
        "SELECT toString(s.regName.value) AS T FROM com.example.cache.LegacyRegistry s",
    );
    assert_eq!(r, [["gammaCache"], ["null"]]);
}

/// `toString(x.f)` (the String) and `toString(x.f.value)` (its array) agree, and
/// UNION / UNION ALL / column order variants keep the text.
#[test]
fn string_and_array_forms_agree_and_union_variants() {
    let f = build(&Mk::plain(false));
    let svc = "com.example.cache.LegacyRegistry";
    let a = rows(&f, &format!("SELECT toString(s.regName) FROM {svc} s"));
    let b = rows(
        &f,
        &format!("SELECT toString(s.regName.value) FROM {svc} s"),
    );
    assert_eq!(a, b);
    for u in ["UNION", "UNION ALL"] {
        let r = rows(
            &f,
            &format!(
                "SELECT toString(s.regName.value) AS C, s.@retainedHeapSize AS S FROM {svc} s \
                 {u} (SELECT toString(n.key.value) AS C, n.@retainedHeapSize AS S \
                 FROM java.util.concurrent.ConcurrentHashMap$Node n WHERE n.key IS NOT NULL)"
            ),
        );
        let names: Vec<&str> = r.iter().map(|x| x[0].as_str()).collect();
        assert!(names.contains(&"gammaCache"), "{u}: {r:?}");
        assert!(names.contains(&"alphaCache"), "{u}: {r:?}");
        assert!(
            !names
                .iter()
                .any(|n| n.contains("byte[]") || n.contains("@ 0x")),
            "{u}: {r:?}"
        );
    }
}

// ───────────────────────────── query sweep ─────────────────────────────
//
// ~150 generated queries around the reported's shape. Every query must succeed
// and obey the invariants below; all violations are collected and reported
// together so one run shows every bug, not just the first.

const NODE: &str = "java.util.concurrent.ConcurrentHashMap$Node";
const SVC: &str = "com.example.cache.LegacyRegistry";
const HOLDER_FILTER: &str = r#"classof(n.val).@name = "org.example.cache.Manager$Holder""#;
const NAMES: [&str; 4] = ["gammaCache", "betaCache", "alphaCache", "deltaPlain"];

fn is_clean_text(c: &str) -> bool {
    NAMES.contains(&c) || c == "null" || c.is_empty()
}

fn run_soft(f: &tempfile::NamedTempFile, oql: &str) -> table_matcher::Table {
    table_matcher::query_table_error(f.path().to_str().unwrap(), oql)
}

/// All `toString` spellings the parser accepts, for a path and an alias.
fn spellings(path: &str) -> Vec<String> {
    vec![
        format!("toString({path})"),
        format!("TOSTRING({path})"),
        format!("tostring({path})"),
    ]
}

#[test]
fn sweep_generated_queries() {
    let f = build(&Mk::plain(false));
    let f8 = build(&Mk::plain(true));
    let mut bad: Vec<String> = Vec::new();
    let mut n_queries = 0usize;

    // ── single-branch queries over each shape ──
    let shapes: Vec<(&str, &str, String, Vec<&str>)> = vec![
        // (alias, from, path-prefix of the String field, where-variants)
        (
            "n",
            NODE,
            "n.key".to_string(),
            vec![
                "",
                "WHERE n.key IS NOT NULL",
                HOLDER_FILTER_WHERE,
                "WHERE n.val IS NOT NULL AND n.key IS NOT NULL",
            ],
        ),
        (
            "s",
            SVC,
            "s.regName".to_string(),
            vec!["", "WHERE s.regName IS NOT NULL", "WHERE s.regName IS NULL"],
        ),
    ];
    for (alias, from, field, wheres) in &shapes {
        for spelling in spellings(&format!("{field}.value")) {
            for w in wheres {
                for tail in ["", " ORDER BY C", " LIMIT 10"] {
                    for sel in [
                        format!("{spelling} AS C"),
                        format!("{spelling} AS C, {alias}.@usedHeapSize AS S"),
                        format!("{alias}.@objectId AS I, {spelling} AS C"),
                    ] {
                        let oql = format!("SELECT {sel} FROM {from} {alias} {w}{tail}");
                        n_queries += 1;
                        let t = run_soft(&f, &oql);
                        if let Some(e) = &t.error {
                            bad.push(format!("ERROR {oql}: {e}"));
                            continue;
                        }
                        let ci = t.columns.iter().position(|c| c == "C").unwrap();
                        for r in &t.rows {
                            if !is_clean_text(&r[ci]) {
                                bad.push(format!("DIRTY CELL {:?} in {oql}", r[ci]));
                            }
                        }
                        // differential: the String form must give the same text
                        let plain = oql.replace(&format!("{field}.value"), field);
                        let tp = run_soft(&f, &plain);
                        let mut a: Vec<_> = t.rows.iter().map(|r| r[ci].clone()).collect();
                        let mut b: Vec<_> = tp.rows.iter().map(|r| r[ci].clone()).collect();
                        a.sort();
                        b.sort();
                        if !tail.contains("LIMIT") && a != b {
                            bad.push(format!("DIVERGES value-vs-string {oql}: {a:?} vs {b:?}"));
                        }
                    }
                }
            }
        }
    }

    // ── JDK 8 layout (char[]) for the two core shapes ──
    for oql in [
        format!("SELECT toString(n.key.value) AS C FROM {NODE} n WHERE {HOLDER_FILTER}"),
        format!("SELECT toString(s.regName.value) AS C FROM {SVC} s"),
    ] {
        n_queries += 1;
        let t = run_soft(&f8, &oql);
        if let Some(e) = &t.error {
            bad.push(format!("ERROR(jdk8) {oql}: {e}"));
        }
        for r in &t.rows {
            if !is_clean_text(&r[0]) {
                bad.push(format!("DIRTY CELL(jdk8) {:?} in {oql}", r[0]));
            }
        }
    }

    // ── aggregates / grouping / distinct over the decoded text ──
    for oql in [
        format!("SELECT COUNT(*) FROM {NODE} n WHERE toString(n.key.value) = \"betaCache\""),
        format!("SELECT COUNT(*) FROM {NODE} n WHERE toString(n.key.value) LIKE \".*Cache\""),
        format!("SELECT DISTINCT toString(s.regName.value) AS C FROM {SVC} s"),
        format!(
            "SELECT toString(n.key.value) AS C, COUNT(*) AS K FROM {NODE} n WHERE n.key IS NOT NULL GROUP BY toString(n.key.value)"
        ),
        format!(
            "SELECT MAX(n.val.cache.store.@retainedHeapSize) FROM {NODE} n WHERE {HOLDER_FILTER}"
        ),
        format!(
            "SELECT SUM(n.val.cache.store.@retainedHeapSize) FROM {NODE} n WHERE {HOLDER_FILTER}"
        ),
    ] {
        n_queries += 1;
        let t = run_soft(&f, &oql);
        if let Some(e) = &t.error {
            bad.push(format!("ERROR {oql}: {e}"));
        } else if t.rows.is_empty() {
            bad.push(format!("NO ROWS {oql}"));
        }
    }
    // Expected exact answers for the aggregates.
    let one = |oql: &str| run_soft(&f, oql).rows;
    if one(&format!(
        "SELECT COUNT(*) FROM {NODE} n WHERE toString(n.key.value) = \"betaCache\""
    )) != [["1"]]
    {
        bad.push("COUNT = betaCache != 1".into());
    }
    if one(&format!(
        "SELECT COUNT(*) FROM {NODE} n WHERE toString(n.key.value) LIKE \".*Cache\""
    )) != [["2"]]
    {
        bad.push("COUNT LIKE .*Cache != 2 (alphaCache, betaCache)".into());
    }

    // ── UNION / UNION ALL shapes: result must equal the branches run alone ──
    let b_node = |sel: &str| format!("SELECT {sel} FROM {NODE} n WHERE {HOLDER_FILTER}");
    let b_svc = |sel: &str| format!("SELECT {sel} FROM {SVC} s");
    let col_sets: [(&str, &str); 6] = [
        (
            "toString(n.key.value) AS C, n.val.cache.store.@retainedHeapSize AS S",
            "toString(s.regName.value) AS C, s.@retainedHeapSize AS S",
        ),
        (
            "toString(n.key.value) AS C, n.val.cache.store.@usedHeapSize AS S",
            "toString(s.regName.value) AS C, s.@usedHeapSize AS S",
        ),
        (
            "toString(n.key.value) AS C, n.@objectId AS S",
            "toString(s.regName.value) AS C, s.@objectId AS S",
        ),
        (
            "toString(n.key.value) AS C",
            "toString(s.regName.value) AS C",
        ),
        (
            "toString(n.key) AS C, n.val.cache.store.@retainedHeapSize AS S",
            "toString(s.regName) AS C, s.@retainedHeapSize AS S",
        ),
        (
            "tostring(n.key.value) AS C, n.val.cache.store.@retainedHeapSize AS S",
            "TOSTRING(s.regName.value) AS C, s.@retainedHeapSize AS S",
        ),
    ];
    for (nsel, ssel) in col_sets {
        for op in ["UNION", "UNION ALL"] {
            for swap in [false, true] {
                let (first, second) = if swap {
                    (b_svc(ssel), b_node(nsel))
                } else {
                    (b_node(nsel), b_svc(ssel))
                };
                for paren in [true, false] {
                    let oql = if paren {
                        format!("{first} {op} ({second})")
                    } else {
                        format!("{first} {op} {second}")
                    };
                    n_queries += 1;
                    let t = run_soft(&f, &oql);
                    if let Some(e) = &t.error {
                        // unparenthesised form may legitimately be a parse error
                        if paren {
                            bad.push(format!("ERROR {oql}: {e}"));
                        }
                        continue;
                    }
                    let mut got = t.rows.clone();
                    got.sort();
                    let mut want = run_soft(&f, &first).rows;
                    want.extend(run_soft(&f, &second).rows);
                    want.sort();
                    want.dedup_if(op == "UNION");
                    if got != want {
                        bad.push(format!(
                            "UNION MISMATCH {oql}\n   got  {got:?}\n   want {want:?}"
                        ));
                    }
                    for r in &got {
                        if !is_clean_text(&r[0]) {
                            bad.push(format!("DIRTY CELL {:?} in {oql}", r[0]));
                        }
                    }
                }
            }
        }
    }

    // ── three-branch UNION ALL and UNION with a trailing LIMIT ──
    let three = format!(
        "{} UNION ALL ({}) UNION ALL ({})",
        b_node("toString(n.key.value) AS C"),
        b_svc("toString(s.regName.value) AS C"),
        b_node("toString(n.key.value) AS C"),
    );
    n_queries += 1;
    let t = run_soft(&f, &three);
    if t.error.is_some() || t.rows.len() != 2 + 2 + 2 {
        bad.push(format!(
            "THREE-BRANCH {three}: {:?} rows={}",
            t.error,
            t.rows.len()
        ));
    }

    eprintln!("sweep ran {n_queries} queries");
    assert!(n_queries >= 100, "sweep too small: {n_queries}");
    assert!(
        bad.is_empty(),
        "{} violation(s) in {n_queries} queries:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

trait DedupIf {
    fn dedup_if(&mut self, cond: bool);
}
impl DedupIf for Vec<Vec<String>> {
    fn dedup_if(&mut self, cond: bool) {
        if cond {
            self.dedup();
        }
    }
}

static HOLDER_FILTER_WHERE: &str =
    r#"WHERE classof(n.val).@name = "org.example.cache.Manager$Holder""#;

/// Not a test: `HPROF_FIXTURE_DIR=/some/dir cargo test --test oql_cache_union_tostring
/// -- --ignored write_fixture_dumps` leaves the dumps on disk for manual CLI runs.
#[test]
#[ignore = "writes fixture dumps for manual exploration"]
fn write_fixture_dumps() {
    let dir = std::env::var("HPROF_FIXTURE_DIR").expect("set HPROF_FIXTURE_DIR");
    for (name, m) in [
        ("plain", Mk::plain(false)),
        (
            "flood20k",
            Mk {
                jdk8: false,
                filler: 0,
                extra_nodes: 0,
                share_array: false,
                flood: 20_000,
            },
        ),
    ] {
        let f = build(&m);
        std::fs::copy(f.path(), format!("{dir}/{name}.hprof")).unwrap();
    }
}
