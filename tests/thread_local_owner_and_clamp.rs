//! CHANGELOG [Unreleased]:
//! * thread-local leak suspects carry `owner_thread_local_class` (JSON + Markdown);
//! * collection sizes declared as `long` are clamped to the Java `int` range.

use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};

#[path = "common/heap_builder.rs"]
mod heap_builder;
use heap_builder::{HeapBuilder, int_field, obj_field};

const T_OBJ: u8 = 2;
const T_INT: u8 = 10;
const T_LONG: u8 = 11;

fn analyze(bytes: Vec<u8>) -> Report {
    let src = HprofSource::from_bytes(bytes, "synthetic.hprof");
    hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default())
        .expect("analysis")
        .0
}

/// A big padded chain held ONLY through a ThreadLocalMap entry of a thread —
/// no static field anywhere.
fn thread_local_held_chain() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let (depth, pad) = (40usize, 400usize);
    let mut fields: Vec<(&str, u8)> = vec![("child", T_OBJ)];
    for i in 0..pad {
        fields.push((Box::leak(format!("pad{i}").into_boxed_str()), T_INT));
    }
    let node = b.class("scenarios/SessionData", &fields);
    let mut child = 0u64;
    for _ in 0..depth {
        let id = b.fresh_id();
        let mut d = Vec::new();
        obj_field(&mut d, child);
        for i in 0..pad {
            int_field(&mut d, 0x5A5A_0000 + i as i32);
        }
        b.instance_at(id, node, &d);
        child = id;
    }
    let object = b.class("java/lang/Object", &[]);
    let reference = b.class_with_super("java/lang/ref/Reference", object, &[("referent", T_OBJ)]);
    let weak = b.class_with_super("java/lang/ref/WeakReference", reference, &[]);
    let entry_class = b.class_with_super(
        "java/lang/ThreadLocal$ThreadLocalMap$Entry",
        weak,
        &[("value", T_OBJ)],
    );
    let mut d = Vec::new();
    obj_field(&mut d, child); // value
    obj_field(&mut d, 0); // referent = null (stale key)
    let entry = b.instance(entry_class, &d);
    let thread_class = b.class("java/lang/Thread", &[("target", T_OBJ)]);
    let mut d = Vec::new();
    obj_field(&mut d, entry);
    let thread = b.instance(thread_class, &d);
    b.thread_root(thread);
    b.build()
}

#[test]
fn thread_local_suspect_names_the_value_class_in_json_and_markdown() {
    let r = analyze(thread_local_held_chain());
    let json = serde_json::to_value(&r).unwrap();
    let suspects = json["leaks"]["suspects"].as_array().expect("suspects");
    let s = suspects
        .iter()
        .find(|s| {
            s["owner_thread_local_class"]
                .as_str()
                .is_some_and(|c| !c.is_empty())
        })
        .unwrap_or_else(|| panic!("no suspect carries owner_thread_local_class: {suspects:#?}"));
    assert!(
        s["owner_thread_local_class"]
            .as_str()
            .unwrap()
            .contains("SessionData"),
        "{s:#?}"
    );
    // Thread-local owner is only reported when there is no static owner.
    assert_eq!(s["owner_static_class"].as_str().unwrap_or(""), "");
    let md = hprof_analyzer::render_report_section(&r, "leaks");
    assert!(
        md.contains("Held via a ThreadLocal (value `scenarios.SessionData`)"),
        "Markdown lacks the thread-local note:\n{md}"
    );
    assert!(!md.contains("Reachable from static field"), "{md}");
}

#[test]
fn static_owned_suspect_has_no_thread_local_owner() {
    let mut b = HeapBuilder::new();
    heap_builder::build_static_cache_owner_scenario(
        &mut b,
        "com/example/LeakyService",
        "CACHE",
        40,
        400,
    );
    let r = analyze(b.build());
    let json = serde_json::to_value(&r).unwrap();
    for s in json["leaks"]["suspects"].as_array().unwrap() {
        assert_eq!(
            s["owner_thread_local_class"].as_str().unwrap_or(""),
            "",
            "{s:#?}"
        );
    }
}

fn long_field(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_be_bytes());
}

/// `size` declared `long` = 2^40 (and 2^62, a CHM base count): the per-object
/// `@collectionSize` is clamped to `i32::MAX`, sums cannot overflow.
#[test]
fn long_size_fields_are_clamped_to_the_int_range() {
    let mut b = HeapBuilder::new();
    let hashmap = b.class("java/util/HashMap", &[("table", T_OBJ), ("size", T_LONG)]);
    let chm = b.class(
        "java/util/concurrent/ConcurrentHashMap",
        &[
            ("table", T_OBJ),
            ("baseCount", T_LONG),
            ("counterCells", T_OBJ),
        ],
    );
    let mut anchors = Vec::new();
    for sz in [1i64 << 40, i64::MAX, 5] {
        let mut d = Vec::new();
        obj_field(&mut d, 0);
        long_field(&mut d, sz);
        anchors.push(b.instance(hashmap, &d));
    }
    let mut d = Vec::new();
    obj_field(&mut d, 0);
    long_field(&mut d, 1i64 << 40);
    obj_field(&mut d, 0);
    anchors.push(b.instance(chm, &d));
    let arr_class = b.class("[Ljava/lang/Object;", &[]);
    let arr = b.obj_array(arr_class, &anchors);
    b.class_with_static_root("com/x/Holder", "ROOT", arr, &[]);

    let path = std::env::temp_dir().join(format!("hpa_long_size_{}.hprof", std::process::id()));
    std::fs::write(&path, b.build()).unwrap();
    let run = |class: &str| -> Vec<i64> {
        let res = hprof_analyzer::run_oql_query(
            path.to_str().unwrap(),
            &format!("SELECT @collectionSize FROM {class}"),
            false,
            &AnalyzeOptions::default(),
        )
        .expect("query");
        assert!(res[0].error.is_none(), "{:?}", res[0].error);
        let mut v: Vec<i64> = res[0]
            .rows
            .iter()
            .map(|r| match &r[0] {
                hprof_analyzer::query::model::QueryValue::Int(i) => *i,
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        v.sort();
        v
    };
    let max = i32::MAX as i64;
    assert_eq!(run("java.util.HashMap"), vec![5, max, max]);
    assert_eq!(run("java.util.concurrent.ConcurrentHashMap"), vec![max]);
    let _ = std::fs::remove_file(&path);
}
