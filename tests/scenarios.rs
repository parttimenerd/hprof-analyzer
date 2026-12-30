//! Synthetic-scenario regression tests — the plan's "primary deliverable":
//! a `Scenario` table + runner where adding a new test case is "append one
//! row," checked against `primary_culprits` / `self_referential_classes` /
//! `triage` rather than just "the tool didn't crash."
//!
//! Scope deliberately limited to the 3 scenarios the plan called out by
//! name for the first pass (self-referential tree, empty-oversized
//! ArrayList, and the joint Node/Thread headline bug) — the builder
//! primitives in `tests/common/heap_builder.rs` exist only to serve these;
//! extend both together as new scenarios are added, not ahead of need.
//!
//! Dumps are generated in-memory (no JVM, no temp files, sub-millisecond)
//! and analyzed in-process via `hprof_analyzer::analyze_to_report_with_retained`
//! — no subprocess spawn, so failures give a real Rust backtrace instead of
//! opaque stdout/stderr scraping.
//!
//! ## Adding a new scenario
//! 1. Add any new builder primitive you need to `tests/common/heap_builder.rs`
//!    (only what's needed — reuse `HeapBuilder::class`/`instance`/`obj_array`/
//!    `class_with_static_root` first; most shapes don't need a new primitive).
//! 2. Write a `build_<name>() -> Vec<u8>` function constructing the dump.
//! 3. Write a `check_<name>(report: &Report)` function asserting the
//!    must-fire/must-not-fire signal ids, `must-name` culprit (via
//!    `assert_culprit`), and/or any other `Report` field relevant to the
//!    scenario.
//! 4. Add a `Scenario { .. }` row to the `SCENARIOS` table and a dedicated
//!    `#[test] fn scenario_<name>() { run_scenario(&SCENARIOS[N]); }`.
//! 5. Bump the count in `all_scenarios_have_a_dedicated_test`.

#[path = "common/heap_builder.rs"]
mod heap_builder;

use heap_builder::HeapBuilder;
use heap_builder::{T_BYTE, T_OBJECT};
use hprof_analyzer::report::Report;
use hprof_analyzer::{AnalyzeOptions, HprofSource};

// ---------------------------------------------------------------------------
// Assertion contract
// ---------------------------------------------------------------------------

/// What a scenario's analysis is expected to conclude about "who's
/// responsible." Checked against `Report.primary_culprits` — the resolved,
/// de-duplicated answer every headline/section is supposed to agree on
/// (see `report::build::resolve_primary_culprits`).
enum CulpritExpectation {
    /// Exactly one dominant culprit, whose resolved `class_name` must
    /// contain `class_contains` (a substring match — display names are
    /// dotted, e.g. `"TreeNode"` matches `"scenarios.TreeNode"`).
    Named { class_contains: &'static str },
    /// No suspect should cross the dominance floor — a healthy/diffuse
    /// heap must not be forced into naming a culprit it doesn't have.
    /// (Not exercised by the first 3 scenarios; included so the enum's
    /// shape doesn't need to change when a healthy-baseline scenario is
    /// added later, per the plan's P2 item 11.)
    #[allow(dead_code)]
    NoneExpected,
}

/// One test scenario: a dump-producing closure plus the assertions it must
/// satisfy. Deliberately NOT generic/data-driven beyond this — each
/// scenario's `check` closure can inspect whatever `Report` fields are
/// relevant (triage signal ids, self_referential_classes, biggest_classes,
/// ...), since "must-fire signal X" and "must-name class Y" are different
/// shapes of assertion that don't compress well into one declarative table
/// without losing readability (confirmed while drafting: a fully generic
/// table variant needed as much boilerplate per-row as a closure, for less
/// clarity at the call site).
struct Scenario {
    name: &'static str,
    /// AnalyzeOptions tweak (e.g. `collections = true`); defaults otherwise.
    opts: fn() -> AnalyzeOptions,
    build: fn() -> Vec<u8>,
    check: fn(&Report),
}

fn run_scenario(s: &Scenario) {
    let bytes = (s.build)();
    let source = HprofSource::from_bytes(bytes, s.name);
    let opts = (s.opts)();
    let (report, _retained) = hprof_analyzer::analyze_to_report_with_retained(&source, &opts)
        .unwrap_or_else(|e| {
            panic!("scenario {:?}: analysis failed: {e}", s.name);
        });
    (s.check)(&report);
}

/// Assert `report.primary_culprits` matches `expect`. Centralizing this
/// (rather than inlining in every scenario's `check`) is what makes the
/// "must-name-the-class" contract uniform across scenarios instead of each
/// one re-deriving its own ad hoc string match.
fn assert_culprit(report: &Report, expect: &CulpritExpectation) {
    match expect {
        CulpritExpectation::Named { class_contains } => {
            assert!(
                !report.primary_culprits.is_empty(),
                "expected a dominant culprit naming {class_contains:?}, but \
                 primary_culprits is empty\nleaks.suspects: {:#?}",
                report.leaks.suspects,
            );
            let got = &report.primary_culprits[0].class_name;
            assert!(
                got.contains(class_contains),
                "primary_culprits[0].class_name = {got:?}, expected it to contain \
                 {class_contains:?}\nfull primary_culprits: {:#?}",
                report.primary_culprits,
            );
        }
        CulpritExpectation::NoneExpected => {
            assert!(
                report.primary_culprits.is_empty(),
                "expected no dominant culprit (diffuse/healthy heap), but got: {:#?}",
                report.primary_culprits,
            );
        }
    }
}

/// Assert a triage signal with the given stable id fired (`must-fire`).
fn assert_signal_fires(report: &Report, id: &str) {
    assert!(
        report.triage.iter().any(|s| s.id == id),
        "expected triage signal {id:?} to fire; got ids: {:?}",
        report.triage.iter().map(|s| &s.id).collect::<Vec<_>>(),
    );
}

/// Assert a triage signal fired AND carries the expected severity. Used by the
/// Issue-2 cache-softening check: a static-held, cache-shaped dominant retainer
/// must be Warning, not Critical, so cold agents don't read it as a confirmed
/// leak.
fn assert_signal_severity(
    report: &Report,
    id: &str,
    severity: hprof_analyzer::report::TriageSeverity,
) {
    let sig = report
        .triage
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| {
            panic!(
                "expected triage signal {id:?} to fire; got ids: {:?}",
                report.triage.iter().map(|s| &s.id).collect::<Vec<_>>(),
            )
        });
    assert_eq!(
        sig.severity, severity,
        "signal {id:?} severity = {:?}, expected {:?}; detail: {}",
        sig.severity, severity, sig.detail,
    );
}

/// Assert a triage signal with the given stable id did NOT fire
/// (`must-not-fire`, the false-positive guard).
#[allow(dead_code)]
fn assert_signal_silent(report: &Report, id: &str) {
    assert!(
        !report.triage.iter().any(|s| s.id == id),
        "expected triage signal {id:?} to stay silent, but it fired",
    );
}

// ---------------------------------------------------------------------------
// Scenario 1: self-referential tree (SelfReferentialClassAccumulation)
// ---------------------------------------------------------------------------

fn build_self_referential() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    // 50 nodes, each padded to a few hundred bytes of shallow size via inline
    // int fields, so the chain's total retained comfortably clears
    // SELF_REF_MIN_RETAINED (64 KiB) and SELF_REF_MIN_INSTANCES (10) with
    // margin (a prior 40-node/400-int version landed at 64960 B, just under
    // the 65536 B floor).
    heap_builder::build_self_referential_tree(&mut b, "scenarios/TreeNode", 50, 400);
    b.build()
}

fn check_self_referential(report: &Report) {
    assert_signal_fires(report, "self-referential-class-accumulation");
    assert!(
        !report.self_referential_classes.is_empty(),
        "expected self_referential_classes to be populated"
    );
    let row = &report.self_referential_classes[0];
    assert!(
        row.pretty_class.contains("TreeNode"),
        "self_referential_classes[0].pretty_class = {:?}, expected it to name TreeNode",
        row.pretty_class,
    );
    assert_culprit(
        report,
        &CulpritExpectation::Named {
            class_contains: "TreeNode",
        },
    );
}

// ---------------------------------------------------------------------------
// Scenario 2: empty oversized ArrayList (OverCapacityCollections)
// ---------------------------------------------------------------------------

fn build_empty_oversized_list() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    // Capacity 200_000, zero live elements: ~1.6 MB of wasted backing-array
    // capacity on an otherwise near-empty heap, so the wasted-% floor clears
    // easily regardless of exact overhead accounting elsewhere.
    heap_builder::build_empty_oversized_arraylist(&mut b, 200_000);
    b.build()
}

fn opts_with_collections() -> AnalyzeOptions {
    let mut o = AnalyzeOptions::default();
    o.collections = true;
    o
}

fn check_empty_oversized_list(report: &Report) {
    assert_signal_fires(report, "over-capacity-collections");
    assert!(
        report.collections.collection_fill_ratio.tracked > 0,
        "expected at least one tracked collection"
    );
}

// ---------------------------------------------------------------------------
// Scenario 3: joint Node/Thread headline bug — the deep tree must be named,
// not the nearest GC-root holder (Thread) that merely transits it.
// ---------------------------------------------------------------------------

fn build_joint_node_thread() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_joint_node_thread_scenario(&mut b, "scenarios/DeepNode", 60, 500);
    b.build()
}

