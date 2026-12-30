//! The cached path walks the objects in the order the scan does.
//!
//! Dense indices are address-sorted, the scan visits objects in HPROF record
//! (file) order. When the two differ (every real JVM dump), a resident walk
//! over dense indices answered an unordered `LIMIT n`, tie winners and row
//! order differently from the scan. This dump writes its instances in
//! DESCENDING address order, so the first record in the file has the highest
//! address, and checks that the scan, the cache and `--all` agree.

#[path = "common/heap_builder.rs"]
mod heap_builder;

use heap_builder::{HeapBuilder, T_INT, int_field};
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

fn build() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let obj_class = b.class("java/lang/Object2", &[]);
    let item = b.class("t/Item", &[("v", T_INT), ("w", T_INT)]);
    // ids are reserved ascending, the records are written descending
    let ids: Vec<u64> = (0..6).map(|_| b.fresh_id()).collect();
    // (v, w): v is a tie key (1,1,2,2,3,3), w unique
    let vw = [(1, 10), (1, 20), (2, 30), (2, 40), (3, 50), (3, 60)];
    for (i, &id) in ids.iter().enumerate().rev() {
        let mut d = Vec::new();
        int_field(&mut d, vw[i].0);
        int_field(&mut d, vw[i].1);
        b.instance_at(id, item, &d);
    }
    let roots = b.obj_array(obj_class, &ids);
    b.class_with_static_root("t/Root", "all", roots, &[]);
    b.build()
}

fn run(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(BIN).args(args).output().expect("spawn");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn query(dump: &Path, oql: &str, all: bool) -> serde_json::Value {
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
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    v.as_array().map(|a| a[0].clone()).unwrap_or(v)
}

fn plain_and_cached() -> (tempfile::TempDir, PathBuf, PathBuf) {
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

#[test]
fn cached_walk_follows_file_order_like_the_scan() {
    let (_dir, plain, cached) = plain_and_cached();
    let queries = [
        // metadata only: served by the resident walk
        "SELECT i.@objectAddress AS a FROM t.Item i LIMIT 2",
        "SELECT i.@objectAddress AS a FROM t.Item i",
        "SELECT i.@displayName AS d, i.@objectAddress AS a FROM t.Item i LIMIT 3",
        // field reads: served by seeks
        "SELECT i.w AS w FROM t.Item i LIMIT 2",
        "SELECT i.w AS w FROM t.Item i",
        // ties: the first row in file order wins
        "SELECT i.w AS w FROM t.Item i ORDER BY i.v LIMIT 1",
        "SELECT i.@objectAddress AS a FROM t.Item i ORDER BY i.@usedHeapSize LIMIT 1",
    ];
    for all in [false, true] {
        for q in queries {
            let scan = query(&plain, q, all);
            let warm = query(&cached, q, all);
            assert_eq!(
                scan["rows"], warm["rows"],
                "rows differ for `{q}` (all={all})"
            );
            assert_eq!(
                scan["truncated"], warm["truncated"],
                "truncated differs for `{q}` (all={all})"
            );
        }
    }
    // The scan visits the file's first record first: w = 60 (highest address).
    let first = query(&plain, "SELECT i.w AS w FROM t.Item i LIMIT 1", false);
    assert_eq!(first["rows"][0][0]["v"], serde_json::json!(60), "{first}");
    let tie = query(
        &cached,
        "SELECT i.w AS w FROM t.Item i ORDER BY i.v LIMIT 1",
        false,
    );
    assert_eq!(tie["rows"][0][0]["v"], serde_json::json!(20), "{tie}");
}
