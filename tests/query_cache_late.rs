//! Parity of the query cache's late-stage shapes: `toString(...)`, N-hop
//! reference paths and `@retainedHeapSize` next to field reads must come back
//! byte-identical (same rows, same order) from the cache (seeks) and from a
//! full parse, and the cached run must not fall back to parsing the dump.
//!
//! A synthetic dump (tests/common/heap_builder.rs) is written twice: one copy
//! gets `heap load --cache`, the other has no cache and is parsed per query.
//! The dump mixes what the seek-based plan has to get right: null links,
//! Strings shared by several holders, Strings sharing one backing array,
//! Latin-1 and UTF-16 Strings, a null (empty) String, a reference cycle and
//! objects nobody references (dropped by the default reachable-only mode,
//! kept by `--all`).

#[path = "common/heap_builder.rs"]
mod heap_builder;

use heap_builder::{HeapBuilder, T_BYTE, T_INT, T_OBJECT, int_field, obj_field};
use std::path::Path;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(BIN).args(args).output().expect("spawn");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `(stdout json, stderr)` of one query.
fn query(dump: &Path, oql: &str, all: bool) -> (String, String) {
    let mut args = vec![
        "query",
        dump.to_str().unwrap(),
        "--format",
        "json",
        "--query",
        oql,
    ];
    if all {
        args.push("--all");
    }
    let (ok, out, err) = run(&args);
    assert!(ok, "query failed: {oql}\n{err}");
    (out, err)
}

fn string(b: &mut HeapBuilder, class: u64, bytes: &[u8], coder: u8) -> u64 {
    let arr = b.prim_array(T_BYTE, bytes);
    str_over(b, class, arr, coder)
}

fn str_over(b: &mut HeapBuilder, class: u64, arr: u64, coder: u8) -> u64 {
    let mut d = Vec::new();
    obj_field(&mut d, arr);
    d.push(coder);
    b.instance(class, &d)
}