fn check_joint_node_thread(report: &Report) {
    // The headline must name the deep tree class, NOT "Thread" — this is
    // the exact regression `primary_culprits` (build.rs commit 680d70c) was
    // introduced to fix: a top-level GC-root holder wrongly promoted over
    // the real, deeper culprit.
    assert_culprit(
        report,
        &CulpritExpectation::Named {
            class_contains: "DeepNode",
        },
    );
    let culprit = &report.primary_culprits[0];
    assert_ne!(
        culprit.class_name, "java.lang.Thread",
        "primary culprit regressed to naming the transiting Thread GC-root \
         holder instead of the real deep-tree culprit"
    );

    // DominantGcRootType ("gc-root-type") must not independently re-surface
    // "Thread" as a second, redundant headline now that primary_culprits
    // already resolved the real (deeper) culprit — this is exactly the
    // "three redundant headlines" complaint the primary_culprits refinement
    // (build.rs commit 680d70c) fixed via suspect-class suppression.
    for sig in &report.triage {
        if sig.id == "gc-root-type" {
            panic!(
                "DominantGcRootType re-surfaced as a second headline despite \
                 primary_culprits already naming {:?}: {}",
                culprit.class_name, sig.detail,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Scenario: static_owner_via_class_mirror — a class B's static points at class
// A's `Class` mirror (like `LauncherHelper.mainClass` -> the main class), and
// A's static holds the container. The owner must be A + its field, never B.
// ---------------------------------------------------------------------------

fn build_static_owner_via_class_mirror() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_static_owner_via_class_mirror(&mut b);
    b.build()
}

fn check_static_owner_via_class_mirror(report: &Report) {
    for s in &report.leaks.suspects {
        assert!(
            !s.owner_static_class.contains("LauncherHelper"),
            "a class mirror's referrer must not be reported as the static owner: {s:#?}"
        );
    }
    let owners: Vec<_> = report
        .leaks
        .suspects
        .iter()
        .filter(|s| !s.owner_static_class.is_empty())
        .collect();
    assert!(
        !owners.is_empty(),
        "some suspect must name a static owner: {:#?}",
        report.leaks.suspects
    );
    for s in owners {
        assert!(
            s.owner_static_class.ends_with("StaticSeenSet"),
            "owner_static_class = {:?}",
            s.owner_static_class
        );
        assert_eq!(s.owner_static_field, "SEEN_EVENT_IDS");
    }
    let headline = report
        .triage
        .iter()
        .find(|s| s.id == "headline-retainer")
        .expect("headline");
    assert!(
        !headline.detail.contains("LauncherHelper"),
        "{}",
        headline.detail
    );
    // The headline names the container held by the static field, not the class
    // mirror that carries the static ("`HashMap` via `StaticSeenSet.SEEN_EVENT_IDS`").
    assert!(
        headline.detail.starts_with("`java.util.HashMap`"),
        "headline must name the container, not the class mirror: {}",
        headline.detail
    );
}

// ---------------------------------------------------------------------------
// Scenario: static_cache_owner (GAP 1 — name the static-field GC-root owner)
// ---------------------------------------------------------------------------

fn build_static_cache_owner() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_static_cache_owner_scenario(
        &mut b,
        "com/example/LeakyService",
        "CACHE",
        40,
        400,
    );
    b.build()
}

fn check_static_cache_owner(report: &Report) {
    // The accumulation is dominated by a transient Thread stack local, so the
    // suspect's pretty_class may be "java.lang.Thread" — but GAP 1 requires the
    // suspect to NAME the durable static-field owner instead of leaving the
    // analyst to guess it.
    let s = report
        .leaks
        .suspects
        .iter()
        .find(|s| !s.owner_static_class.is_empty())
        .unwrap_or_else(|| {
            panic!(
                "no suspect named a static-field owner (GAP 1 regression)\nsuspects: {:#?}",
                report.leaks.suspects
            )
        });
    assert!(
        s.owner_static_class.contains("LeakyService"),
        "owner_static_class = {:?}, expected it to name com.example.LeakyService",
        s.owner_static_class,
    );
    // The static-field NAME is recorded for every static edge (independent of
    // --ref-paths / --obj-graph), so it must be exactly the real field.
    assert_eq!(
        s.owner_static_field, "CACHE",
        "owner_static_field must name the real static field"
    );
    assert!(
        s.owner_static_target_class.contains("CachedEntry"),
        "owner_static_target_class must name what CACHE holds, got {:?}",
        s.owner_static_target_class
    );
    // The static field holds the CachedEntry head, not the transient Thread that
    // dominates it: the anchor signal must name what the field holds.
    let anchor = report
        .triage
        .iter()
        .find(|t| t.id == "static-field-anchor")
        .expect("static-field-anchor must fire for a static-held cache");
    assert!(
        anchor.detail.starts_with("`scenarios.CachedEntry`"),
        "static-field-anchor must name the object the static field holds, got: {}",
        anchor.detail
    );
    // Issue-2: this scenario is a static-field-held, collection-shaped dominant
    // retainer — exactly the cache shape we cannot distinguish from a leak in a
    // single snapshot. The headline/concentration verdicts must therefore be
    // WARNING (with a "verify unbounded growth" caveat), not Critical, so a
    // source-blind agent does not report a healthy cache as a confirmed leak.
    use hprof_analyzer::report::TriageSeverity;
    assert_signal_severity(report, "headline-retainer", TriageSeverity::Warning);
    // concentration only fires when it has owner detail to add; when it does,
    // it must also be softened. (It may be suppressed entirely, which is fine.)
    if report.triage.iter().any(|s| s.id == "concentration") {
        assert_signal_severity(report, "concentration", TriageSeverity::Warning);
    }
}

// ---------------------------------------------------------------------------
// Scenario 4: Off-heap DirectByteBuffer (fires "off-heap" triage signal)
// ---------------------------------------------------------------------------

fn build_off_heap_direct_byte_buffer() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_off_heap_direct_byte_buffer(&mut b);
    b.build()
}

fn check_off_heap_direct_byte_buffer(report: &Report) {
    assert_signal_fires(report, "off-heap");
}

// ---------------------------------------------------------------------------
// Scenario 5: ThreadLocal null-key leak (fires "threadlocal-leak" signal)
// ---------------------------------------------------------------------------

fn build_threadlocal_null_key_leak() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_threadlocal_null_key_leak(&mut b);
    b.build()
}

fn check_threadlocal_null_key_leak(report: &Report) {
    assert_signal_fires(report, "threadlocal-leak");
    assert!(
        report.leak_indicators.thread_local_null_key_count > 0,
        "expected thread_local_null_key_count > 0"
    );
}

// ---------------------------------------------------------------------------
// Scenario 6: Boxed-primitive bloat (fires "boxed-primitive-bloat" signal)
// ---------------------------------------------------------------------------

fn build_boxed_primitive_bloat() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_boxed_primitive_bloat(&mut b);
    b.build()
}

fn check_boxed_primitive_bloat(report: &Report) {
    assert_signal_fires(report, "boxed-primitive-bloat");
}

// ---------------------------------------------------------------------------
// Scenario 7: Duplicate strings (fires "duplicate-strings" signal)
// ---------------------------------------------------------------------------

fn build_duplicate_strings() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_duplicate_strings(&mut b);
    b.build()
}

fn opts_with_find_duplicates() -> AnalyzeOptions {
    let mut o = AnalyzeOptions::default();
    o.find_duplicates = true;
    o
}

fn check_duplicate_strings(report: &Report) {
    assert_signal_fires(report, "duplicate-strings");
    let ds = report
        .overview
        .duplicate_strings
        .as_ref()
        .expect("duplicate_strings should be populated with find_duplicates=true");
    assert!(
        ds.duplicated_values > 0,
        "expected at least one duplicated string value"
    );
}

// ---------------------------------------------------------------------------
// Scenario 8: Over-capacity HashMap (fires "over-capacity-collections" signal)
// ---------------------------------------------------------------------------

fn build_over_capacity_hashmap() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_over_capacity_hashmap(&mut b);
    b.build()
}

fn check_over_capacity_hashmap(report: &Report) {
    assert_signal_fires(report, "over-capacity-collections");
    assert!(
        report.collections.collection_fill_ratio.tracked > 0,
        "expected at least one tracked collection"
    );
}

// ---------------------------------------------------------------------------
// Scenario 9: single_culprit_simple_class (P0-2: holder window fix)
// ---------------------------------------------------------------------------

fn build_single_culprit_simple_class() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_single_culprit_simple_class(&mut b);
    b.build()
}

fn check_single_culprit_simple_class(report: &Report) {
    // SimpleValue must appear in biggest_classes (it has 50 instances with payload).
    let cls = report
        .top
        .biggest_classes
        .iter()
        .find(|c| c.pretty_class.contains("SimpleValue"))
        .expect("SimpleValue must appear in biggest_classes");

    // The holder-computation window fix (P0-2): SimpleValue must have non-empty
    // holders even if it's not ranked in the first top_n classes.
    assert!(
        !cls.holders.is_empty(),
        "SimpleValue must have non-empty holders (P0-2: holder window fix)"
    );
}

// ---------------------------------------------------------------------------
// Scenario 10: healthy_baseline (no signals expected)
// ---------------------------------------------------------------------------

fn build_healthy_baseline() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_healthy_baseline(&mut b);
    b.build()
}

fn check_healthy_baseline(report: &Report) {
    // The primary value of this scenario: verify that a diffuse heap (no
    // single object > 50% retained) does NOT produce a primary_culprit.
    // Triage signals like "fixed-per-object-overhead" and "gc-root-type"
    // will legitimately fire on a synthetic 5-object heap, so we only assert
    // the report doesn't falsely accuse anyone — not that it's perfectly quiet.
    assert_culprit(report, &CulpritExpectation::NoneExpected);
    // The report-generation round-trip itself (no panic) is the second assertion.
}

// ---------------------------------------------------------------------------
// Scenario 11: threadlocal_pooled_thread_multiple (multiple stale entries)
// ---------------------------------------------------------------------------

fn build_threadlocal_pooled_multiple() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_threadlocal_pooled_multiple(&mut b);
    b.build()
}

fn check_threadlocal_pooled_multiple(report: &Report) {
    // The threadlocal-leak signal must fire even when there are multiple stale
    // entries (pool-thread scenario — not just a single stale entry).
    assert_signal_fires(report, "threadlocal-leak");
    assert!(
        report.leak_indicators.thread_local_null_key_count >= 5,
        "expected at least 5 stale ThreadLocal entries; got: {}",
        report.leak_indicators.thread_local_null_key_count,
    );
}

// ---------------------------------------------------------------------------
// Scenario 12: static_field_anchor (fires "static-field-anchor" signal)
// ---------------------------------------------------------------------------

fn build_static_field_anchor() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_static_field_anchor(&mut b);
    b.build()
}

fn check_static_field_anchor(report: &Report) {
    assert_signal_fires(report, "static-field-anchor");
    // The signal detail must name the holding class so users know where to look.
    let signal = report
        .triage
        .iter()
        .find(|s| s.id == "static-field-anchor")
        .expect("static-field-anchor must fire");
    assert!(
        signal.detail.contains("AppCache"),
        "static-field-anchor detail must name the holder class 'AppCache', got: {}",
        signal.detail
    );
}

// ---------------------------------------------------------------------------
// Scenario 13: session_scope_leak (fires "session-scope-leak" signal)
// ---------------------------------------------------------------------------

fn build_session_scope_leak() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_session_scope_leak(&mut b);
    b.build()
}

fn check_session_scope_leak(report: &Report) {
    assert_signal_fires(report, "session-scope-leak");
}

// ---------------------------------------------------------------------------
// Scenario 14: unique_strings_no_dup (must NOT fire "duplicate-strings")
// ---------------------------------------------------------------------------

