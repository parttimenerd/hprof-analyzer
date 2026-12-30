//! Multi-hop reference paths and `toString(...)` capture must return the same
//! rows however the engine gathers the later hop levels and the String text:
//! inline during the main scan (default), by one extra dump scan per level
//! (`HPROF_NO_INLINE_LATER`), or by seeking just the needed records through the
//! cached `offsets.bin` (after `heap load`; `HPROF_NO_SEEK` forces the scans).

use std::process::Command;

use heap_builder::{HeapBuilder, T_BYTE, T_INT, T_OBJECT, int_field, obj_field};

#[path = "common/heap_builder.rs"]
mod heap_builder;

/// Holder{name, inner} -> Inner{cache} -> Cache{label, store} -> Store{size};
/// six holders, some with missing links.
fn dump() -> tempfile::NamedTempFile {
    let mut b = HeapBuilder::new();
    let string = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let store_c = b.class("app/Store", &[("size", T_INT)]);
    let cache_c = b.class("app/Cache", &[("label", T_OBJECT), ("store", T_OBJECT)]);
    let inner_c = b.class("app/Inner", &[("cache", T_OBJECT)]);
    let holder_c = b.class("app/Holder", &[("name", T_OBJECT), ("inner", T_OBJECT)]);
    let mk = |b: &mut HeapBuilder, text: &str| {
        let arr = b.prim_array(8, text.as_bytes());
        let mut d = Vec::new();
        obj_field(&mut d, arr);
        d.push(0);
        b.instance(string, &d)
    };
    let mut holders = Vec::new();
    for i in 0..6u32 {
        let name = mk(&mut b, &format!("holder-{i}"));
        let inner = if i == 5 {
            0
        } else {
            let label = mk(&mut b, &format!("cache-{i}"));
            let store = if i == 4 {
                0
            } else {
                let mut d = Vec::new();
                int_field(&mut d, 100 + i as i32);
                b.instance(store_c, &d)
            };
            let mut d = Vec::new();
            obj_field(&mut d, label);
            obj_field(&mut d, store);
            let cache = b.instance(cache_c, &d);
            let mut d = Vec::new();
            obj_field(&mut d, cache);
            b.instance(inner_c, &d)
        };
        let mut d = Vec::new();
        obj_field(&mut d, name);
        obj_field(&mut d, inner);
        holders.push(b.instance(holder_c, &d));
    }
    let arr = b.obj_array(holder_c, &holders);
    b.class_with_static_root("app/Root", "holders", arr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    f
}

fn run(f: &tempfile::NamedTempFile, env: &[(&str, &str)], oql: &str) -> Vec<String> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"));
    cmd.arg("query")
        .arg(f.path())
        .args(["--query", oql, "--format", "json"]);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn");
    assert!(
        out.status.success(),
        "{oql}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    let r = &json.as_array().expect("array")[0];
    assert!(r["error"].is_null(), "{oql}: {}", r["error"]);
    let mut rows: Vec<String> = r["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| {
            row.as_array()
                .expect("row")
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect();
    rows.sort();
    rows
}

const QUERIES: &[&str] = &[
    "SELECT toString(h.name.value) FROM app.Holder h",
    "SELECT toString(h.name) FROM app.Holder h",
    "SELECT toString(h.inner.cache.label) FROM app.Holder h",
    "SELECT toString(h.inner.cache.label.value) FROM app.Holder h",
    "SELECT h.inner.cache.store.size FROM app.Holder h",
    "SELECT toString(h.name), h.inner.cache.store.size FROM app.Holder h",
    "SELECT toString(h.name) FROM app.Holder h WHERE h.inner.cache.store.size > 101",
];

#[test]
fn late_hop_levels_agree_across_capture_modes() {
    let f = dump();
    let modes: &[(&str, &[(&str, &str)])] = &[
        ("inline", &[]),
        ("scan-per-level", &[("HPROF_NO_INLINE_LATER", "1")]),
        ("decode-all", &[("HPROF_DECODE_ALL", "1")]),
    ];
    let mut expected: Vec<Vec<String>> = Vec::new();
    for (mode, env) in modes {
        for (i, q) in QUERIES.iter().enumerate() {
            let rows = run(&f, env, q);
            // the WHERE query keeps only the holders whose store size is 102 and 103
            let want = if q.contains("WHERE") { 2 } else { 6 };
            assert_eq!(rows.len(), want, "{mode}: {q}: {rows:?}");
            if expected.len() <= i {
                expected.push(rows);
            } else {
                assert_eq!(rows, expected[i], "{mode}: {q}");
            }
        }
    }
    // Sanity: the values are real, not all-null.
    assert!(expected[0].iter().any(|r| r.contains("holder-3")));
    assert!(expected[2].iter().any(|r| r.contains("cache-2")));
    assert!(expected[4].iter().any(|r| r.contains("103")));

    // Same answers when the late reads seek through the cached offsets.
    let st = Command::new(env!("CARGO_BIN_EXE_hprof-analyzer"))
        .args(["heap", "load"])
        .arg(f.path())
        .status()
        .expect("heap load");
    assert!(st.success());
    for (mode, env) in [
        ("seek", &[][..]),
        ("seek-per-level", &[("HPROF_NO_INLINE_LATER", "1")][..]),
        ("no-seek", &[("HPROF_NO_SEEK", "1")][..]),
    ] {
        for (i, q) in QUERIES.iter().enumerate() {
            assert_eq!(run(&f, env, q), expected[i], "{mode}: {q}");
        }
    }
}