/// utf-16-le bytes of `s`.
fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn build() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let string_class = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let store_class = b.class("t/Store", &[("size", T_INT), ("tag", T_OBJECT)]);
    let inner_class = b.class("t/Inner", &[("store", T_OBJECT), ("label", T_OBJECT)]);
    let other_class = b.class("t/Other", &[("store", T_OBJECT)]);
    let holder_class = b.class(
        "t/Holder",
        &[
            ("name", T_OBJECT),
            ("ref", T_OBJECT),
            ("n", T_INT),
            ("next", T_OBJECT),
        ],
    );
    let filler_class = b.class("t/Filler", &[("v", T_INT)]);

    let s_latin = string(&mut b, string_class, b"plain latin", 0);
    let s_accent = string(&mut b, string_class, &[0x68, 0xe9, 0x6c, 0x6c, 0xf6], 0);
    let s_utf16 = string(
        &mut b,
        string_class,
        &utf16("h\u{e9}llo \u{2603} \u{1f600}"),
        1,
    );
    let s_empty = {
        // null backing array: a Java ""
        str_over(&mut b, string_class, 0, 0)
    };
    // Two Strings over ONE backing array.
    let shared_arr = b.prim_array(T_BYTE, b"shared array");
    let s_share_a = str_over(&mut b, string_class, shared_arr, 0);
    let s_share_b = str_over(&mut b, string_class, shared_arr, 0);
    let s_tag = string(&mut b, string_class, b"tag-string", 0);
    // A String nobody references.
    let s_orphan = string(&mut b, string_class, b"orphan", 0);
    let _ = s_orphan;

    let mk_store = |b: &mut HeapBuilder, size: i32, tag: u64| {
        let mut d = Vec::new();
        int_field(&mut d, size);
        obj_field(&mut d, tag);
        b.instance(store_class, &d)
    };
    let st1 = mk_store(&mut b, 11, s_tag);
    let st2 = mk_store(&mut b, 22, 0);
    let st3 = mk_store(&mut b, 33, s_accent);
    let st_orphan = mk_store(&mut b, 99, 0);
    let _ = st_orphan;

    let mk_inner = |b: &mut HeapBuilder, store: u64, label: u64| {
        let mut d = Vec::new();
        obj_field(&mut d, store);
        obj_field(&mut d, label);
        b.instance(inner_class, &d)
    };
    let in1 = mk_inner(&mut b, st1, s_latin);
    let in2 = mk_inner(&mut b, st2, s_utf16);
    let in3 = mk_inner(&mut b, 0, s_share_b); // null store
    let in4 = mk_inner(&mut b, st3, 0); // null label
    // t/Other: a different class on the same field name.
    let other = {
        let mut d = Vec::new();
        obj_field(&mut d, st2);
        b.instance(other_class, &d)
    };

    let mk_holder = |b: &mut HeapBuilder, name: u64, r: u64, n: i32, next: u64| {
        let mut d = Vec::new();
        obj_field(&mut d, name);
        obj_field(&mut d, r);
        int_field(&mut d, n);
        obj_field(&mut d, next);
        b.instance(holder_class, &d)
    };
    let h1 = mk_holder(&mut b, s_latin, in1, 1, 0);
    let h2 = mk_holder(&mut b, s_latin, in2, 2, 0); // shares h1's name String
    let h3 = mk_holder(&mut b, s_utf16, in3, 3, 0);
    let h4 = mk_holder(&mut b, s_empty, in4, 4, 0);
    let h5 = mk_holder(&mut b, s_share_a, other, 5, 0); // ref -> t/Other
    let h6 = mk_holder(&mut b, 0, 0, 6, 0); // null name, null ref
    let h7 = mk_holder(&mut b, s_accent, in1, 7, 0); // shares in1 with h1
    // A cycle: h8 -> h9 -> h8 (via ref and next).
    let h9_id = b.fresh_id();
    let h8 = {
        let mut d = Vec::new();
        obj_field(&mut d, s_share_b);
        obj_field(&mut d, h9_id);
        int_field(&mut d, 8);
        obj_field(&mut d, h9_id);
        b.instance(holder_class, &d)
    };
    {
        let mut d = Vec::new();
        obj_field(&mut d, s_tag);
        obj_field(&mut d, h8);
        int_field(&mut d, 9);
        obj_field(&mut d, h8);
        b.instance_at(h9_id, holder_class, &d);
    }
    // Unreachable holders (nobody refers to them), one with a live String.
    let h_orphan = mk_holder(&mut b, s_latin, in2, 100, 0);
    let _ = h_orphan;

    // Arrays no String owns, reached through a plain object's `value` field:
    // UTF-8 bytes, big-endian chars, an over-long array (text is cut), and null.
    let wrapper_class = b.class("t/Wrapper", &[("value", T_OBJECT)]);
    let boxed_class = b.class("t/Boxed", &[("wrap", T_OBJECT), ("n", T_INT)]);
    let long_bytes: Vec<u8> = (0..9000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let utf8_arr = b.prim_array(T_BYTE, "caf\u{e9} \u{2603}".as_bytes());
    let char_arr = b.prim_array(5, &[0x00, 0x68, 0x00, 0xe9, 0x26, 0x03]);
    let long_arr = b.prim_array(T_BYTE, &long_bytes);
    let mut boxed = Vec::new();
    for (i, arr) in [utf8_arr, char_arr, long_arr, 0].into_iter().enumerate() {
        let mut d = Vec::new();
        obj_field(&mut d, arr);
        let w = b.instance(wrapper_class, &d);
        let mut d = Vec::new();
        obj_field(&mut d, w);
        int_field(&mut d, i as i32);
        boxed.push(b.instance(boxed_class, &d));
    }

    // byte[]s of lengths no String array has: 31 (twice) and 37 are reachable, an
    // unreachable length-41 pair is only counted by `--all`.
    let mut roots = vec![h1, h2, h3, h4, h5, h6, h7, h8, h9_id];
    for len in [31usize, 31, 37] {
        roots.push(b.prim_array(T_BYTE, &vec![1u8; len]));
    }
    for _ in 0..2 {
        let _orphan_array = b.prim_array(T_BYTE, &[9u8; 41]);
    }
    // Filler so the Holder class stays well under a quarter of all objects.
    roots.extend(boxed);
    for i in 0..400 {
        let mut d = Vec::new();
        int_field(&mut d, i);
        roots.push(b.instance(filler_class, &d));
    }
    let arr = b.obj_array(filler_class, &roots);
    b.class_with_static_root("t/Root", "all", arr, &[]);
    b.build()
}