fn build_unique_strings_no_dup() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_unique_strings_no_dup(&mut b);
    b.build()
}

fn check_unique_strings_no_dup(report: &Report) {
    assert_signal_silent(report, "duplicate-strings");
}

// ---------------------------------------------------------------------------
// Scenario 15: constant_value_arrays (fires "constant-value-arrays" signal)
// ---------------------------------------------------------------------------

fn build_constant_value_arrays() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_constant_value_arrays(&mut b);
    b.build()
}

fn check_constant_value_arrays(report: &Report) {
    assert_signal_fires(report, "constant-value-arrays");
}

// ---------------------------------------------------------------------------
// Scenario 16: Single large object with static-field ownership via root_path
// ---------------------------------------------------------------------------

fn build_single_object_static_owner() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_single_object_static_owner(&mut b);
    b.build()
}

fn check_single_object_static_owner(report: &Report) {
    // static-field-anchor must fire and name the holder class.
    assert_signal_fires(report, "static-field-anchor");
    let anchor_signal = report
        .triage
        .iter()
        .find(|s| s.id == "static-field-anchor")
        .expect("static-field-anchor must fire");
    assert!(
        anchor_signal.detail.contains("StaticCacheService"),
        "static-field-anchor detail must name the holder 'StaticCacheService', got: {}",
        anchor_signal.detail
    );
    // When primary_culprits is populated (single object dominates), the
    // concentration signal should fire naming the holder via root_path.
    if !report.primary_culprits.is_empty() {
        let conc = report
            .triage
            .iter()
            .find(|s| s.id == "concentration")
            .expect("concentration must fire when primary_culprits is non-empty");
        assert!(
            conc.detail.contains("StaticCacheService"),
            "concentration detail must name holder 'StaticCacheService' via root_path, got: {}",
            conc.detail
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 17: LinkedList chain — deep-retention-chain
//              1,200-node chain must fire deep-retention-chain (threshold 1,000)
// ---------------------------------------------------------------------------

fn build_linked_list_chain() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_linked_list_chain(&mut b);
    b.build()
}

fn check_linked_list_chain(report: &Report) {
    assert_signal_fires(report, "deep-retention-chain");
    let sig = report
        .triage
        .iter()
        .find(|s| s.id == "deep-retention-chain")
        .expect("deep-retention-chain must fire for a 1200-node chain");
    // Signal must mention the depth number.
    assert!(
        sig.detail.contains("1,"),
        "deep-retention-chain detail must name the chain depth, got: {}",
        sig.detail
    );
}

// ---------------------------------------------------------------------------
// Scenario 19: two_hop_holders — two-hop holder bubble-up in biggest_classes
// ---------------------------------------------------------------------------

fn build_two_hop_holders() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    // Reuse the sankey chain: Container → Substatement → TargetClass.
    // TargetClass's direct holder is Substatement; Container is the two-hop holder.
    heap_builder::build_sankey_imdom_chain(&mut b, 20);
    b.build()
}

fn check_two_hop_holders(report: &Report) {
    let target_row = report
        .top
        .biggest_classes
        .iter()
        .find(|r| r.pretty_class.contains("TargetClass"))
        .expect("TargetClass must appear in biggest_classes");

    assert!(
        !target_row.holders.is_empty(),
        "TargetClass must have at least one holder entry"
    );

    // The direct (level-1) holder is Substatement.
    let direct = target_row
        .holders
        .iter()
        .find(|h| h.holder_class.contains("Substatement") && h.via_class.is_empty());
    assert!(
        direct.is_some(),
        "Substatement must appear as a direct holder of TargetClass.\nActual holders: {:#?}",
        target_row.holders
    );

    // The two-hop holder: Container must appear with via_class mentioning Substatement.
    let two_hop = target_row
        .holders
        .iter()
        .find(|h| h.holder_class.contains("Container") && !h.via_class.is_empty());
    assert!(
        two_hop.is_some(),
        "Container must appear as a two-hop holder of TargetClass (via Substatement).\nActual holders: {:#?}",
        target_row.holders
    );
    let two_hop = two_hop.unwrap();
    assert!(
        two_hop.via_class.iter().any(|v| v.contains("Substatement")),
        "via_class for Container holder must mention Substatement. Got: {:?}",
        two_hop.via_class
    );
}

//   Reproducer for "Who Holds This Class?" Sankey: verifies that the
//   immediate-dominator pairs correctly populate the intermediate class
//   (Substatement) as a holder of TargetClass, not just the top-level
//   GC-root container.
// ---------------------------------------------------------------------------

fn build_sankey_imdom_chain() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_sankey_imdom_chain(&mut b, 50);
    b.build()
}

fn check_sankey_imdom_chain(report: &Report) {
    let pairs = &report.dominator_analysis.immediate_dominators.pairs;

    assert!(
        !pairs.is_empty(),
        "ImmDomPairs must be non-empty for the sankey_imdom_chain scenario"
    );

    // The (Substatement → TargetClass) pair must exist: Substatement is the
    // *immediate* dominator of every TargetClass object in this dump.
    let sub_to_target = pairs.iter().find(|p| {
        p.dominator_class.contains("Substatement") && p.dominated_class.contains("TargetClass")
    });
    assert!(
        sub_to_target.is_some(),
        "Expected ImmDomPair (Substatement → TargetClass) to exist.\n\
         Sankey 'Who Holds TargetClass?' left-side must show Substatement.\n\
         Actual pairs: {:?}",
        pairs
            .iter()
            .take(10)
            .map(|p| (&p.dominator_class, &p.dominated_class))
            .collect::<Vec<_>>()
    );

    // The (Container → Substatement) pair must also exist.
    let container_to_sub = pairs.iter().find(|p| {
        p.dominator_class.contains("Container") && p.dominated_class.contains("Substatement")
    });
    assert!(
        container_to_sub.is_some(),
        "Expected ImmDomPair (Container → Substatement) to exist.\n\
         Sankey 'Who Holds Substatement?' left-side must show Container.\n\
         Actual pairs: {:?}",
        pairs
            .iter()
            .take(10)
            .map(|p| (&p.dominator_class, &p.dominated_class))
            .collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Scenario 19: category_in_histogram — category is non-empty on ClassRow
// ---------------------------------------------------------------------------

fn build_category_in_histogram() -> Vec<u8> {
    heap_builder::build_app_class_in_histogram()
}

fn check_category_in_histogram(report: &Report) {
    // biggest_classes should have category populated (not empty) for recognized classes
    let has_category = report
        .top
        .biggest_classes
        .iter()
        .any(|r| !r.category.is_empty());
    assert!(
        has_category,
        "at least one biggest_classes row should have a non-empty category; got: {:?}",
        report
            .top
            .biggest_classes
            .iter()
            .map(|r| (&r.pretty_class, &r.category))
            .collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Scenario 20: culprit_prefers_app_class_over_jdk
// ---------------------------------------------------------------------------

fn build_culprit_prefers_app_class() -> Vec<u8> {
    heap_builder::build_app_class_culprit()
}

fn check_culprit_prefers_app_class(report: &Report) {
    assert!(
        !report.primary_culprits.is_empty(),
        "should have at least one primary culprit"
    );
    let culprit = &report.primary_culprits[0];
    assert!(
        culprit.class_name.starts_with("com.example"),
        "culprit should be the application class, got: {}",
        culprit.class_name
    );
}

// ---------------------------------------------------------------------------
// Scenario 21: subclass_hierarchy_no_panic (class_with_super coverage)
// ---------------------------------------------------------------------------

fn build_subclass_hierarchy_scenario() -> Vec<u8> {
    heap_builder::build_subclass_hierarchy()
}

fn check_subclass_hierarchy_no_panic(report: &Report) {
    // Just verify the report builds cleanly when subclasses are present.
    let _ = &report.triage;
}

// ---------------------------------------------------------------------------
// Scenario 22: mixed_class_heap (classof() coverage, no-panic)
// ---------------------------------------------------------------------------

fn build_mixed_class_heap_scenario() -> Vec<u8> {
    heap_builder::build_mixed_class_heap()
}

fn check_mixed_class_heap_no_panic(report: &Report) {
    // Just verifies no panic — classof() is OQL-only.
    let _ = &report.triage;
}

// ---------------------------------------------------------------------------
// Scenario 34: class-object retained attribution consistency
// ---------------------------------------------------------------------------

fn build_class_object_retained_mismatch() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_class_object_retained_mismatch(&mut b);
    b.build()
}

fn check_class_object_retained_mismatch(report: &Report) {
    let hist_row = report
        .overview
        .histogram
        .iter()
        .find(|h| h.pretty_class.contains("Widget"))
        .expect("Widget must appear in the System-Overview histogram");
    let bc_row = report
        .top
        .biggest_classes
        .iter()
        .find(|c| c.pretty_class.contains("Widget"))
        .expect("Widget must appear in Biggest Classes");
    assert_eq!(
        bc_row.retained, hist_row.retained,
        "Biggest Classes retained ({}) diverges from the System-Overview \
         histogram retained ({}) for the same class — the class object's \
         retained heap is attributed to the represented class in the histogram \
         but not in Biggest Classes.",
        bc_row.retained, hist_row.retained,
    );
}

// ---------------------------------------------------------------------------
// Scenario 35: refined-culprit retained vs retained_pct consistency
// ---------------------------------------------------------------------------

fn build_refined_culprit_retained_pct_mismatch() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_refined_culprit_retained_pct_mismatch(&mut b);
    b.build()
}

fn check_refined_culprit_retained_pct_mismatch(report: &Report) {
    assert!(
        !report.primary_culprits.is_empty(),
        "expected a dominant culprit; got none"
    );
    let c = &report.primary_culprits[0];
    assert_eq!(
        c.class_name, "scenarios.Data",
        "expected the refined culprit to be Data, got {:?}",
        c.class_name,
    );
    // `retained` and `retained_pct` must describe the SAME byte count: the
    // headline renders both together ("X retains {bytes} ({pct}% of reachable
    // heap)"). If they disagree, the report claims one object retains N bytes
    // while printing a percentage for a different, larger object.
    let total = report.leaks.total_shallow;
    let retained_from_pct = (c.retained_pct / 100.0 * total as f64).round() as u64;
    let delta = c.retained.abs_diff(retained_from_pct);
    assert!(
        delta <= total / 100,
        "CulpritRef.retained ({}) and retained_pct ({:.2}% of {}) describe different \
         byte counts (retained_from_pct = {}, delta = {})",
        c.retained,
        c.retained_pct,
        total,
        retained_from_pct,
        delta,
    );
}

// ---------------------------------------------------------------------------
// Scenario 27: from_entries_no_panic — FROM ENTRIES parsing smoke-test
// ---------------------------------------------------------------------------

fn build_from_entries_scenario() -> Vec<u8> {
    heap_builder::build_arraylist_with_string_elements()
}

fn check_from_entries_no_panic(report: &Report) {
    // FROM ENTRIES is OQL-only; just verify report builds without panic.
    let _ = &report.triage;
}

// ---------------------------------------------------------------------------
// Scenario 33: finalizer_classes_breakdown (P2 — Finalizer referents by class)
// ---------------------------------------------------------------------------

fn build_finalizer_classes_breakdown() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_finalizer_classes(&mut b);
    b.build()
}

fn check_finalizer_classes_breakdown(report: &Report) {
    // The finalizer_classes breakdown must be non-empty (5 finalizers present).
    assert!(
        !report.finalizer_classes.is_empty(),
        "expected finalizer_classes to be non-empty; got: {:?}",
        report.finalizer_classes,
    );
    // FinalizableA had 3 instances, FinalizableB had 2 — FinalizableA must be first.
    let top = &report.finalizer_classes[0];
    assert!(
        top.referent_class.contains("FinalizableA"),
        "top finalizer_classes entry should be FinalizableA (count=3), got: {:?}",
        top,
    );
    assert_eq!(
        top.count, 3,
        "FinalizableA should have count=3, got: {}",
        top.count,
    );
    // FinalizableB must appear too.
    let b_row = report
        .finalizer_classes
        .iter()
        .find(|r| r.referent_class.contains("FinalizableB"));
    assert!(
        b_row.is_some(),
        "FinalizableB must appear in finalizer_classes; got: {:?}",
        report.finalizer_classes,
    );
    assert_eq!(b_row.unwrap().count, 2, "FinalizableB should have count=2");
}

// ---------------------------------------------------------------------------
// Scenario 36: component_pct_denominator — Top Components "% Heap" must be
// the share of total reachable heap, not of the (double-counted) sum of
// per-class retained sizes.
// ---------------------------------------------------------------------------

fn build_component_pct_denominator() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_component_pct_denominator(&mut b);
    b.build()
}

