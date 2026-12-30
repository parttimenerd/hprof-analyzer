//! OQL: `java.lang.String` fields read through a reference
//! (`h.route`, `toString(h.route)`, `h.ctx.route`) on small synthetic dumps.

use heap_builder::{HeapBuilder, T_BYTE, T_OBJECT, obj_field};

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;
use table_matcher::{query_table, query_table_args};

/// Holder fields: name(String), route(String), ctx(Ctx), other(Other).
fn dump() -> tempfile::NamedTempFile {
    let mut b = HeapBuilder::new();
    let string = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let ctx_c = b.class("app/Ctx", &[("route", T_OBJECT)]);
    let other_c = b.class("app/Other", &[]);
    let holder_c = b.class(
        "app/Holder",
        &[
            ("name", T_OBJECT),
            ("route", T_OBJECT),
            ("ctx", T_OBJECT),
            ("other", T_OBJECT),
        ],
    );
    let mk = |b: &mut HeapBuilder, bytes: &[u8], coder: u8| {
        let arr = b.prim_array(8, bytes);
        let mut d = Vec::new();
        obj_field(&mut d, arr);
        d.push(coder);
        b.instance(string, &d)
    };
    let latin = mk(&mut b, b"/api/caf\xe9", 0);
    // UTF-16, "日本x" (HotSpot stores the units in native order; dump is big-endian
    // for ids, but byte[] is raw VM memory: little-endian on the test platform).
    let utf16 = mk(&mut b, &[0xE5, 0x65, 0x2C, 0x67, 0x78, 0x00], 1);
    // String whose backing array is not in the dump.
    let mut d = Vec::new();
    obj_field(&mut d, 0xdead_beef);
    d.push(0);
    let missing = b.instance(string, &d);

    let other = b.instance(other_c, &[]);
    let ctx = {
        let mut d = Vec::new();
        obj_field(&mut d, latin);
        b.instance(ctx_c, &d)
    };
    let holder = |b: &mut HeapBuilder, name, route, ctx, other| {
        let mut d = Vec::new();
        for id in [name, route, ctx, other] {
            obj_field(&mut d, id);
        }
        b.instance(holder_c, &d)
    };
    let h1 = holder(&mut b, utf16, latin, ctx, other);
    let h2 = holder(&mut b, latin, 0, 0, 0);
    let h3 = holder(&mut b, missing, missing, 0, 0);
    let arr = b.obj_array(holder_c, &[h1, h2, h3]);
    b.class_with_static_root("app/Root", "holders", arr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    f
}

/// Like [`q`] with extra CLI args (e.g. `--string-values-cap 500000`).
fn qa(f: &tempfile::NamedTempFile, extra: &[&str], oql: &str) -> Vec<String> {
    let t = query_table_args(f.path().to_str().unwrap(), extra, oql);
    let mut v: Vec<String> = t.rows.iter().map(|r| r.join("|")).collect();
    v.sort();
    v
}

/// The old default String-capture cap; now opt-in, used to keep the overflow
/// recovery path (second capture scan) covered.
const OLD_STRING_CAP: [&str; 2] = ["--string-values-cap", "500000"];

fn q(f: &tempfile::NamedTempFile, oql: &str) -> Vec<String> {
    let t = query_table(f.path().to_str().unwrap(), oql);
    let mut v: Vec<String> = t.rows.iter().map(|r| r.join("|")).collect();
    v.sort();
    v
}

#[test]
fn latin1_string_field() {
    let f = dump();
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.route) FROM app.Holder h WHERE h.route IS NOT NULL"
        ),
        // h1: Latin-1 text; h3: String whose backing array is not in the dump
        ["/api/caf\u{e9}", "null"]
    );
}

#[test]
fn utf16_string_field() {
    let f = dump();
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.name) FROM app.Holder h WHERE h.name IS NOT NULL AND toString(h.name) LIKE \"%x\""
        ),
        ["\u{65e5}\u{672c}x"]
    );
}

#[test]
fn null_string_field() {
    let f = dump();
    assert_eq!(
        q(
            &f,
            "SELECT COUNT(*) FROM app.Holder h WHERE h.route IS NULL"
        ),
        ["1"]
    );
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.route) FROM app.Holder h WHERE h.route IS NULL"
        ),
        ["null"]
    );
}

#[test]
fn nested_reference() {
    let f = dump();
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.ctx.route) FROM app.Holder h WHERE h.ctx IS NOT NULL"
        ),
        ["/api/caf\u{e9}"]
    );
}

#[test]
fn non_string_reference_keeps_object_rendering() {
    let f = dump();
    let r = q(
        &f,
        "SELECT toString(h.other) FROM app.Holder h WHERE h.other IS NOT NULL",
    );
    assert_eq!(r.len(), 1);
    assert!(r[0].starts_with("app.Other @ 0x"), "{r:?}");
}