const QUERIES: &[&str] = &[
    // toString on a field of the FROM class
    "SELECT toString(h.name) FROM t.Holder h",
    "SELECT h.n, toString(h.name) FROM t.Holder h WHERE h.n > 2",
    // toString of the FROM Strings themselves, and of their backing array
    "SELECT toString(s) FROM java.lang.String s",
    "SELECT toString(h.name.value) FROM t.Holder h",
    // retained size with plain field reads
    "SELECT h.n, h.@retainedHeapSize FROM t.Holder h",
    "SELECT h.n, h.@retainedHeapSize FROM t.Holder h WHERE h.@retainedHeapSize > 40",
    "SELECT h.n, h.@retainedHeapSize FROM t.Holder h ORDER BY h.@retainedHeapSize DESC, h.n LIMIT 3",
    "SELECT toString(s), s.@retainedHeapSize FROM java.lang.String s WHERE s.@retainedHeapSize > 20",
    // 2- and 3-hop paths ending in a field / retained size / toString
    "SELECT h.n, h.ref.store FROM t.Holder h",
    "SELECT h.n, h.ref.store.size FROM t.Holder h",
    "SELECT h.n, h.ref.store.@retainedHeapSize FROM t.Holder h",
    "SELECT h.n, toString(h.ref.label) FROM t.Holder h",
    "SELECT toString(h.ref.store.tag) FROM t.Holder h",
    "SELECT toString(h.ref.label), h.ref.store.@retainedHeapSize FROM t.Holder h",
    "SELECT h.n, h.ref.store.size FROM t.Holder h WHERE h.ref.store.size > 15",
    "SELECT h.n FROM t.Holder h WHERE h.ref.store.size IS NULL",
    "SELECT h.n, h.next.ref.store.size FROM t.Holder h",
    // arrays owned by a plain object, not a String (JDK 9+ strings never share them)
    "SELECT x.n, toString(x.wrap.value) FROM t.Boxed x",
    "SELECT x.n, toString(x.wrap.value), x.wrap.@retainedHeapSize FROM t.Boxed x WHERE x.n < 3",
    // a field name shared by two classes, WHERE on the walked class
    "SELECT h.n, h.ref.store.size FROM t.Holder h WHERE classof(h.ref).@name = \"t.Inner\"",
    "SELECT h.n, h.ref.store.@retainedHeapSize FROM t.Holder h WHERE classof(h.ref).@name = \"t.Other\"",
    // the cache-benchmark shape: UNION of a path and a plain-field branch
    "SELECT toString(h.name.value) AS A, h.ref.store.@retainedHeapSize AS B FROM t.Holder h WHERE classof(h.ref).@name = \"t.Inner\" UNION (SELECT toString(i.label.value) AS A, i.@retainedHeapSize AS B FROM t.Inner i)",
];

#[test]
fn late_stage_shapes_match_the_scan_and_are_served_from_the_cache() {
    let bytes = build();
    let plain_dir = tempfile::tempdir().unwrap();
    let cached_dir = tempfile::tempdir().unwrap();
    let plain = plain_dir.path().join("d.hprof");
    let cached = cached_dir.path().join("d.hprof");
    std::fs::write(&plain, &bytes).unwrap();
    std::fs::write(&cached, &bytes).unwrap();
    let (ok, _, err) = run(&["heap", "load", "--cache", cached.to_str().unwrap()]);
    assert!(ok, "heap load --cache failed: {err}");

    let mut unserved = Vec::new();
    for all in [false, true] {
        for q in QUERIES {
            let (scanned, _) = query(&plain, q, all);
            let (warm, warm_err) = query(&cached, q, all);
            assert_eq!(scanned, warm, "cached result differs (all={all}) for: {q}");
            if warm_err.contains("parsed the whole dump") {
                unserved.push(format!("(all={all}) {q}"));
            }
        }
    }
    assert!(
        unserved.is_empty(),
        "these shapes were not served from the cache:\n{}",
        unserved.join("\n")
    );
}

