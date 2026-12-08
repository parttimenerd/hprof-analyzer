//! Derived collection sizes (`@collectionSize`) for collections whose element
//! count is not a plain `int` field on the object itself: wrappers that
//! delegate (Properties, Collections$Unmodifiable*, SetFromMap), array-length
//! sizes (Arrays$ArrayList), atomic counters (LinkedBlockingQueue),
//! ConcurrentHashMap's baseCount + CounterCells, and EnumSet bitmasks.
//!
//! Synthetic dumps mirror the JDK 11/21/26 field layouts (verified with
//! `javap -p`). Before this, `Properties` read as size 0 (it extends Hashtable,
//! whose fields it does not use) and ConcurrentHashMap had no size at all.

use hprof_analyzer::AnalyzeOptions;
use hprof_analyzer::query::model::QueryValue;

#[path = "common/heap_builder.rs"]
#[allow(dead_code)]
mod heap_builder;

use heap_builder::{HeapBuilder, int_field, obj_field};

const T_OBJ: u8 = 2;
const T_INT: u8 = 10;
const T_LONG: u8 = 11;

fn long_field(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_be_bytes());
}

/// Builds the zoo; every collection holds 37 elements (EnumSet: 3).
fn build_zoo() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let n = 37usize;

    // ConcurrentHashMap: baseCount + Σ counterCells[i].value.
    let chm = b.class(
        "java/util/concurrent/ConcurrentHashMap",
        &[
            ("table", T_OBJ),
            ("baseCount", T_LONG),
            ("counterCells", T_OBJ),
        ],
    );
    let cell = b.class(
        "java/util/concurrent/ConcurrentHashMap$CounterCell",
        &[("value", T_LONG)],
    );
    let cell_arr = b.class("[Ljava/util/concurrent/ConcurrentHashMap$CounterCell;", &[]);
    let mut cells = Vec::new();
    for v in [5i64, 2] {
        let mut d = Vec::new();
        long_field(&mut d, v);
        cells.push(b.instance(cell, &d));
    }
    let cells_id = b.obj_array(cell_arr, &cells);
    let mut d = Vec::new();
    obj_field(&mut d, 0);
    long_field(&mut d, 30);
    obj_field(&mut d, cells_id);
    let chm_contended = b.instance(chm, &d); // 30 + 5 + 2

    // Properties extends Hashtable; its entries live in `map` (a CHM).
    let hashtable = b.class("java/util/Hashtable", &[("table", T_OBJ), ("count", T_INT)]);
    let props = b.class_with_super("java/util/Properties", hashtable, &[("map", T_OBJ)]);
    let mut d = Vec::new();
    obj_field(&mut d, 0);
    long_field(&mut d, n as i64);
    obj_field(&mut d, 0);
    let props_chm = b.instance(chm, &d);
    let mut d = Vec::new();
    obj_field(&mut d, props_chm); // Properties.map (own field first)
    obj_field(&mut d, 0); // Hashtable.table (unused by Properties)
    int_field(&mut d, 0); // Hashtable.count (unused by Properties)
    b.instance(props, &d);

    // LinkedBlockingQueue.count is an AtomicInteger. One atomic is dumped
    // BEFORE its queue and one AFTER, to cover both record orders.
    let atomic = b.class(
        "java/util/concurrent/atomic/AtomicInteger",
        &[("value", T_INT)],
    );
    let lbq = b.class(
        "java/util/concurrent/LinkedBlockingQueue",
        &[("count", T_OBJ)],
    );
    let mut d = Vec::new();
    int_field(&mut d, n as i32);
    let early_atomic = b.instance(atomic, &d);
    let mut d = Vec::new();
    obj_field(&mut d, early_atomic);
    b.instance(lbq, &d);
    let late_atomic = b.fresh_id();
    let mut d = Vec::new();
    obj_field(&mut d, late_atomic);
    b.instance(lbq, &d);
    let mut d = Vec::new();
    int_field(&mut d, n as i32);
    b.instance_at(late_atomic, atomic, &d);

    // Arrays.asList: size = a.length.
    let obj_arr = b.class("[Ljava/lang/Object;", &[]);
    let elems = vec![0u64; n];
    let backing = b.obj_array(obj_arr, &elems);
    let as_list = b.class("java/util/Arrays$ArrayList", &[("a", T_OBJ)]);
    let mut d = Vec::new();
    obj_field(&mut d, backing);
    let as_list_id = b.instance(as_list, &d);

    // Collections.unmodifiableList(Arrays.asList(...)): delegate chain.
    let unmod_coll = b.class(
        "java/util/Collections$UnmodifiableCollection",
        &[("c", T_OBJ)],
    );
    let unmod_list = b.class_with_super(
        "java/util/Collections$UnmodifiableList",
        unmod_coll,
        &[("list", T_OBJ)],
    );
    let mut d = Vec::new();
    obj_field(&mut d, as_list_id); // UnmodifiableList.list (own field first)
    obj_field(&mut d, as_list_id); // UnmodifiableCollection.c
    b.instance(unmod_list, &d);

    // Collections.newSetFromMap(HashMap of 37).
    let hashmap = b.class("java/util/HashMap", &[("table", T_OBJ), ("size", T_INT)]);
    let mut d = Vec::new();
    obj_field(&mut d, 0);
    int_field(&mut d, n as i32);
    let hm = b.instance(hashmap, &d);
    let set_from_map = b.class(
        "java/util/Collections$SetFromMap",
        &[("m", T_OBJ), ("s", T_OBJ)],
    );
    let mut d = Vec::new();
    obj_field(&mut d, hm);
    obj_field(&mut d, 0);
    b.instance(set_from_map, &d);

    // EnumSet.of(a, c, d): popcount of the bitmask.
    let enum_set = b.class("java/util/RegularEnumSet", &[("elements", T_LONG)]);
    let mut d = Vec::new();
    long_field(&mut d, 0b1101);
    b.instance(enum_set, &d);

    let _ = chm_contended;
    b.build()
}