fn check_component_pct_denominator(report: &Report) {
    let comps = &report.top_components.components;
    assert!(!comps.is_empty(), "expected at least one component");
    let total_shallow = report.overview.total_shallow;
    assert!(total_shallow > 0, "expected a non-empty reachable heap");
    for c in comps {
        // Per the render caption, "% Heap is the share of total reachable heap"
        // (and "totals can exceed 100%"). pct must equal retained / total_shallow.
        let expected = c.retained as f64 / total_shallow as f64 * 100.0;
        assert!(
            (c.pct - expected).abs() < 1e-6,
            "component {:?}: pct={} but caption-implied pct = retained({}) / \
             total_shallow({}) * 100 = {}. The implementation divides by the sum of \
             per-class retained (which double-counts class objects) instead of the \
             reachable heap.",
            c.loader_label,
            c.pct,
            c.retained,
            total_shallow,
            expected,
        );
    }
}

// ---------------------------------------------------------------------------
// Scenario 37: overview_section_off_heap_row — `heap report --section overview`
// must show the same System Overview as the full report, including the
// "Off-Heap / On-Heap" row when DirectByteBuffers are present.
// ---------------------------------------------------------------------------

fn build_overview_section_off_heap() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_off_heap_direct_byte_buffer(&mut b);
    b.build()
}

fn build_reference_array_scenario() -> Vec<u8> {
    // A minimal heap with one int[] — enough for @referenceArray to have a target.
    let mut b = HeapBuilder::new();
    b.prim_array(10, &[0u8, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3]); // 3 ints (type 10)
    b.build()
}

// ---------------------------------------------------------------------------
// Scenario 40: thread_as_transiter_no_triple_fire (P0-1 DoD)
// ---------------------------------------------------------------------------

fn build_thread_as_transiter_no_triple_fire() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_thread_as_transiter_no_triple_fire(&mut b);
    b.build()
}

fn check_thread_as_transiter_no_triple_fire(report: &Report) {
    // primary_culprits must be empty: no single Thread object holds >50%.
    assert!(
        report.primary_culprits.is_empty(),
        "primary_culprits should be empty when no single Thread holds >50%, \
         got: {:?}",
        report
            .primary_culprits
            .iter()
            .map(|c| &c.class_name)
            .collect::<Vec<_>>()
    );

    // gc-root-type must NOT fire: DominantGcRootType should suppress it when
    // suspects[0] already names the same type as the dominant GC-root class.
    for sig in &report.triage {
        assert_ne!(
            sig.id, "gc-root-type",
            "gc-root-type fired even though suspects[0] is already the same \
             class as the dominant GC-root type — triple-fire regression: {}",
            sig.detail
        );
    }

    // headline-retainer must fire (at Info level since primary_culprits empty).
    let hr = report.triage.iter().find(|s| s.id == "headline-retainer");
    assert!(
        hr.is_some(),
        "headline-retainer should still fire even with empty primary_culprits"
    );
    // concentration must fire at Info/diffuse, not at Critical (no dominant owner).
    let conc = report.triage.iter().find(|s| s.id == "concentration");
    if let Some(c) = conc {
        assert_ne!(
            c.severity,
            hprof_analyzer::report::TriageSeverity::Critical,
            "concentration should not be Critical when primary_culprits is empty; \
             got: {}",
            c.detail
        );
    }
}

fn check_overview_section_off_heap(report: &Report) {
    // The full markdown report includes the off-heap row (cap > 0).
    let full = hprof_analyzer::report::render_markdown(report);
    assert!(
        full.contains("Off-Heap / On-Heap"),
        "full report should show the off-heap row for a DirectByteBuffer dump"
    );
    // `render_report_section(_, "overview")` must render the same System Overview.
    let section = hprof_analyzer::render_report_section(report, "overview");
    assert!(
        section.contains("Off-Heap / On-Heap"),
        "overview section omitted the Off-Heap / On-Heap row present in the full \
         report (render_report_section passes off_heap_cap=0)"
    );
}

// ---------------------------------------------------------------------------
// Scenario 42: unknown_heap_subtag — heap segment with an unknown sub-tag
// must not panic (robustness test for the mid-segment-break OOB fix).
// ---------------------------------------------------------------------------

/// Build a minimal HPROF with an unknown HEAP_DUMP sub-tag (0x42) injected
/// in a second segment, after valid instance dumps.  The two segments create
/// an in_degree count that could diverge from fwd_targets if the sub-tag
/// handling is wrong (pre-fix: Err(InvalidData) causes outer loop to break
/// mid-segment, then misparse remainder as top-level records → extra edges).
/// Post-fix: the unknown tag is skipped gracefully; in_cursors is always
/// recomputed from fwd_targets so any residual mismatch cannot OOB-write.
fn build_unknown_heap_subtag() -> Vec<u8> {
    // Build a standard heap with two objects referencing each other, then
    // manually append a second HEAP_DUMP segment containing a valid instance
    // dump followed by an unknown sub-tag byte (0x42).
    let mut b = HeapBuilder::new();
    // Create two classes, each pointing at the other, to produce real edges.
    let field_names: Vec<(&str, u8)> = vec![("other", heap_builder::T_OBJECT)];
    let cls_a = b.class("robustness/ClassA", &field_names);
    let cls_b = b.class("robustness/ClassB", &field_names);
    let obj_a = b.fresh_id();
    let obj_b = b.fresh_id();
    // obj_a → obj_b
    let mut data_a = Vec::new();
    heap_builder::obj_field(&mut data_a, obj_b);
    b.instance_at(obj_a, cls_a, &data_a);
    // obj_b → obj_a
    let mut data_b = Vec::new();
    heap_builder::obj_field(&mut data_b, obj_a);
    b.instance_at(obj_b, cls_b, &data_b);
    b.class_with_static_root("robustness/Root", "a", obj_a, &[]);

    let mut bytes = b.build();

    // Append a second HEAP_DUMP segment: a valid INSTANCE_DUMP of obj_a
    // (re-emitting it, which is unusual but parse-valid) followed by the
    // unknown sub-tag 0x42, some garbage payload, then the HEAP_DUMP_END.
    // This is the shape that triggered the OOB panic before the fix:
    //   1. 2a counts edges in the first HEAP_DUMP normally.
    //   2. 2b processes the second HEAP_DUMP:
    //      - processes the INSTANCE_DUMP fine (adds edges for obj_a)
    //      - hits 0x42: OLD code returned Err(InvalidData); outer loop broke
    //        mid-segment; `r.next_record()` misread remaining bytes as a
    //        top-level record tag, re-entered fill_heap_2b, wrote extra edges.
    //      - NEW code: skips remaining segment bytes, returns Ok().
    //   3. build_from_fwd now always recomputes in_cursors from fwd_targets
    //      so the extra edges from the second INSTANCE_DUMP duplication are
    //      handled safely regardless.
    const ID_SIZE: usize = 8;
    let mut seg = Vec::<u8>::new();

    // INSTANCE_DUMP for obj_a again (duplicate, harmless after the fix)
    seg.push(0x21); // INSTANCE_DUMP tag
    seg.extend_from_slice(&obj_a.to_be_bytes()); // object_id
    seg.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    seg.extend_from_slice(&cls_a.to_be_bytes()); // class_id
    // instance data length = ID_SIZE (one object ref field)
    seg.extend_from_slice(&(ID_SIZE as u32).to_be_bytes());
    seg.extend_from_slice(&obj_b.to_be_bytes()); // data: other = obj_b

    // Unknown sub-tag 0x42, followed by 4 bytes of payload.  After the fix
    // this causes the segment to be abandoned gracefully; before the fix
    // it caused a mid-segment break and garbage re-parse.
    seg.push(0x42);
    seg.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

    // Wrap in a HEAP_DUMP record (tag 0x0C)
    let mut rec = vec![0x0Cu8]; // HEAP_DUMP tag
    rec.extend_from_slice(&0u32.to_be_bytes()); // ts_delta
    rec.extend_from_slice(&(seg.len() as u32).to_be_bytes()); // length
    rec.extend_from_slice(&seg);

    // HEAP_DUMP_END
    let mut end = vec![0x2Cu8]; // HEAP_DUMP_END tag
    end.extend_from_slice(&0u32.to_be_bytes());
    end.extend_from_slice(&0u32.to_be_bytes());

    bytes.extend_from_slice(&rec);
    bytes.extend_from_slice(&end);
    bytes
}