/// Negative control for the test above: with seeks disabled the same query
/// must still be answered correctly, by the scan, and say so.
#[test]
fn without_seeks_the_late_shapes_fall_back_to_the_scan_with_the_same_answer() {
    let bytes = build();
    let dir = tempfile::tempdir().unwrap();
    let cached = dir.path().join("d.hprof");
    std::fs::write(&cached, &bytes).unwrap();
    let (ok, _, err) = run(&["heap", "load", "--cache", cached.to_str().unwrap()]);
    assert!(ok, "heap load --cache failed: {err}");
    let q = "SELECT h.n, h.ref.store.@retainedHeapSize FROM t.Holder h";
    let (warm, warm_err) = query(&cached, q, false);
    assert!(!warm_err.contains("parsed the whole dump"), "{warm_err}");
    let out = Command::new(BIN)
        .env("HPROF_NO_SEEK", "1")
        .args([
            "query",
            cached.to_str().unwrap(),
            "--format",
            "json",
            "--query",
            q,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("parsed the whole dump"),
        "seek-less run should report the scan"
    );
    assert_eq!(warm, String::from_utf8_lossy(&out.stdout));
}

/// A pure aggregate counted every scanned object when a sibling query forced the
/// escalated pipeline (retained sizes), so `COUNT(*)` disagreed with the same
/// query run alone (reachable-only default).
#[test]
fn aggregate_is_reachable_only_when_a_sibling_query_escalates() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::write(&dump, build()).unwrap();
    let p = dump.to_str().unwrap();
    let q = "SELECT COUNT(*) AS n FROM t.Inner i WHERE true";
    let (alone, _) = query(&dump, q, false);
    let (ok, batched, err) = run(&[
        "query",
        p,
        "--format",
        "json",
        "--query",
        q,
        "--query",
        "SELECT i.@retainedHeapSize FROM t.Inner i LIMIT 1",
    ]);
    assert!(ok, "{err}");
    let alone: serde_json::Value = serde_json::from_str(&alone).unwrap();
    let batched: serde_json::Value = serde_json::from_str(&batched).unwrap();
    assert_eq!(
        alone[0]["rows"], batched[0]["rows"],
        "COUNT(*) differs when batched"
    );
}

#[test]
fn unaliased_from_with_alias_dotted_field_is_an_error_not_null() {
    let dir = tempfile::tempdir().unwrap();
    let dump = dir.path().join("d.hprof");
    std::fs::write(&dump, build()).unwrap();
    let (ok, out, err) = run(&[
        "query",
        dump.to_str().unwrap(),
        "--query",
        "SELECT i.label FROM t.Inner",
    ]);
    let all = format!("{out}{err}");
    assert!(!ok || all.contains("unknown alias"), "silent result: {all}");
    assert!(all.contains("unknown alias"), "no actionable error: {all}");
}

/// Cell of a JSON query result rendered as `kind:value`.
fn cell(c: &serde_json::Value) -> String {
    match c["kind"].as_str().unwrap_or("?") {
        "null" => "null".into(),
        k => format!("{k}:{}", c["v"]),
    }
}

/// Rows of the first result of a `--format json` run.
fn rows_of(json: &str) -> Vec<Vec<String>> {
    let v: serde_json::Value = serde_json::from_str(json).unwrap();
    assert!(v[0]["error"].is_null(), "query error: {json}");
    v[0]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_array().unwrap().iter().map(cell).collect())
        .collect()
}

/// A plain copy of the synthetic dump and one with `heap load --cache`.
fn plain_and_cached() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.hprof");
    let cached_dir = dir.path().join("cached");
    std::fs::create_dir(&cached_dir).unwrap();
    let cached = cached_dir.join("d.hprof");
    let bytes = build();
    std::fs::write(&plain, &bytes).unwrap();
    std::fs::write(&cached, &bytes).unwrap();
    let (ok, _, err) = run(&["heap", "load", "--cache", cached.to_str().unwrap()]);
    assert!(ok, "heap load --cache failed: {err}");
    (dir, plain, cached)
}