#[test]
fn string_with_missing_array_is_null_not_holder() {
    let f = dump();
    let r = q(&f, "SELECT toString(h.name) FROM app.Holder h");
    assert_eq!(r, ["/api/caf\u{e9}", "null", "\u{65e5}\u{672c}x"]);
}

/// JDK 8 layout: `String.value` is a `char[]` (big-endian elements), no `coder`.
#[test]
fn jdk8_char_array_string() {
    let mut b = HeapBuilder::new();
    let string = b.class("java/lang/String", &[("value", T_OBJECT)]);
    let holder_c = b.class("app/Holder", &[("route", T_OBJECT)]);
    let chars: Vec<u8> = "/api/\u{65e5}"
        .encode_utf16()
        .flat_map(|u| u.to_be_bytes())
        .collect();
    let arr = b.prim_array(5, &chars);
    let mut d = Vec::new();
    obj_field(&mut d, arr);
    let s = b.instance(string, &d);
    let mut d = Vec::new();
    obj_field(&mut d, s);
    let h = b.instance(holder_c, &d);
    let harr = b.obj_array(holder_c, &[h]);
    b.class_with_static_root("app/Root", "holders", harr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    assert_eq!(
        q(&f, "SELECT toString(h.route) FROM app.Holder h"),
        ["/api/\u{65e5}"]
    );
}

/// Real JDK dump (generated on the fly; skipped when no JDK 9+ is available).
#[test]
fn real_jdk_dump() {
    let java = std::env::var("JAVA_HOME")
        .map(|h| format!("{h}/bin/java"))
        .unwrap_or_else(|_| "java".into());
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("sf.hprof");
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/java/StringFields.java");
    match std::process::Command::new(&java)
        .arg(src)
        .arg(&out)
        .output()
    {
        Ok(o) if o.status.success() && out.exists() => {}
        _ => return, // no usable JDK: skip
    }
    let p = out.to_str().unwrap();
    let one = |oql: &str| {
        let t = query_table(p, oql);
        t.rows.iter().map(|r| r.join("|")).collect::<Vec<_>>()
    };
    let h = "FROM StringFields$Holder h";
    assert_eq!(
        one(&format!("SELECT toString(h.latin) {h}")),
        ["/api/latin-marker"]
    );
    assert_eq!(
        one(&format!("SELECT toString(h.wide) {h}")),
        ["\u{65e5}\u{672c}-wide-marker"]
    );
    assert_eq!(
        one(&format!("SELECT toString(h.ctx.route) {h}")),
        ["/ctx/caf\u{e9}"]
    );
    assert_eq!(
        one(&format!(
            "SELECT toString(h.wide) {h} WHERE toString(h.wide) LIKE \"%wide-marker\""
        )),
        ["\u{65e5}\u{672c}-wide-marker"]
    );
    let other = one(&format!("SELECT toString(h.other) {h}"));
    assert!(other[0].starts_with("int[] @ 0x"), "{other:?}");
}

const T_LONG: u8 = 11;

/// Holder(route, tenant: String; threadId, startMillis: long), preceded by `filler`
/// unrelated Strings that all share one backing array.
fn context_dump(filler: usize) -> tempfile::NamedTempFile {
    let mut b = HeapBuilder::new();
    let string = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let holder_c = b.class(
        "jfr/context/JfrContextHolder",
        &[
            ("route", T_OBJECT),
            ("tenant", T_OBJECT),
            ("threadId", T_LONG),
            ("startMillis", T_LONG),
        ],
    );
    let mk = |b: &mut HeapBuilder, bytes: &[u8], coder: u8| {
        let arr = b.prim_array(8, bytes);
        let mut d = Vec::new();
        obj_field(&mut d, arr);
        d.push(coder);
        b.instance(string, &d)
    };
    let shared = b.prim_array(8, b"filler");
    let mut fd = Vec::new();
    obj_field(&mut fd, shared);
    fd.push(0);
    let fillers: Vec<u64> = (0..filler).map(|_| b.instance(string, &fd)).collect();
    let route = mk(&mut b, b"/api/orders", 0);
    let tenant = mk(&mut b, &[0xE5, 0x65, 0x2C, 0x67], 1);
    let mut d = Vec::new();
    obj_field(&mut d, route);
    obj_field(&mut d, tenant);
    d.extend_from_slice(&4242i64.to_be_bytes());
    d.extend_from_slice(&1_700_000_000_123i64.to_be_bytes());
    let h = b.instance(holder_c, &d);
    let farr = b.obj_array(string, &fillers);
    b.class_with_static_root("app/Fillers", "all", farr, &[]);
    let harr = b.obj_array(holder_c, &[h]);
    b.class_with_static_root("app/Root", "holders", harr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    f
}

const CTX_QUERY: &str = "SELECT toString(h.route) AS route, toString(h.tenant) AS tenant, \
     h.threadId AS tid, h.startMillis AS start FROM jfr.context.JfrContextHolder h";

/// A primitive field next to `toString()` used to come back null.
#[test]
fn primitive_fields_next_to_to_string() {
    let f = context_dump(0);
    assert_eq!(
        q(&f, CTX_QUERY),
        ["/api/orders|\u{65e5}\u{672c}|4242|1700000000123"]
    );
    // order of the columns does not matter
    assert_eq!(
        q(
            &f,
            "SELECT h.threadId AS tid, toString(h.route) AS route FROM jfr.context.JfrContextHolder h"
        ),
        ["4242|/api/orders"]
    );
}

/// The scan-time String capture is capped; Strings of objects that sit after the
/// cap in the heap (a real dump has millions) used to read as null.
#[test]
fn string_fields_past_the_capture_cap() {
    let f = context_dump(500_050);
    let want = ["/api/orders|\u{65e5}\u{672c}|4242|1700000000123"];
    // explicit finite cap: the overflow is recovered by the second capture scan
    assert_eq!(qa(&f, &OLD_STRING_CAP, CTX_QUERY), want);
    // default (unlimited): no overflow at all
    assert_eq!(q(&f, CTX_QUERY), want);
}

/// Only `java.lang.String` is captured: a class with the same `value`/`coder`
/// shape (StringBuilder) sharing the String's array must not change the text.
#[test]
fn non_string_class_with_value_field_is_not_captured() {
    let mut b = HeapBuilder::new();
    let string = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let sb = b.class(
        "java/lang/StringBuilder",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let holder_c = b.class("app/Holder", &[("route", T_OBJECT)]);
    let arr = b.prim_array(8, b"/api/x");
    let mut d = Vec::new();
    obj_field(&mut d, arr);
    d.push(0);
    let s = b.instance(string, &d);
    // same array, different coder byte: a conflict if StringBuilder were captured
    let mut d2 = Vec::new();
    obj_field(&mut d2, arr);
    d2.push(1);
    let _sb = b.instance(sb, &d2);
    let mut d = Vec::new();
    obj_field(&mut d, s);
    let h = b.instance(holder_c, &d);
    let harr = b.obj_array(holder_c, &[h]);
    b.class_with_static_root("app/Root", "holders", harr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    assert_eq!(
        q(&f, "SELECT toString(h.route) FROM app.Holder h"),
        ["/api/x"]
    );
}

/// Reported bug: `toString(n.key.value)` (the String's backing array, MAT style)
/// and the same inside a UNION returned NULL for every row.
#[test]
fn tostring_of_backing_array_path() {
    let f = dump();
    // h1.route = latin; h3.name = String whose array is missing.
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.route.value) FROM app.Holder h WHERE h.route IS NOT NULL"
        ),
        ["/api/caf\u{e9}", "null"]
    );
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.ctx.route.value) FROM app.Holder h WHERE h.ctx IS NOT NULL"
        ),
        ["/api/caf\u{e9}"]
    );
}

