//! Synthetic-dump CLI tests for CHANGELOG [Unreleased] items:
//! * `heap export-db` (tables, views, normalized array class names);
//! * `static-collections` / `unclosed-resources` views no longer empty;
//! * OQL `GROUP BY` with a deferred `WHERE ….@length`.

#[path = "common/raw_hprof.rs"]
mod raw;
#[path = "common/table_matcher.rs"]
#[allow(dead_code)] // shared helper; this test uses only part of it
mod table_matcher;

use raw::*;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_hprof-analyzer");

/// Anchor everything under one static-rooted `Object[]`.
fn rooted(d: &mut RawDump, members: &[u64]) {
    let anchor = 0x400000u64;
    d.class(
        0x3000,
        "com/x/Holder",
        OBJECT,
        0,
        &[("v", T_INT)],
        &[("root", anchor)],
    );
    d.class(0x3010, "[Ljava/lang/Object;", OBJECT, 0, &[], &[]);
    d.obj_array(anchor, 0x3010, members);
}

fn write_dump(dir: &std::path::Path, name: &str, bytes: Vec<u8>) -> String {
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p.to_string_lossy().into_owned()
}

#[test]
fn export_db_creates_schema_and_normalizes_array_class_names() {
    let mut d = RawDump::new();
    d.class(0x3020, "[[Ljava/lang/String;", OBJECT, 0, &[], &[]);
    d.class(0x3030, "[Ljava/lang/String;", OBJECT, 0, &[], &[]);
    // Real JVM dumps carry a class object for each primitive array type.
    d.class(0x3040, "[B", OBJECT, 0, &[], &[]);
    let holders: Vec<u64> = (0..3u64).map(|i| 0x500000 + i * 0x10).collect();
    for &h in &holders {
        d.instance(h, 0x3000, &[0, 0, 0, 7]);
    }
    let bytes_arr = 0x510000u64;
    d.prim_array(bytes_arr, T_BYTE, &[1u8; 16]);
    let inner = 0x520000u64;
    d.obj_array(inner, 0x3030, &[]);
    let outer = 0x530000u64;
    d.obj_array(outer, 0x3020, &[inner]);
    let mut members = holders.clone();
    members.extend([bytes_arr, outer]);
    rooted(&mut d, &members);

    let tmp = tempfile::tempdir().unwrap();
    let dump = write_dump(tmp.path(), "arrays.hprof", d.build());
    let db = tmp.path().join("out.sqlite");
    let out = Command::new(BIN)
        .args(["heap", "export-db", &dump])
        .arg(&db)
        .arg("--no-edges")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "export-db failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let conn = rusqlite::Connection::open(&db).unwrap();
    let names = |kind: &str| -> Vec<String> {
        let mut st = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = ?1 ORDER BY name")
            .unwrap();
        st.query_map([kind], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let tables = names("table");
    for t in [
        "category",
        "dump",
        "class",
        "class_field",
        "field_name",
        "object",
        "reference",
    ] {
        assert!(
            tables.contains(&t.to_string()),
            "missing table {t}: {tables:?}"
        );
    }
    let views = names("view");
    assert_eq!(views.len(), 21, "CHANGELOG documents 21 views: {views:?}");
    for v in ["v_object", "v_class_histogram", "v_arrays", "v_gc_roots"] {
        assert!(
            views.contains(&v.to_string()),
            "missing view {v}: {views:?}"
        );
    }

    let classes: Vec<String> = {
        let mut st = conn.prepare("SELECT name FROM class").unwrap();
        st.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    for want in ["byte[]", "java.lang.String[][]", "java.lang.String[]"] {
        assert!(
            classes.iter().any(|c| c == want),
            "class {want} missing: {classes:?}"
        );
    }
    assert!(
        classes
            .iter()
            .all(|c| !c.starts_with('[') && !c.contains('/') && !c.contains(';')),
        "raw JVM descriptor leaked into class.name: {classes:?}"
    );

    // Views: 3 Holder instances; 4 arrays (byte[], String[][], String[], Object[]).
    let holders_n: i64 = conn
        .query_row(
            "SELECT instance_count FROM v_class_histogram WHERE class_name = 'com.x.Holder'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(holders_n, 3);
    let kinds: Vec<(i64, i64)> = {
        let mut st = conn
            .prepare("SELECT kind, COUNT(*) FROM object GROUP BY kind ORDER BY kind")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let n_of = |k: i64| kinds.iter().find(|x| x.0 == k).map_or(0, |x| x.1);
    assert_eq!(n_of(1), 3, "object arrays: {kinds:?}");
    assert_eq!(n_of(2), 1, "primitive arrays: {kinds:?}");
    // v_arrays: the 3 object arrays (see the ignored test below for primitives).
    let arrays_n: i64 = conn
        .query_row("SELECT COUNT(*) FROM v_arrays WHERE kind = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(arrays_n, 3);
    // The primitive array itself is in `object` with its length.
    let (len, cls): (i64, Option<i64>) = conn
        .query_row(
            "SELECT length, class_id FROM object WHERE kind = 2",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // `length` is derived from the shallow size (header assumptions), so only
    // check it covers the data.
    assert!(len >= 16, "length {len}");
    let _ = cls;
}

/// A `byte[]` is an array object: `v_arrays` ("all array objects") should list
/// it. It does not, because primitive arrays have `object.class_id = NULL` and
/// the view INNER JOINs `class`; the same join drops them from `v_object`.
#[test]
fn export_db_v_arrays_lists_primitive_arrays() {
    let mut d = RawDump::new();
    d.class(0x3040, "[B", OBJECT, 0, &[], &[]);
    let bytes_arr = 0x510000u64;
    d.prim_array(bytes_arr, T_BYTE, &[1u8; 16]);
    rooted(&mut d, &[bytes_arr]);
    let tmp = tempfile::tempdir().unwrap();
    let dump = write_dump(tmp.path(), "prim.hprof", d.build());
    let db = tmp.path().join("out.sqlite");
    let out = Command::new(BIN)
        .args(["heap", "export-db", &dump])
        .arg(&db)
        .arg("--no-edges")
        .output()
        .unwrap();
    assert!(out.status.success());
    let conn = rusqlite::Connection::open(&db).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM v_arrays WHERE kind = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 1, "v_arrays should contain the byte[]");
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM v_object WHERE kind = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 1, "v_object should contain the byte[]");
}

fn named_oql(name: &str) -> &'static str {
    hprof_analyzer::named_queries::NAMED_QUERIES
        .iter()
        .find(|q| q.name == name)
        .unwrap_or_else(|| panic!("no view {name}"))
        .oql
}

fn view_rows(dump: &str, view: &str) -> table_matcher::Table {
    table_matcher::query_table(dump, named_oql(view))
}

#[test]
fn static_collections_and_unclosed_resources_views_are_not_empty() {
    let mut d = RawDump::new();
    d.class(
        0x3020,
        "java/util/HashMap",
        OBJECT,
        0,
        &[("size", T_INT)],
        &[],
    );
    d.class(
        0x3030,
        "java/io/FileInputStream",
        OBJECT,
        0,
        &[("fd", T_INT)],
        &[],
    );
    let mut members = Vec::new();
    for i in 0..2u64 {
        let id = 0x500000 + i * 0x10;
        d.instance(id, 0x3020, &[0, 0, 0, 0]);
        members.push(id);
    }
    for i in 0..3u64 {
        let id = 0x510000 + i * 0x10;
        d.instance(id, 0x3030, &[0, 0, 0, 0]);
        members.push(id);
    }
    rooted(&mut d, &members);
    let tmp = tempfile::tempdir().unwrap();
    let dump = write_dump(tmp.path(), "views.hprof", d.build());

    let sc = view_rows(&dump, "static-collections");
    assert!(!sc.is_empty(), "static-collections was always empty");
    let cls = sc.column("class");
    assert!(
        cls.iter().any(|c| c.contains("java.util.HashMap")),
        "{cls:?}"
    );
    assert_eq!(
        sc.column_i64("n")[cls.iter().position(|c| c.contains("HashMap")).unwrap()],
        2
    );

    let ur = view_rows(&dump, "unclosed-resources");
    let cls = ur.column("class");
    let i = cls
        .iter()
        .position(|c| c.contains("java.io.FileInputStream"))
        .unwrap_or_else(|| panic!("FileInputStream missing: {cls:?}"));
    assert_eq!(ur.column_i64("n")[i], 3);
}

/// `GROUP BY` + `WHERE s.value.@length > N`: the deferred predicate used to
/// evaluate to Null (no rows). Oracle: grouped counts must add up to the
/// ungrouped filtered row count, and be non-zero.
#[test]
fn group_by_with_deferred_where_length_counts_matching_rows() {
    let mut d = RawDump::new();
    d.class(
        0x3020,
        "java/lang/String",
        OBJECT,
        0,
        &[("value", T_OBJECT)],
        &[],
    );
    let mut members = Vec::new();
    // value arrays of length 2, 6, 8, 10 -> three exceed 4.
    for (i, len) in [2usize, 6, 8, 10].into_iter().enumerate() {
        let arr = 0x510000 + i as u64 * 0x100;
        d.prim_array(arr, T_BYTE, &vec![b'a'; len]);
        let s = 0x500000 + i as u64 * 0x100;
        d.instance(s, 0x3020, &id_bytes(arr));
        members.push(s);
    }
    rooted(&mut d, &members);
    let tmp = tempfile::tempdir().unwrap();
    let dump = write_dump(tmp.path(), "len.hprof", d.build());

    let flat = table_matcher::query_table(
        &dump,
        "SELECT s FROM java.lang.String s WHERE s.value.@length > 4",
    );
    assert_eq!(flat.len(), 3, "oracle: {flat:?}");
    let grouped = table_matcher::query_table(
        &dump,
        "SELECT classof(s) AS c, COUNT(*) AS n FROM java.lang.String s \
         WHERE s.value.@length > 4 GROUP BY classof(s)",
    );
    assert_eq!(grouped.len(), 1, "{grouped:?}");
    assert_eq!(grouped.column_i64("n"), vec![3]);
}