/// The scan path folded every matched object into a GROUP BY (or into a
/// field-argument aggregate) before reachability was known, so unreachable
/// objects (t/Store size 99, t/Holder n 100) leaked into the groups while the
/// cached path and a plain `COUNT(*)` dropped them.
#[test]
fn aggregates_with_group_by_prune_unreachable_on_the_scan_path() {
    let (_dir, plain, cached) = plain_and_cached();
    let queries = [
        "SELECT s.size AS sz, COUNT(*) AS n FROM t.Store s GROUP BY s.size ORDER BY sz",
        "SELECT s.size AS sz, COUNT(*) AS n FROM t.Store s GROUP BY s.size HAVING COUNT(*) >= 1 ORDER BY sz DESC",
        "SELECT s.size AS sz, SUM(s.size) AS t, MIN(s.size) AS lo, MAX(s.size) AS hi, AVG(s.size) AS av, COUNT(DISTINCT s.size) AS d FROM t.Store s GROUP BY s.size ORDER BY sz",
        "SELECT s.size AS sz, COUNT(*) AS n FROM t.Store s GROUP BY s.size ORDER BY sz DESC LIMIT 2",
        "SELECT i.label AS l, COUNT(*) AS n FROM t.Inner i GROUP BY i.label ORDER BY n DESC, l",
        "SELECT h.n AS k, COUNT(*) AS c FROM t.Holder h WHERE h.n > 2 GROUP BY h.n ORDER BY k",
        "SELECT SUM(s.size) AS t, MAX(s.size) AS hi, COUNT(s.size) AS c FROM t.Store s",
        "SELECT COUNT(DISTINCT s.size) AS d FROM t.Store s",
        "SELECT MIN(h.n) AS lo, MAX(h.n) AS hi, AVG(h.n) AS av FROM t.Holder h",
    ];
    for all in [false, true] {
        for q in queries {
            let (scanned, _) = query(&plain, q, all);
            let (warm, _) = query(&cached, q, all);
            assert_eq!(
                scanned, warm,
                "scan differs from cache (all={all}) for: {q}"
            );
        }
    }
    // Absolute values: reachable-only drops the orphan store (size 99).
    let q = "SELECT s.size AS sz, COUNT(*) AS n FROM t.Store s GROUP BY s.size ORDER BY sz";
    let (r, _) = query(&plain, q, false);
    let sizes: Vec<String> = rows_of(&r).into_iter().map(|row| row[0].clone()).collect();
    assert_eq!(
        sizes,
        ["int:11", "int:22", "int:33"],
        "reachable-only groups"
    );
    let (a, _) = query(&plain, q, true);
    let sizes: Vec<String> = rows_of(&a).into_iter().map(|row| row[0].clone()).collect();
    assert_eq!(
        sizes,
        ["int:11", "int:22", "int:33", "int:99"],
        "--all groups"
    );
    let (r, _) = query(
        &plain,
        "SELECT SUM(s.size) AS t, MAX(s.size) AS hi FROM t.Store s",
        false,
    );
    assert_eq!(rows_of(&r), [["int:66", "int:33"]]);
    let (r, _) = query(&plain, "SELECT MAX(h.n) AS hi FROM t.Holder h", false);
    assert_eq!(rows_of(&r), [["int:9"]]);
    // Same answer when a sibling query escalates the batch (retained sizes).
    let (ok, batched, err) = run(&[
        "query",
        plain.to_str().unwrap(),
        "--format",
        "json",
        "--query",
        q,
        "--query",
        "SELECT i.@retainedHeapSize FROM t.Inner i LIMIT 1",
    ]);
    assert!(ok, "{err}");
    assert_eq!(rows_of(&batched), rows_of(&query(&plain, q, false).0));
}