#[test]
fn tostring_of_backing_array_path_in_union() {
    let f = dump();
    let r = q(
        &f,
        "SELECT toString(h.route.value) AS T, h.@usedHeapSize AS S FROM app.Holder h WHERE h.ctx IS NOT NULL \
         UNION (SELECT toString(c.route.value) AS T, c.@usedHeapSize AS S FROM app.Ctx c)",
    );
    assert_eq!(r.len(), 2, "{r:?}");
    assert!(r.iter().all(|x| x.starts_with("/api/caf")), "{r:?}");
}

/// Value path (`toString(h.route.value)`) after the scan-time capture overflowed:
/// the re-capture must also want Strings whose *array* is the walk target.
#[test]
fn value_path_past_the_capture_cap() {
    let f = context_dump(500_050);
    let oql = "SELECT toString(h.route.value) AS r, toString(h.tenant.value) AS t \
               FROM jfr.context.JfrContextHolder h";
    let want = ["/api/orders|\u{65e5}\u{672c}"];
    assert_eq!(qa(&f, &OLD_STRING_CAP, oql), want);
    assert_eq!(q(&f, oql), want);
}

/// UTF-16 (coder 1) backing arrays decode through the value path too, and the
/// String / array forms agree row by row.
#[test]
fn value_path_utf16_and_agrees_with_string_form() {
    let f = dump();
    let a = q(&f, "SELECT toString(h.name) FROM app.Holder h");
    let b = q(&f, "SELECT toString(h.name.value) FROM app.Holder h");
    assert_eq!(a, b);
    assert!(b.contains(&"\u{65e5}\u{672c}x".to_string()), "{b:?}");
}