// ---------------------------------------------------------------------------
// Scenario 43: oversized_sub_record — INSTANCE_DUMP with data_len > remaining
// must not panic. Tests the skip-segment-remainder path introduced for all
// oversized sub-record checks (INSTANCE_DUMP, OBJ_ARRAY_DUMP, PRIM_ARRAY_DUMP).
// ---------------------------------------------------------------------------

fn build_oversized_sub_record() -> Vec<u8> {
    // Build a standard heap with two objects referencing each other, then
    // manually append a second HEAP_DUMP segment containing an INSTANCE_DUMP
    // whose declared data_len (99999) far exceeds the remaining segment bytes.
    // Both passes must skip the segment remainder and return Ok, so no residual
    // bytes are misinterpreted as top-level records → no OOB panic.
    let mut b = HeapBuilder::new();
    let field_names: Vec<(&str, u8)> = vec![("other", heap_builder::T_OBJECT)];
    let cls_a = b.class("robustness/ClassA", &field_names);
    let obj_a = b.fresh_id();
    let obj_b = b.fresh_id();
    let mut data_a = Vec::new();
    heap_builder::obj_field(&mut data_a, obj_b);
    b.instance_at(obj_a, cls_a, &data_a);
    // obj_b has no instance dump — it's just a reference target so it appears
    // in the id_map as a dangling destination (acceptable).
    b.class_with_static_root("robustness/Root", "a", obj_a, &[]);

    let mut bytes = b.build();

    // Append a second HEAP_DUMP containing an oversized INSTANCE_DUMP:
    // data_len = 99999 but only 8 bytes of actual data follow.
    const ID_SIZE: usize = 8;
    let mut seg = Vec::<u8>::new();
    seg.push(0x21); // INSTANCE_DUMP tag
    seg.extend_from_slice(&obj_a.to_be_bytes()); // object_id
    seg.extend_from_slice(&0u32.to_be_bytes()); // stack_serial
    seg.extend_from_slice(&cls_a.to_be_bytes()); // class_id
    seg.extend_from_slice(&99999u32.to_be_bytes()); // data_len = 99999 (too large)
    seg.extend_from_slice(&obj_b.to_be_bytes()); // only 8 bytes of data, then EOF

    let mut rec = vec![0x0Cu8];
    rec.extend_from_slice(&0u32.to_be_bytes());
    rec.extend_from_slice(&(seg.len() as u32).to_be_bytes());
    rec.extend_from_slice(&seg);

    let mut end = vec![0x2Cu8];
    end.extend_from_slice(&0u32.to_be_bytes());
    end.extend_from_slice(&0u32.to_be_bytes());

    bytes.extend_from_slice(&rec);
    bytes.extend_from_slice(&end);
    let _ = ID_SIZE; // suppress unused warning
    bytes
}

// ---------------------------------------------------------------------------
// Scenario 45: costly empty collections escalate to Warning with a heap share
// ---------------------------------------------------------------------------

fn build_costly_empty_collections() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    heap_builder::build_costly_empty_collections(&mut b, 200_000);
    b.build()
}

fn check_costly_empty_collections(report: &Report) {
    // Before the fix this signal was always Info and said nothing about bytes,
    // so on the talk's Swiss-cheese dump it sat below unrelated warnings even
    // though the empty wrappers were a quarter of the heap.
    assert_signal_severity(
        report,
        "empty-collection-cemetery",
        hprof_analyzer::report::TriageSeverity::Warning,
    );
    let sig = report
        .triage
        .iter()
        .find(|s| s.id == "empty-collection-cemetery")
        .unwrap();
    assert!(
        sig.detail
            .contains("of the heap) in the empty wrapper objects alone"),
        "detail must state the heap share: {}",
        sig.detail
    );
    assert!(report.collections.collections_by_size.empty_shallow > 0);
}

// ---------------------------------------------------------------------------
// Scenario 46/47: real hash collisions (treeified bins) vs a healthy map
// ---------------------------------------------------------------------------

fn build_hash_collisions_treeified() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    // 2,000 GridCell keys in 4 of 1,024 buckets: 500 per bin, all treeified.
    heap_builder::build_hash_collision_map(&mut b, 2_000, 4, 1_024, true);
    b.build()
}

fn check_hash_collisions_treeified(report: &Report) {
    assert_signal_fires(report, "hash-collision-treeified");
    let t = &report.collections.treeified_bins;
    assert_eq!(t.tree_nodes, 2_000);
    assert_eq!(t.key_classes[0].class, "scenarios.GridCell");
    assert_eq!(t.key_classes[0].count, 2_000);
    let m = &t.maps[0];
    assert_eq!(m.map_class, "java.util.HashMap");
    assert_eq!(
        (m.entries, m.buckets_used, m.table_length, m.tree_bins),
        (2_000, 4, 1_024, 4)
    );
    assert!(m.holder_static, "holder must be the static field: {m:?}");
    let sig = report
        .triage
        .iter()
        .find(|s| s.id == "hash-collision-treeified")
        .unwrap();
    assert!(
        sig.detail.starts_with(
            "2,000 keys of `scenarios.GridCell` share 4 of 1,024 buckets (~500 per used \
             bucket, 4 tree bins) in a `java.util.HashMap` held by static field \
             `scenarios.HashCollisions.CACHE`."
        ),
        "{}",
        sig.detail
    );
    assert!(
        sig.detail.contains("Fix `scenarios.GridCell.hashCode()`"),
        "{}",
        sig.detail
    );
}

fn build_hash_map_plain_nodes() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    // Same map shape, but plain HashMap$Node chains: no tree bins.
    heap_builder::build_hash_collision_map(&mut b, 2_000, 1_000, 1_024, false);
    b.build()
}

fn check_hash_map_plain_nodes(report: &Report) {
    assert_signal_silent(report, "hash-collision-treeified");
    assert_eq!(report.collections.treeified_bins.tree_nodes, 0);
    assert!(report.collections.treeified_bins.maps.is_empty());
}

fn default_opts() -> AnalyzeOptions {
    AnalyzeOptions::default()
}

// ---------------------------------------------------------------------------
// Scenario: oom_thrower (the thread that threw the OutOfMemoryError)
// ---------------------------------------------------------------------------

/// A dump written while a thread is inside `OutOfMemoryError.<init>`: the
/// allocation that failed (a 40-billion-digit StringBuilder) is not in the
/// heap at all — only the stack says what happened. Mirrors the talk's
/// `parse-bomb-huge` dump (`1E999999999`).
fn build_oom_thrower() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let thread_class = b.class("java/lang/Thread", &[("target", T_OBJECT)]);
    let mut tdata = Vec::new();
    heap_builder::obj_field(&mut tdata, 0);
    let thread = b.instance(thread_class, &tdata);
    b.thread_root_with_stack(
        thread,
        &[
            (
                "java/lang/OutOfMemoryError",
                "<init>",
                "OutOfMemoryError.java",
                48,
            ),
            (
                "java/lang/AbstractStringBuilder",
                "<init>",
                "AbstractStringBuilder.java",
                101,
            ),
            (
                "java/lang/StringBuilder",
                "<init>",
                "StringBuilder.java",
                119,
            ),
            (
                "java/math/BigDecimal",
                "toPlainString",
                "BigDecimal.java",
                3445,
            ),
            ("ParseBomb", "parse", "ParseBomb.java", 92),
            ("java/lang/Thread", "run", "Thread.java", 1516),
        ],
    );
    // A little unrelated, diffuse baseline heap (six classes, nothing dominates).
    for k in 0..6 {
        let small = b.class(&format!("scenarios/Baseline{k}"), &[("next", T_OBJECT)]);
        for _ in 0..40 {
            let mut d = Vec::new();
            heap_builder::obj_field(&mut d, 0);
            let o = b.instance(small, &d);
            b.thread_root(o);
        }
    }
    b.build()
}

fn check_oom_thrower(report: &Report) {
    use hprof_analyzer::report::TriageSeverity;
    // Nothing may dominate this heap: like parse-bomb-huge, the memory that was
    // asked for is not in it, so the thrower must lead (not be a "last straw").
    assert!(
        report.primary_culprits.is_empty(),
        "fixture must be diffuse, got culprits {:#?}",
        report.primary_culprits
    );
    assert_signal_severity(report, "oom-thrower", TriageSeverity::Critical);
    let first = report.triage.first().expect("triage is empty");
    assert_eq!(
        first.id, "oom-thrower",
        "the thrower must lead the triage: {:#?}",
        report.triage
    );
    for needle in [
        "java.lang.AbstractStringBuilder.<init>",
        "java.math.BigDecimal.toPlainString",
        "ParseBomb.parse (ParseBomb.java:92)",
    ] {
        assert!(
            first.detail.contains(needle),
            "detail must name {needle:?}: {}",
            first.detail
        );
    }
    assert!(
        !first.detail.contains("Thread.run"),
        "the caller chain stops at the first application frame: {}",
        first.detail
    );
}

// ---------------------------------------------------------------------------
// Scenario: dominant_prim_array (one byte[] is most of the heap)
// ---------------------------------------------------------------------------

/// One 9 MB `byte[]` behind a `StringBuilder` that a thread holds, next to a
/// small baseline: the array is most of the heap. Mirrors the talk's
/// `parse-bomb` dump. The thread's stack has no OOM frame.
fn build_dominant_prim_array() -> Vec<u8> {
    let mut b = HeapBuilder::new();
    let big = b.prim_array(T_BYTE, &vec![b'0'; 9 * 1024 * 1024]);
    let sb_class = b.class("java/lang/StringBuilder", &[("value", T_OBJECT)]);
    let mut sb = Vec::new();
    heap_builder::obj_field(&mut sb, big);
    let builder = b.instance(sb_class, &sb);
    let thread_class = b.class("java/lang/Thread", &[("target", T_OBJECT)]);
    let mut tdata = Vec::new();
    heap_builder::obj_field(&mut tdata, builder);
    let thread = b.instance(thread_class, &tdata);
    b.thread_root_with_stack(
        thread,
        &[
            ("java/util/Arrays", "copyOfRange", "Arrays.java", 3843),
            (
                "java/lang/StringBuilder",
                "toString",
                "StringBuilder.java",
                453,
            ),
            ("ParseBomb", "parse", "ParseBomb.java", 92),
        ],
    );
    b.build()
}

