//! OQL: `java.lang.String` fields read through a reference
//! (`h.route`, `toString(h.route)`, `h.ctx.route`) on small synthetic dumps.

use heap_builder::{HeapBuilder, T_BYTE, T_OBJECT, obj_field};

#[path = "common/heap_builder.rs"]
mod heap_builder;
#[allow(dead_code)]
#[path = "common/table_matcher.rs"]
mod table_matcher;
use table_matcher::query_table;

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
    assert_eq!(
        q(&f, CTX_QUERY),
        ["/api/orders|\u{65e5}\u{672c}|4242|1700000000123"]
    );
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