fn sizes_of(class: &str) -> Vec<QueryValue> {
    let path = std::env::temp_dir().join(format!(
        "coll_sizes_{}_{}.hprof",
        std::process::id(),
        class.replace(['.', '$'], "_")
    ));
    std::fs::write(&path, build_zoo()).expect("write temp hprof");
    let results = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        &format!("SELECT @collectionSize FROM {class}"),
        false,
        &AnalyzeOptions::default(),
    )
    .expect("OQL query failed");
    let _ = std::fs::remove_file(&path);
    let r = &results[0];
    assert!(r.error.is_none(), "{class}: query error {:?}", r.error);
    r.rows.iter().map(|row| row[0].clone()).collect()
}

fn assert_sizes(class: &str, want: &[i64]) {
    let mut got: Vec<QueryValue> = sizes_of(class);
    got.sort_by_key(|v| format!("{v:?}"));
    let want: Vec<QueryValue> = want.iter().map(|&v| QueryValue::Int(v)).collect();
    assert_eq!(got, want, "@collectionSize for {class}");
}

#[test]
fn concurrent_hash_map_counts_base_plus_counter_cells() {
    // 30 + 5 + 2 for the contended map, 37 for the one behind Properties.
    assert_sizes("java.util.concurrent.ConcurrentHashMap", &[37, 37]);
}

#[test]
fn properties_size_comes_from_its_internal_map_not_hashtable() {
    assert_sizes("java.util.Properties", &[37]);
}

#[test]
fn linked_blocking_queue_reads_atomic_count_in_either_record_order() {
    assert_sizes("java.util.concurrent.LinkedBlockingQueue", &[37, 37]);
}

#[test]
fn arrays_as_list_uses_backing_array_length() {
    assert_sizes("java.util.Arrays$ArrayList", &[37]);
}

#[test]
fn unmodifiable_wrapper_delegates_through_chain() {
    assert_sizes("java.util.Collections$UnmodifiableList", &[37]);
}

#[test]
fn set_from_map_delegates_to_its_map() {
    assert_sizes("java.util.Collections$SetFromMap", &[37]);
}

#[test]
fn regular_enum_set_counts_bitmask() {
    assert_sizes("java.util.RegularEnumSet", &[3]);
}