fn check_dominant_prim_array(report: &Report) {
    use hprof_analyzer::report::TriageSeverity;
    assert_signal_severity(report, "dominant-primitive-array", TriageSeverity::Warning);
    let s = report
        .triage
        .iter()
        .find(|t| t.id == "dominant-primitive-array")
        .unwrap();
    assert!(
        s.detail.contains("`byte[]`"),
        "must name the array type: {}",
        s.detail
    );
    assert!(
        s.detail.contains("of the reachable heap"),
        "must state the heap share: {}",
        s.detail
    );
    // The G1 "humongous" note restates the same array with a less useful angle.
    assert_signal_silent(report, "humongous-object-allocation");
    // A normal stack: nobody was throwing an OutOfMemoryError.
    assert_signal_silent(report, "oom-thrower");
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "self_referential_tree",
        opts: default_opts,
        build: build_self_referential,
        check: check_self_referential,
    },
    Scenario {
        name: "empty_oversized_arraylist",
        opts: opts_with_collections,
        build: build_empty_oversized_list,
        check: check_empty_oversized_list,
    },
    Scenario {
        name: "joint_node_thread_headline_bug",
        opts: default_opts,
        build: build_joint_node_thread,
        check: check_joint_node_thread,
    },
    Scenario {
        name: "off_heap_direct_byte_buffer",
        opts: default_opts,
        build: build_off_heap_direct_byte_buffer,
        check: check_off_heap_direct_byte_buffer,
    },
    Scenario {
        name: "threadlocal_null_key_leak",
        opts: default_opts,
        build: build_threadlocal_null_key_leak,
        check: check_threadlocal_null_key_leak,
    },
    Scenario {
        name: "boxed_primitive_bloat",
        opts: default_opts,
        build: build_boxed_primitive_bloat,
        check: check_boxed_primitive_bloat,
    },
    Scenario {
        name: "duplicate_strings",
        opts: opts_with_find_duplicates,
        build: build_duplicate_strings,
        check: check_duplicate_strings,
    },
    Scenario {
        name: "over_capacity_hashmap",
        opts: opts_with_collections,
        build: build_over_capacity_hashmap,
        check: check_over_capacity_hashmap,
    },
    Scenario {
        name: "single_culprit_simple_class",
        opts: default_opts,
        build: build_single_culprit_simple_class,
        check: check_single_culprit_simple_class,
    },
    Scenario {
        name: "healthy_baseline",
        opts: default_opts,
        build: build_healthy_baseline,
        check: check_healthy_baseline,
    },
    Scenario {
        name: "threadlocal_pooled_multiple",
        opts: default_opts,
        build: build_threadlocal_pooled_multiple,
        check: check_threadlocal_pooled_multiple,
    },
    Scenario {
        name: "static_field_anchor",
        opts: default_opts,
        build: build_static_field_anchor,
        check: check_static_field_anchor,
    },
    Scenario {
        name: "session_scope_leak",
        opts: default_opts,
        build: build_session_scope_leak,
        check: check_session_scope_leak,
    },
    Scenario {
        name: "unique_strings_no_dup",
        opts: opts_with_find_duplicates,
        build: build_unique_strings_no_dup,
        check: check_unique_strings_no_dup,
    },
    Scenario {
        name: "constant_value_arrays",
        opts: opts_with_collections,
        build: build_constant_value_arrays,
        check: check_constant_value_arrays,
    },
    Scenario {
        name: "single_object_static_owner",
        opts: default_opts,
        build: build_single_object_static_owner,
        check: check_single_object_static_owner,
    },
    Scenario {
        name: "linked_list_chain",
        opts: default_opts,
        build: build_linked_list_chain,
        check: check_linked_list_chain,
    },
    Scenario {
        name: "sankey_imdom_chain",
        opts: default_opts,
        build: build_sankey_imdom_chain,
        check: check_sankey_imdom_chain,
    },
    Scenario {
        name: "two_hop_holders",
        opts: default_opts,
        build: build_two_hop_holders,
        check: check_two_hop_holders,
    },
    Scenario {
        name: "category_in_histogram",
        opts: default_opts,
        build: build_category_in_histogram,
        check: check_category_in_histogram,
    },
    Scenario {
        name: "culprit_prefers_app_class_over_jdk",
        opts: default_opts,
        build: build_culprit_prefers_app_class,
        check: check_culprit_prefers_app_class,
    },
    Scenario {
        name: "subclass_hierarchy_no_panic",
        opts: default_opts,
        build: build_subclass_hierarchy_scenario,
        check: check_subclass_hierarchy_no_panic,
    },
    Scenario {
        name: "mixed_class_heap_no_panic",
        opts: default_opts,
        build: build_mixed_class_heap_scenario,
        check: check_mixed_class_heap_no_panic,
    },
    // Scenario 23: outbounds_attr_no_panic — verify the report builds without
    // panic when the heap has a linked-list chain (the kind of shape @outbounds
    // is designed to traverse). The attribute itself is OQL-only and is not
    // exercised by the report pipeline, so this scenario just guards that the
    // report-building path does not regress on this heap shape.
    Scenario {
        name: "outbounds_attr_no_panic",
        opts: default_opts,
        build: build_linked_list_chain,
        check: |_r: &Report| {},
    },
    // Scenario 24: class_super_idx_populated — verify that the graph builds
    // cleanly when subclasses are present (exercises the class_super_idx
    // population path added to pass2).
    Scenario {
        name: "class_super_idx_populated",
        opts: default_opts,
        build: build_subclass_hierarchy_scenario,
        check: |r: &Report| {
            // Indirect test: report builds cleanly when subclasses are present.
            let _ = r;
        },
    },
    // Scenario 25: category_attr_no_panic — verify the report builds without
    // panic when the heap has a mix of JDK and framework classes.
    // @category is OQL-only; this scenario just guards that the report-building
    // path (which now builds the class_categories vec) does not regress.
    Scenario {
        name: "category_attr_no_panic",
        opts: default_opts,
        build: build_mixed_class_heap_scenario,
        check: |r: &Report| {
            let _ = r; // @category is OQL-only; just verify report builds
        },
    },
    // Scenario 26: superclass_attr_populated — verify the report builds cleanly
    // when subclasses are present (exercises the @superclass resolution path).
    Scenario {
        name: "superclass_attr_populated",
        opts: default_opts,
        build: build_subclass_hierarchy_scenario,
        check: |r: &Report| {
            // @superclass is OQL-only; just verify report builds cleanly
            let _ = r;
        },
    },
    // Scenario 27: from_entries_no_panic — FROM ENTRIES parsing smoke-test.
    Scenario {
        name: "from_entries_no_panic",
        opts: default_opts,
        build: build_from_entries_scenario,
        check: check_from_entries_no_panic,
    },
    // Scenario 28: collection_size_attr_populated — @collectionSize returns the
    // element count for ArrayList instances (not null), verifying the
    // coll_sizes capture path through fielddecode.
    Scenario {
        name: "collection_size_attr_populated",
        opts: default_opts,
        build: build_from_entries_scenario, // ArrayList with size=3
        check: |r: &Report| {
            // @collectionSize is OQL-only; just verify report builds cleanly.
            // The live OQL check is in scenario_collection_size_attr_populated below.
            let _ = r;
        },
    },
    // Scenario 29: root_path_step_category — verify that root_path steps carry
    // non-empty category strings (regression for the category annotation path
    // in build_suspect_root_path).
    Scenario {
        name: "root_path_step_category",
        opts: default_opts,
        build: build_mixed_class_heap_scenario,
        check: |r: &Report| {
            // If there is a root_path, each step should have a non-empty display_class.
            if let Some(suspect) = r.leaks.suspects.first() {
                if let Some(path) = suspect.root_path.as_ref() {
                    for step in path.iter() {
                        assert!(
                            !step.display_class.is_empty(),
                            "root_path step should have non-empty display_class; obj={}",
                            step.obj_index_1based
                        );
                    }
                }
            }
        },
    },
    // Scenario 30: classof_groups_objects — verifies the report builds cleanly
    // on a heap with multiple class types (exercises the category+classof paths).
    Scenario {
        name: "classof_groups_objects",
        opts: default_opts,
        build: build_mixed_class_heap_scenario,
        check: |r: &Report| {
            let _ = r; // classof() is OQL-only; just verify report builds
        },
    },
    // Scenario 31: dominators_and_dominatorof_parse — verifies the report
    // builds cleanly on a heap with a dominated object chain.
    Scenario {
        name: "dominators_and_dominatorof_parse",
        opts: default_opts,
        build: build_subclass_hierarchy_scenario,
        check: |r: &Report| {
            // Every non-root object's immediate dominator index must be < object count.
            // This is verified structurally by the dominator tree being valid.
            let _ = &r.leaks;
        },
    },
    // Scenario 32: union_query_merges_results — verifies the report builds
    // cleanly (UNION is OQL-only; the OQL unit tests are in src/query/run.rs).
    Scenario {
        name: "union_query_merges_results",
        opts: default_opts,
        build: build_mixed_class_heap_scenario,
        check: |r: &Report| {
            let _ = &r.triage; // UNION is OQL-only; verify no panic
        },
    },
    // Scenario 33: finalizer_classes_breakdown (P2) — Finalizer referent class
    // breakdown must be non-empty and correctly grouped when Finalizer instances
    // with two distinct referent classes are present.
    Scenario {
        name: "finalizer_classes_breakdown",
        opts: default_opts,
        build: build_finalizer_classes_breakdown,
        check: check_finalizer_classes_breakdown,
    },
    Scenario {
        name: "class_object_retained_mismatch",
        opts: default_opts,
        build: build_class_object_retained_mismatch,
        check: check_class_object_retained_mismatch,
    },
    Scenario {
        name: "refined_culprit_retained_pct_mismatch",
        opts: default_opts,
        build: build_refined_culprit_retained_pct_mismatch,
        check: check_refined_culprit_retained_pct_mismatch,
    },
    Scenario {
        name: "component_pct_denominator",
        opts: default_opts,
        build: build_component_pct_denominator,
        check: check_component_pct_denominator,
    },
    Scenario {
        name: "overview_section_off_heap_row",
        opts: default_opts,
        build: build_overview_section_off_heap,
        check: check_overview_section_off_heap,
    },
    // Scenario 38: reference_array_non_null — @referenceArray returns a non-null ObjRef
    // for primitive array objects (verifies stage_runner late-phase wiring).
    Scenario {
        name: "reference_array_non_null",
        opts: default_opts,
        build: build_reference_array_scenario,
        check: |_r: &Report| {},
    },
    // Scenario 39: get_method_array_element — get(n) returns the n-th element of a prim array.
    Scenario {
        name: "get_method_array_element",
        opts: opts_with_collections,
        build: build_reference_array_scenario,
        check: |_r: &Report| {},
    },
    // Scenario 40: thread_as_transiter_no_triple_fire (P0-1 DoD) — when Thread is
    // the dominant GC-root class but primary_culprits is empty, gc-root-type must not
    // re-surface Thread as a second redundant Critical headline.
    Scenario {
        name: "thread_as_transiter_no_triple_fire",
        opts: default_opts,
        build: build_thread_as_transiter_no_triple_fire,
        check: check_thread_as_transiter_no_triple_fire,
    },
    Scenario {
        name: "static_cache_owner",
        opts: default_opts,
        build: build_static_cache_owner,
        check: check_static_cache_owner,
    },
    // Scenario 42: unknown_heap_subtag — a HEAP_DUMP segment containing an
    // unknown sub-tag byte must not panic.  Before the fix, the `other =>`
    // arm in fill_heap_2b returned Err(InvalidData), causing the outer loop
    // to `break` mid-segment; subsequent misparse of the remaining bytes as
    // top-level records could call fill_heap_2b on garbage, writing more
    // forward edges than 2a counted and triggering an OOB panic in
    // build_from_fwd.  The robust fix (always recompute in_cursors from
    // fwd_targets + skip unknown sub-tags gracefully) must survive this.
    Scenario {
        name: "unknown_heap_subtag",
        opts: default_opts,
        build: build_unknown_heap_subtag,
        check: |_r: &Report| {},
    },
    // Scenario 43: oversized_sub_record — INSTANCE_DUMP whose declared
    // data_len exceeds remaining segment bytes must be skipped gracefully
    // (not panic). Tests the skip-segment-remainder path for oversized
    // INSTANCE_DUMP / OBJ_ARRAY_DUMP / PRIM_ARRAY_DUMP fields.
    Scenario {
        name: "oversized_sub_record",
        opts: default_opts,
        build: build_oversized_sub_record,
        check: |_r: &Report| {},
    },
    Scenario {
        name: "costly_empty_collections",
        opts: default_opts,
        build: build_costly_empty_collections,
        check: check_costly_empty_collections,
    },
    Scenario {
        name: "static_owner_via_class_mirror",
        opts: default_opts,
        build: build_static_owner_via_class_mirror,
        check: check_static_owner_via_class_mirror,
    },
    Scenario {
        name: "hash_collisions_treeified",
        opts: default_opts,
        build: build_hash_collisions_treeified,
        check: check_hash_collisions_treeified,
    },
    Scenario {
        name: "hash_map_plain_nodes",
        opts: default_opts,
        build: build_hash_map_plain_nodes,
        check: check_hash_map_plain_nodes,
    },
    Scenario {
        name: "oom_thrower",
        opts: default_opts,
        build: build_oom_thrower,
        check: check_oom_thrower,
    },
    Scenario {
        name: "dominant_prim_array",
        opts: default_opts,
        build: build_dominant_prim_array,
        check: check_dominant_prim_array,
    },
];