/// The text is usable everywhere an expression is: WHERE, ORDER BY, GROUP BY, COUNT.
#[test]
fn value_path_in_where_group_order() {
    let f = dump();
    assert_eq!(
        q(
            &f,
            "SELECT toString(h.name.value) FROM app.Holder h WHERE toString(h.name.value) LIKE \".*caf.*\""
        ),
        ["/api/caf\u{e9}"]
    );
    assert_eq!(
        q(
            &f,
            "SELECT COUNT(*) FROM app.Holder h WHERE toString(h.route.value) = \"/api/caf\u{e9}\""
        ),
        ["1"]
    );
    let r = q(
        &f,
        "SELECT toString(h.route.value) AS r, COUNT(*) AS c FROM app.Holder h \
         WHERE h.route IS NOT NULL GROUP BY toString(h.route.value)",
    );
    assert!(r.iter().any(|x| x.starts_with("/api/caf\u{e9}|")), "{r:?}");
    let ordered = query_table(
        f.path().to_str().unwrap(),
        "SELECT toString(h.name.value) AS n FROM app.Holder h WHERE h.name IS NOT NULL ORDER BY n",
    );
    let col: Vec<&str> = ordered.rows.iter().map(|r| r[0].as_str()).collect();
    // NULL (a String whose backing array is missing) sorts first ascending.
    assert_eq!(
        col,
        ["null", "/api/caf\u{e9}", "\u{65e5}\u{672c}x"],
        "ORDER BY on the decoded text"
    );
}

/// An empty String (`""`, null backing array in some VMs) yields "" or null via
/// the value path, never an object rendering.
#[test]
fn value_path_empty_string_and_non_string_value_field() {
    let mut b = HeapBuilder::new();
    let string = b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    );
    let atomic = b.class(
        "java/util/concurrent/atomic/AtomicReference",
        &[("value", T_OBJECT)],
    );
    let holder_c = b.class("app/Holder", &[("s", T_OBJECT), ("a", T_OBJECT)]);
    let empty_arr = b.prim_array(8, b"");
    let mut d = Vec::new();
    obj_field(&mut d, empty_arr);
    d.push(0);
    let empty = b.instance(string, &d);
    // AtomicReference.value -> a plain object: toString(h.a.value) is that object's
    // normal rendering, not a decoded String.
    let target = b.instance(holder_c, &[0; 16]);
    let mut d = Vec::new();
    obj_field(&mut d, target);
    let at = b.instance(atomic, &d);
    let mut d = Vec::new();
    obj_field(&mut d, empty);
    obj_field(&mut d, at);
    let h = b.instance(holder_c, &d);
    let harr = b.obj_array(holder_c, &[h]);
    b.class_with_static_root("app/Root", "holders", harr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    let r = q(
        &f,
        "SELECT toString(h.s.value) FROM app.Holder h WHERE h.a IS NOT NULL",
    );
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(
        r[0].is_empty() || r[0] == "null",
        "empty String value path: {r:?}"
    );
    let r = q(
        &f,
        "SELECT toString(h.a.value) FROM app.Holder h WHERE h.a IS NOT NULL",
    );
    assert_eq!(r.len(), 1);
    assert!(r[0].starts_with("app.Holder @ 0x"), "{r:?}");
}

/// `toString(h.bytes)` / `toString(h.chars)`: a `byte[]` / `char[]` that no String
/// owns prints its text (UTF-8 / UTF-16) instead of `byte[] @ 0x...`.
#[test]
fn tostring_of_unowned_primitive_arrays() {
    let mut b = HeapBuilder::new();
    let obj = b.class("java/lang/Object", &[]);
    let buf_c = b.class("app/Buf", &[("bytes", T_OBJECT), ("chars", T_OBJECT)]);
    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect() };
    let bytes1 = b.prim_array(8, "h\u{e9}llo w\u{f6}rld \u{65e5}".as_bytes());
    let chars1 = b.prim_array(5, &utf16("\u{65e5}\u{672c}\u{8a9e}x"));
    let empty = b.prim_array(8, b"");
    let mk = |b: &mut HeapBuilder, x: u64, y: u64| {
        let mut d = Vec::new();
        obj_field(&mut d, x);
        obj_field(&mut d, y);
        b.instance(buf_c, &d)
    };
    let h1 = mk(&mut b, bytes1, chars1);
    let h2 = mk(&mut b, empty, 0);
    let h3 = mk(&mut b, 0, 0);
    let arr = b.obj_array(obj, &[h1, h2, h3]);
    b.class_with_static_root("app/Root", "all", arr, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();

    assert_eq!(
        q(&f, "SELECT toString(h.bytes) FROM app.Buf h"),
        ["", "h\u{e9}llo w\u{f6}rld \u{65e5}", "null"]
    );
    assert_eq!(
        q(&f, "SELECT toString(h.chars) FROM app.Buf h"),
        ["null", "null", "\u{65e5}\u{672c}\u{8a9e}x"]
    );
}
