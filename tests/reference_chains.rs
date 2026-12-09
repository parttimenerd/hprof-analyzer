//! Reference-chain clustering (`Report.reference_chains`): instances of a class
//! grouped by the dominator chain, read as classes, that keeps them alive.
//!
//! The synthetic dump holds 3,300 `test.Str` objects along three known chains:
//!   A: HolderA (static) → Object[] → Node → Str        × 2,000
//!   B: HolderB (static) → Object[] → Str               × 1,000
//!   C: HolderC (static) → Object[] → ListNode×4 → Str  ×   300
//! so every cluster, count and collapse marker can be asserted exactly.

use hprof_analyzer::{AnalyzeOptions, HprofSource};

#[path = "common/heap_builder.rs"]
mod heap_builder;

use heap_builder::{HeapBuilder, T_INT, T_OBJECT, int_field, obj_field};

const A: usize = 2_000;
const B: usize = 1_000;
const C: usize = 300; // lists of 4 ListNodes, one Str at the end of each

fn build() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let str_cls = b.class("test/Str", &[("v", T_INT)]);
    let node_cls = b.class("test/Node", &[("s", T_OBJECT)]);
    let list_cls = b.class("test/ListNode", &[("next", T_OBJECT), ("s", T_OBJECT)]);
    let obj_arr = b.class("[Ljava/lang/Object;", &[]);
    let new_str = |b: &mut HeapBuilder, v: i32| {
        let mut d = Vec::new();
        int_field(&mut d, v);
        b.instance(str_cls, &d)
    };

    // A: array of Nodes, each holding one Str.
    let mut nodes = Vec::with_capacity(A);
    for i in 0..A {
        let s = new_str(&mut b, i as i32);
        let mut d = Vec::new();
        obj_field(&mut d, s);
        nodes.push(b.instance(node_cls, &d));
    }
    let arr_a = b.obj_array(obj_arr, &nodes);
    b.class_with_static_root("test/HolderA", "items", arr_a, &[]);

    // B: array holding Strs directly.
    let strs: Vec<u64> = (0..B).map(|i| new_str(&mut b, i as i32)).collect();
    let arr_b = b.obj_array(obj_arr, &strs);
    b.class_with_static_root("test/HolderB", "items", arr_b, &[]);

    // C: lists of 4 ListNodes; only the LAST node of each list holds a Str,
    // so every C-Str sits below ListNode×4 (a repeated class → one "×" step).
    let mut heads = Vec::with_capacity(C);
    for i in 0..C {
        let s = new_str(&mut b, i as i32);
        let mut next = 0u64;
        for depth in 0..4 {
            let mut d = Vec::new();
            obj_field(&mut d, next);
            obj_field(&mut d, if depth == 0 { s } else { 0 });
            next = b.instance(list_cls, &d);
        }
        heads.push(next);
    }
    let arr_c = b.obj_array(obj_arr, &heads);
    b.class_with_static_root("test/HolderC", "items", arr_c, &[]);
    b.build()
}

fn chains() -> Vec<hprof_analyzer::report::ReferenceChainClass> {
    let src = HprofSource::from_bytes(build(), "refchains");
    let (report, _) =
        hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default()).unwrap();
    report.reference_chains
}

#[test]
fn string_like_class_is_clustered_by_its_three_chains() {
    let all = chains();
    let s = all
        .iter()
        .find(|c| c.pretty_class == "test.Str")
        .unwrap_or_else(|| {
            panic!(
                "test.Str not clustered; got {:?}",
                all.iter().map(|c| &c.pretty_class).collect::<Vec<_>>()
            )
        });
    assert_eq!(s.instances, (A + B + C) as u64);
    assert_eq!(s.examined, (A + B + C) as u64);
    assert_eq!(s.distinct_chains, 3, "{:#?}", s.clusters);

    let tail = |k: usize| {
        s.clusters[k]
            .chain
            .iter()
            .rev()
            .take(3)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
    };
    // Largest first: A (2,000), then B (1,000), then C (300).
    assert_eq!(s.clusters[0].count, A as u64);
    assert_eq!(tail(0), ["java.lang.Object[]", "test.Node", "test.Str"]);
    assert_eq!(s.clusters[1].count, B as u64);
    assert_eq!(s.clusters[1].chain.last().unwrap(), "test.Str");
    assert_eq!(
        s.clusters[1].chain[s.clusters[1].chain.len() - 2],
        "java.lang.Object[]"
    );
    assert_eq!(s.clusters[2].count, C as u64);
    assert_eq!(
        tail(2),
        ["java.lang.Object[]", "test.ListNode×", "test.Str"],
        "repeated ListNode collapses to one step"
    );

    // Shares add up; shallow bytes are exact per cluster.
    let pct: f64 = s.clusters.iter().map(|c| c.pct_of_examined).sum();
    assert!((pct - 100.0).abs() < 1e-9, "{pct}");
    let shallow: u64 = s.clusters.iter().map(|c| c.shallow).sum();
    assert_eq!(shallow, s.shallow);
    assert!(s.clusters.iter().all(|c| !c.truncated));
}

#[test]
fn chains_start_at_a_top_level_dominator_and_differ_by_holder() {
    let all = chains();
    let s = all.iter().find(|c| c.pretty_class == "test.Str").unwrap();
    // Each chain has the class itself at the end and something above it.
    for c in &s.clusters {
        assert!(c.chain.len() >= 2, "{:?}", c.chain);
    }
    // The three chains are distinct.
    let mut sigs: Vec<_> = s.clusters.iter().map(|c| c.chain.clone()).collect();
    sigs.sort();
    sigs.dedup();
    assert_eq!(sigs.len(), 3);
}

#[test]
fn classes_below_the_instance_threshold_are_not_clustered() {
    let all = chains();
    // HolderA/B/C class objects and the three arrays are far below 1,000 instances.
    for c in &all {
        assert!(
            c.instances >= 1_000,
            "{} has only {} instances",
            c.pretty_class,
            c.instances
        );
    }
    // test.ListNode (1,200 instances) qualifies and is reported too.
    assert!(all.iter().any(|c| c.pretty_class == "test.ListNode"));
}