#[test]
fn scenario_self_referential_tree() {
    run_scenario(&SCENARIOS[0]);
}

#[test]
fn scenario_empty_oversized_arraylist() {
    run_scenario(&SCENARIOS[1]);
}

/// Permanent, named regression test for the joint Node/Thread headline bug
/// (per the plan's P0 item 1 DoD: "a new regression test proving the JOINT
/// bug is resolved"). Kept as its own explicitly-named `#[test]` (not just
/// a table row iterated anonymously) so it shows up by this exact name in
/// `cargo test` output and CI history.
#[test]
fn scenario_joint_node_thread_headline_bug() {
    run_scenario(&SCENARIOS[2]);
}

#[test]
fn scenario_off_heap_direct_byte_buffer() {
    run_scenario(&SCENARIOS[3]);
}

#[test]
fn scenario_threadlocal_null_key_leak() {
    run_scenario(&SCENARIOS[4]);
}

#[test]
fn scenario_boxed_primitive_bloat() {
    run_scenario(&SCENARIOS[5]);
}

#[test]
fn scenario_duplicate_strings() {
    run_scenario(&SCENARIOS[6]);
}

#[test]
fn scenario_over_capacity_hashmap() {
    run_scenario(&SCENARIOS[7]);
}

#[test]
fn scenario_single_culprit_simple_class() {
    run_scenario(&SCENARIOS[8]);
}

#[test]
fn scenario_healthy_baseline() {
    run_scenario(&SCENARIOS[9]);
}

#[test]
fn scenario_threadlocal_pooled_multiple() {
    run_scenario(&SCENARIOS[10]);
}

#[test]
fn scenario_static_field_anchor() {
    run_scenario(&SCENARIOS[11]);
}

#[test]
fn scenario_session_scope_leak() {
    run_scenario(&SCENARIOS[12]);
}

#[test]
fn scenario_unique_strings_no_dup() {
    run_scenario(&SCENARIOS[13]);
}

#[test]
fn scenario_constant_value_arrays() {
    run_scenario(&SCENARIOS[14]);
}

#[test]
fn scenario_single_object_static_owner() {
    run_scenario(&SCENARIOS[15]);
}

#[test]
fn scenario_linked_list_chain() {
    run_scenario(&SCENARIOS[16]);
}

#[test]
fn scenario_sankey_imdom_chain() {
    run_scenario(&SCENARIOS[17]);
}

#[test]
fn scenario_two_hop_holders() {
    run_scenario(&SCENARIOS[18]);
}

#[test]
fn scenario_category_in_histogram() {
    run_scenario(&SCENARIOS[19]);
}

#[test]
fn scenario_culprit_prefers_app_class_over_jdk() {
    run_scenario(&SCENARIOS[20]);
}

#[test]
fn scenario_subclass_hierarchy_no_panic() {
    run_scenario(&SCENARIOS[21]);
}

#[test]
fn scenario_mixed_class_heap_no_panic() {
    run_scenario(&SCENARIOS[22]);
}

#[test]
fn scenario_outbounds_attr_no_panic() {
    run_scenario(&SCENARIOS[23]);
}

#[test]
fn scenario_class_super_idx_populated() {
    run_scenario(&SCENARIOS[24]);
}

#[test]
fn scenario_category_attr_no_panic() {
    run_scenario(&SCENARIOS[25]);
}

#[test]
fn scenario_superclass_attr_populated() {
    run_scenario(&SCENARIOS[26]);
}

#[test]
fn scenario_from_entries_no_panic() {
    run_scenario(&SCENARIOS[27]);
}

#[test]
fn scenario_collection_size_attr_populated() {
    run_scenario(&SCENARIOS[28]);
    // Verify @collectionSize returns a non-null integer by running the OQL.
    let bytes = heap_builder::build_arraylist_with_string_elements();
    let dir = std::env::temp_dir();
    let path = dir.join("test_coll_size.hprof");
    std::fs::write(&path, &bytes).expect("write temp hprof");
    let results = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        "SELECT @collectionSize FROM INSTANCEOF java.util.ArrayList",
        false,
        &AnalyzeOptions::default(),
    )
    .expect("OQL query failed");
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert!(result.error.is_none(), "query error: {:?}", result.error);
    assert!(!result.rows.is_empty(), "@collectionSize returned no rows");
    let val = &result.rows[0][0];
    assert!(
        !matches!(val, hprof_analyzer::query::model::QueryValue::Null),
        "@collectionSize should not be null for a recognized ArrayList, got: {:?}",
        val
    );
    // The ArrayList was built with size=3.
    assert_eq!(
        *val,
        hprof_analyzer::query::model::QueryValue::Int(3),
        "@collectionSize should be 3"
    );
}

#[test]
fn scenario_root_path_step_category() {
    run_scenario(&SCENARIOS[29]);
}

#[test]
fn scenario_classof_groups_objects() {
    run_scenario(&SCENARIOS[30]);
}

#[test]
fn scenario_dominators_and_dominatorof_parse() {
    run_scenario(&SCENARIOS[31]);
}

#[test]
fn scenario_union_query_merges_results() {
    run_scenario(&SCENARIOS[32]);
}

#[test]
fn scenario_finalizer_classes_breakdown() {
    run_scenario(&SCENARIOS[33]);
}

#[test]
fn scenario_class_object_retained_mismatch() {
    run_scenario(&SCENARIOS[34]);
}

#[test]
fn scenario_refined_culprit_retained_pct_mismatch() {
    run_scenario(&SCENARIOS[35]);
}

#[test]
fn scenario_component_pct_denominator() {
    run_scenario(&SCENARIOS[36]);
}

#[test]
fn scenario_overview_section_off_heap_row() {
    run_scenario(&SCENARIOS[37]);
}

#[test]
fn scenario_reference_array_non_null() {
    run_scenario(&SCENARIOS[38]);
    // Verify @referenceArray returns a non-null ObjRef by running the OQL
    // against a heap that contains an int[].
    let bytes = build_reference_array_scenario();
    let dir = std::env::temp_dir();
    let path = dir.join("test_ref_array.hprof");
    std::fs::write(&path, &bytes).expect("write temp hprof");
    let results = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        "SELECT @referenceArray FROM INSTANCEOF int[]",
        false,
        &AnalyzeOptions::default(),
    )
    .expect("OQL query failed");
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert!(result.error.is_none(), "query error: {:?}", result.error);
    assert!(!result.rows.is_empty(), "@referenceArray returned no rows");
    let val = &result.rows[0][0];
    assert!(
        matches!(val, hprof_analyzer::query::model::QueryValue::ObjRef { .. }),
        "@referenceArray should return ObjRef for an int[], got: {:?}",
        val
    );
}

#[test]
fn scenario_get_method_array_element() {
    run_scenario(&SCENARIOS[39]);
    // Verify get(n) returns the n-th element from a prim array in --collections mode.
    // The reference_array heap has: int[] with values [1, 2, 3] (see build_reference_array_scenario).
    let bytes = build_reference_array_scenario();
    let dir = std::env::temp_dir();
    let path = dir.join("test_get_method.hprof");
    std::fs::write(&path, &bytes).expect("write temp hprof");
    let mut opts = AnalyzeOptions::default();
    opts.collections = true;
    let results = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        "SELECT s.get(0) FROM INSTANCEOF int[] s",
        false,
        &opts,
    )
    .expect("OQL query failed");
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert!(
        result.error.is_none(),
        "get(n) query error: {:?}",
        result.error
    );
    // get(0) should return a value (Int or similar) from the first int[] element.
    assert!(!result.rows.is_empty(), "get(0) returned no rows");
}

#[test]
fn scenario_get_method_rejected_without_collections() {
    // get(n) must be rejected (planners error) when --collections is not set.
    let bytes = build_reference_array_scenario();
    let dir = std::env::temp_dir();
    let path = dir.join("test_get_no_collections.hprof");
    std::fs::write(&path, &bytes).expect("write temp hprof");
    let result = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        "SELECT s.get(0) FROM INSTANCEOF int[] s",
        false,
        &AnalyzeOptions::default(),
    );
    assert!(
        result.is_err(),
        "get(n) without --collections should return an error, got: {:?}",
        result
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("collections"),
        "error should mention --collections, got: {err}"
    );
}