/// `@length` as a GROUP BY key / projection was NULL once the query escalated
/// (retained sizes): the late window has no array header.
#[test]
fn array_length_survives_the_escalated_group_by() {
    let (_dir, plain, cached) = plain_and_cached();
    let by_len = "SELECT b.@length AS l, COUNT(*) AS n FROM byte[] b WHERE b.@length >= 30 AND b.@length <= 50 GROUP BY b.@length ORDER BY l";
    let by_len_ret = "SELECT b.@length AS l, SUM(b.@retainedHeapSize) AS r, COUNT(*) AS n FROM byte[] b WHERE b.@length >= 30 AND b.@length <= 50 GROUP BY b.@length HAVING SUM(b.@retainedHeapSize) > 0 ORDER BY l";
    let proj = "SELECT b.@length AS l, b.@retainedHeapSize AS r FROM byte[] b WHERE b.@length >= 30 AND b.@length <= 50 ORDER BY l";
    for all in [false, true] {
        let (plain_len, _) = query(&plain, by_len, all);
        let (plain_ret, _) = query(&plain, by_len_ret, all);
        let (cached_ret, _) = query(&cached, by_len_ret, all);
        assert_eq!(plain_ret, cached_ret, "cached differs (all={all})");
        let lens = rows_of(&plain_len);
        let lens_ret = rows_of(&plain_ret);
        assert!(
            lens_ret.iter().all(|r| r[0] != "null"),
            "NULL @length key on the escalated path (all={all}): {lens_ret:?}"
        );
        let keys =
            |rows: &[Vec<String>]| -> Vec<String> { rows.iter().map(|r| r[0].clone()).collect() };
        assert_eq!(
            keys(&lens),
            keys(&lens_ret),
            "same groups with and without retained"
        );
        let expect: &[&str] = if all {
            &["int:31", "int:37", "int:41"]
        } else {
            &["int:31", "int:37"]
        };
        assert_eq!(keys(&lens), expect, "all={all}");
        let counts: Vec<String> = lens_ret.iter().map(|r| r[2].clone()).collect();
        assert_eq!(counts[0], "int:2", "two length-31 arrays");
        // Projection next to a retained size.
        let rows = rows_of(&query(&plain, proj, all).0);
        assert!(
            rows.iter().all(|r| r[0] != "null"),
            "NULL @length: {rows:?}"
        );
        assert_eq!(rows.len(), if all { 5 } else { 3 });
    }
}

/// Window keys that are not output columns (`ORDER BY @objectId` while only a
/// path is selected) were reset to all-ties by the cached/reachable-only
/// re-application of deferred windows, so RANK() gave 1 for every row and LAG()
/// gave NULL, while the scan ranked correctly.
#[test]
fn window_functions_agree_between_cache_and_scan() {
    let (_dir, plain, cached) = plain_and_cached();
    let queries = [
        "SELECT RANK() OVER (PARTITION BY @name ORDER BY @objectId) AS rk, @name FROM java.lang.String",
        "SELECT RANK() OVER (ORDER BY @objectId) AS rk, @name FROM java.lang.String",
        "SELECT s.@objectId AS id, LAG(s.@objectId) OVER (PARTITION BY s.@name ORDER BY s.@objectId) AS lg FROM java.lang.String s",
        "SELECT s.@objectId AS id, LEAD(s.@objectId) OVER (PARTITION BY s.@name ORDER BY s.@objectId) AS ld FROM java.lang.String s",
        "SELECT DENSE_RANK() OVER (PARTITION BY @name ORDER BY @objectId DESC) AS dr, @name FROM java.lang.String",
        "SELECT @objectId, RANK() OVER (PARTITION BY @name ORDER BY @objectId) AS rk FROM java.lang.String LIMIT 4",
    ];
    for all in [false, true] {
        for q in queries {
            let (scanned, _) = query(&plain, q, all);
            let (warm, _) = query(&cached, q, all);
            assert_eq!(
                scanned, warm,
                "cache differs from scan (all={all}) for: {q}"
            );
        }
    }
    // NULL partition keys form ONE partition: ranks run 1..n.
    let (r, _) = query(&cached, queries[0], false);
    let ranks: Vec<String> = rows_of(&r).into_iter().map(|row| row[0].clone()).collect();
    assert!(ranks.len() > 3, "need several Strings: {ranks:?}");
    let expect: Vec<String> = (1..=ranks.len()).map(|i| format!("int:{i}")).collect();
    assert_eq!(ranks, expect);
    let (r, _) = query(&cached, queries[2], false);
    let lags: Vec<String> = rows_of(&r).into_iter().map(|row| row[1].clone()).collect();
    assert_eq!(lags[0], "null");
    assert!(
        lags[1..].iter().all(|l| l != "null"),
        "LAG neighbours: {lags:?}"
    );
}