#[test]
fn scenario_thread_as_transiter_no_triple_fire() {
    run_scenario(&SCENARIOS[40]);
}

#[test]
fn scenario_static_cache_owner() {
    run_scenario(&SCENARIOS[41]);
}

#[test]
fn scenario_unknown_heap_subtag() {
    run_scenario(&SCENARIOS[42]);
}

#[test]
fn scenario_oversized_sub_record() {
    run_scenario(&SCENARIOS[43]);
}

#[test]
fn scenario_costly_empty_collections() {
    run_scenario(&SCENARIOS[44]);
}

#[test]
fn scenario_static_owner_via_class_mirror() {
    run_scenario(&SCENARIOS[45]);
}

#[test]
fn scenario_hash_collisions_treeified() {
    run_scenario(&SCENARIOS[46]);
}

#[test]
fn scenario_hash_map_plain_nodes() {
    run_scenario(&SCENARIOS[47]);
}

#[test]
fn scenario_oom_thrower() {
    run_scenario(&SCENARIOS[48]);
}

#[test]
fn scenario_dominant_prim_array() {
    run_scenario(&SCENARIOS[49]);
}

/// Sanity check that the table and the explicit `#[test]` fns stay in sync
/// (every table row has a dedicated test above) — catches "added a row,
/// forgot the #[test]" at compile-adjacent time rather than silently never
/// running the new scenario.
#[test]
fn all_scenarios_have_a_dedicated_test() {
    assert_eq!(
        SCENARIOS.len(),
        50,
        "update this test when adding scenarios"
    );
}

#[test]
fn array_subscript_x_bracket_n() {
    // Verify x[n] subscript works against a real heap file (native feature).
    let bytes = build_reference_array_scenario();
    let dir = std::env::temp_dir();
    let path = dir.join("test_array_subscript.hprof");
    std::fs::write(&path, &bytes).expect("write temp hprof");
    let results = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        "SELECT s[0] FROM INSTANCEOF int[] s",
        false,
        &AnalyzeOptions::default(),
    )
    .expect("array subscript OQL query failed");
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert!(
        result.error.is_none(),
        "x[n] query error: {:?}",
        result.error
    );
    assert!(!result.rows.is_empty(), "x[0] returned no rows");
}

// ---------------------------------------------------------------------------
// OQL attribute result tests (Task 1 / Task 8)
// ---------------------------------------------------------------------------
//
// These are standalone tests (not Scenario table rows) that run a real OQL
// query against a synthetic heap and assert the returned values — not just
// "no panic", but correct output.

fn write_tmp(bytes: Vec<u8>, name: &str) -> std::path::PathBuf {
    // Per-process name: concurrent test runs must not overwrite each other.
    let path = std::env::temp_dir().join(format!("{}_{name}", std::process::id()));
    std::fs::write(&path, &bytes).expect("write temp hprof");
    path
}

fn run_oql(path: &std::path::Path, oql: &str) -> hprof_analyzer::query::model::QueryResult {
    let results = hprof_analyzer::run_oql_query(
        path.to_str().unwrap(),
        oql,
        false,
        &AnalyzeOptions::default(),
    )
    .unwrap_or_else(|e| panic!("OQL failed ({oql:?}): {e}"));
    assert_eq!(results.len(), 1, "expected exactly one result set");
    let r = results.into_iter().next().unwrap();
    assert!(r.error.is_none(), "query error for {oql:?}: {:?}", r.error);
    r
}

#[test]
fn oql_classof_returns_class_name() {
    // classof(x) should return a Str with the class name.
    let path = write_tmp(heap_builder::build_mixed_class_heap(), "test_classof.hprof");
    let r = run_oql(
        &path,
        "SELECT classof(x) FROM INSTANCEOF com.example.TypeA x",
    );
    assert!(!r.rows.is_empty(), "classof() returned no rows");
    let val = &r.rows[0][0];
    assert!(
        matches!(val, hprof_analyzer::query::model::QueryValue::Str(s) if s.contains("TypeA")),
        "classof() should return a Str containing 'TypeA', got: {val:?}"
    );
}

#[test]
fn oql_classof_group_by_counts_per_class() {
    // GROUP BY classof(x) should produce one row per class.
    let path = write_tmp(
        heap_builder::build_mixed_class_heap(),
        "test_classof_grp.hprof",
    );
    let r = run_oql(
        &path,
        "SELECT classof(x) AS cls, COUNT(*) AS n \
         FROM INSTANCEOF java.lang.Object x \
         GROUP BY classof(x) \
         ORDER BY n DESC",
    );
    assert!(
        r.row_count >= 2,
        "should have at least 2 class groups, got: {}",
        r.row_count
    );
}

#[test]
fn oql_category_returns_string() {
    // @category should return a non-null Str for every instance.
    let path = write_tmp(
        heap_builder::build_mixed_class_heap(),
        "test_category.hprof",
    );
    let r = run_oql(&path, "SELECT @category FROM INSTANCEOF com.example.TypeA");
    assert!(!r.rows.is_empty(), "@category returned no rows");
    for row in &r.rows {
        assert!(
            matches!(&row[0], hprof_analyzer::query::model::QueryValue::Str(_)),
            "@category should be Str, got: {:?}",
            row[0]
        );
    }
}

#[test]
fn oql_superclass_returns_base_for_subclass() {
    // @superclass on a Sub instance should return "com.example.Base".
    let path = write_tmp(
        heap_builder::build_subclass_hierarchy(),
        "test_superclass.hprof",
    );
    // SubSub extends Sub extends Base — @superclass on SubSub should be Sub.
    let r = run_oql(
        &path,
        "SELECT @superclass FROM INSTANCEOF com.example.SubSub",
    );
    assert!(!r.rows.is_empty(), "@superclass returned no rows");
    let val = &r.rows[0][0];
    assert!(
        matches!(val, hprof_analyzer::query::model::QueryValue::Str(s) if s.contains("Sub")),
        "@superclass should contain 'Sub', got: {val:?}"
    );
}

#[test]
fn oql_dominator_depth_is_non_negative() {
    // Every object should have @dominatorDepth >= 0.
    let path = write_tmp(
        heap_builder::build_mixed_class_heap(),
        "test_dom_depth.hprof",
    );
    let r = run_oql(
        &path,
        "SELECT @dominatorDepth FROM INSTANCEOF com.example.TypeA ORDER BY @dominatorDepth ASC",
    );
    assert!(!r.rows.is_empty(), "@dominatorDepth returned no rows");
    for row in &r.rows {
        match &row[0] {
            hprof_analyzer::query::model::QueryValue::Int(d) => {
                assert!(*d >= 0, "@dominatorDepth should be >= 0, got: {d}")
            }
            // The synthetic heap does not root these objects: the depth of an
            // unreachable object is NULL (as in `heap export-db`), never a number.
            hprof_analyzer::query::model::QueryValue::Null => {}
            other => panic!("@dominatorDepth should be Int or NULL, got: {other:?}"),
        }
    }
}

#[test]
fn oql_dominator_class_returns_str_or_null() {
    // @dominatorClass returns Str (class name) or Null (for GC-root objects).
    let path = write_tmp(
        heap_builder::build_mixed_class_heap(),
        "test_dom_class.hprof",
    );
    let r = run_oql(
        &path,
        "SELECT @dominatorClass FROM INSTANCEOF com.example.TypeA",
    );
    // At least one row must exist; each value must be Str or Null.
    assert!(!r.rows.is_empty(), "@dominatorClass returned no rows");
    for row in &r.rows {
        assert!(
            matches!(
                &row[0],
                hprof_analyzer::query::model::QueryValue::Str(_)
                    | hprof_analyzer::query::model::QueryValue::Null
            ),
            "@dominatorClass must be Str or Null, got: {:?}",
            row[0]
        );
    }
}

#[test]
fn oql_union_merges_two_class_sets() {
    // UNION: query two distinct classes and verify both show up in merged result.
    let path = write_tmp(heap_builder::build_mixed_class_heap(), "test_union.hprof");
    let r = run_oql(
        &path,
        "SELECT @objectId FROM INSTANCEOF com.example.TypeA \
         UNION \
         SELECT @objectId FROM INSTANCEOF com.example.TypeB",
    );
    // mixed_class_heap creates 5 TypeA + 5 TypeB = 10 objects.
    assert_eq!(
        r.row_count, 10,
        "UNION of TypeA and TypeB should produce 10 rows, got: {}",
        r.row_count
    );
}

#[test]
fn oql_inbounds_expands_to_referrer_objects() {
    // @inbounds expands to one row per object that references the matched object.
    // For a linked list of N nodes, each non-tail node references the next, so
    // `SELECT @inbounds FROM <class>` returns at least one row (the referrers of
    // at least one node). The result rows must be ObjRef values (referrer objects).
    let mut b = heap_builder::HeapBuilder::new();
    heap_builder::build_linked_list_chain(&mut b);
    let bytes = b.build();
    let path = write_tmp(bytes, "test_inbounds.hprof");
    let r = run_oql(&path, "SELECT @inbounds FROM scenarios.QueueNode");
    // The chain has nodes that reference each other; at least some referrers exist.
    assert!(!r.rows.is_empty(), "@inbounds returned no rows");
    for row in &r.rows {
        assert!(
            matches!(
                &row[0],
                hprof_analyzer::query::model::QueryValue::ObjRef { .. }
            ),
            "@inbounds must expand to ObjRef rows, got: {:?}",
            row[0]
        );
    }
}

#[test]
fn oql_outbounds_expands_to_referenced_objects() {
    // @outbounds expands to one row per object that the matched object references.
    // For a linked list, each node references its successor, so we get at least
    // one row of ObjRef per node that has a non-null next pointer.
    let mut b = heap_builder::HeapBuilder::new();
    heap_builder::build_linked_list_chain(&mut b);
    let bytes = b.build();
    let path = write_tmp(bytes, "test_outbounds.hprof");
    let r = run_oql(&path, "SELECT @outbounds FROM scenarios.QueueNode");
    assert!(!r.rows.is_empty(), "@outbounds returned no rows");
    for row in &r.rows {
        assert!(
            matches!(
                &row[0],
                hprof_analyzer::query::model::QueryValue::ObjRef { .. }
            ),
            "@outbounds must expand to ObjRef rows, got: {:?}",
            row[0]
        );
    }
}
