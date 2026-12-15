//! Structural invariants every report must satisfy, checked on each real-world
//! fixture dump in `tests/fixtures` (fixtures that are missing or are LFS
//! pointer stubs, i.e. < 1 KiB, are skipped). Each invariant is its own test so
//! a violation of one does not hide the others; the fixtures are analyzed once.

use hprof_analyzer::report::{Report, resource_handle_kind};
use hprof_analyzer::{AnalyzeOptions, HprofSource};
use std::collections::HashSet;
use std::sync::OnceLock;

/// Zero-instance classes only stay in the histogram when their statics retain
/// at least this much (mirrors `HIST_STATIC_ONLY_MIN_RETAINED`).
const HIST_STATIC_ONLY_MIN_RETAINED: u64 = 16 * 1024;

fn fixtures() -> Vec<std::path::PathBuf> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut v: Vec<_> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "hprof"))
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() >= 1024))
        .collect();
    v.sort();
    v
}

fn analyze(path: &std::path::Path, opts: &AnalyzeOptions) -> Report {
    let src = HprofSource::path(path.to_string_lossy().into_owned());
    hprof_analyzer::analyze_to_report_with_retained(&src, opts)
        .unwrap_or_else(|e| panic!("{}: analysis failed: {e}", path.display()))
        .0
}

/// (fixture file name, report) for every usable fixture, default options.
fn reports() -> &'static Vec<(String, Report)> {
    static R: OnceLock<Vec<(String, Report)>> = OnceLock::new();
    R.get_or_init(|| {
        fixtures()
            .iter()
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    analyze(p, &AnalyzeOptions::default()),
                )
            })
            .collect()
    })
}

/// The smallest fixture analyzed with the collections analysis on.
fn collections_report() -> Option<&'static (String, Report)> {
    static R: OnceLock<Option<(String, Report)>> = OnceLock::new();
    R.get_or_init(|| {
        let fx = fixtures();
        let p = fx
            .iter()
            .min_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(u64::MAX))?;
        let opts = AnalyzeOptions {
            collections: true,
            ..AnalyzeOptions::default()
        };
        Some((
            format!("{} (collections)", p.file_name()?.to_string_lossy()),
            analyze(p, &opts),
        ))
    })
    .as_ref()
}

/// Run `check` on every report (plain and collections variants), collecting
/// violations; panics listing them all.
fn for_all(check: impl Fn(&Report) -> Vec<String>) {
    let mut failures = Vec::new();
    let all = reports().iter().chain(collections_report());
    let mut n = 0;
    for (name, r) in all {
        n += 1;
        for msg in check(r) {
            failures.push(format!("{name}: {msg}"));
        }
    }
    if n == 0 {
        eprintln!("no usable fixtures; skipping");
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn first_diff(path: &str, a: &serde_json::Value, b: &serde_json::Value) -> Option<String> {
    use serde_json::Value::*;
    match (a, b) {
        (Object(x), Object(y)) => x.keys().chain(y.keys()).find_map(|k| {
            first_diff(
                &format!("{path}/{k}"),
                x.get(k).unwrap_or(&Null),
                y.get(k).unwrap_or(&Null),
            )
        }),
        (Array(x), Array(y)) if x.len() == y.len() => x
            .iter()
            .zip(y)
            .enumerate()
            .find_map(|(i, (u, v))| first_diff(&format!("{path}/{i}"), u, v)),
        _ if a == b => None,
        _ => Some(format!("{path}: {a} vs {b}")),
    }
}

#[test]
fn histogram_keeps_only_instance_rows_or_big_static_holders() {
    for_all(|r| {
        let mut bad = Vec::new();
        for row in &r.overview.histogram {
            if row.instances == 0 && row.retained < HIST_STATIC_ONLY_MIN_RETAINED {
                bad.push(format!(
                    "row {:?} has 0 instances and only {} retained (should have been dropped)",
                    row.pretty_class, row.retained
                ));
            }
        }
        // Rows also include array / synthetic classes, so this is a lower
        // bound: rows + dropped rows cover every loaded class.
        let rows = r.overview.histogram.len() as u64;
        let dropped = r.overview.classes_without_instances;
        if rows + dropped < r.overview.classes_loaded {
            bad.push(format!(
                "rows ({rows}) + classes_without_instances ({dropped}) < classes_loaded ({})",
                r.overview.classes_loaded
            ));
        }
        // Once the model carries the retained bytes of the dropped rows, each
        // dropped row was below the keep threshold.
        if let Ok(v) = serde_json::to_value(r) {
            if let Some(n) = v["overview"]["classes_without_instances_retained"].as_u64() {
                if n > dropped.saturating_mul(HIST_STATIC_ONLY_MIN_RETAINED) {
                    bad.push(format!(
                        "classes_without_instances_retained {n} exceeds {dropped} x 16 KiB"
                    ));
                }
                if dropped == 0 && n != 0 {
                    bad.push(format!("retained {n} for zero dropped rows"));
                }
            }
        }
        bad
    });
}

#[test]
fn top_components_never_exceed_the_heap() {
    for_all(|r| {
        let total = r.overview.total_shallow;
        let mut bad = Vec::new();
        for c in &r.top_components.components {
            if c.pct > 100.0 + 1e-6 {
                bad.push(format!(
                    "component {:?} pct {} > 100",
                    c.loader_label, c.pct
                ));
            }
            if c.retained > total {
                bad.push(format!(
                    "component {:?} retained {} > total_shallow {total}",
                    c.loader_label, c.retained
                ));
            }
        }
        bad
    });
}

#[test]
fn immediate_dominator_pairs_never_exceed_the_heap() {
    for_all(|r| {
        let total = r.overview.total_shallow;
        r.dominator_analysis
            .immediate_dominators
            .pairs
            .iter()
            .filter(|p| p.dominated_retained > total)
            .map(|p| {
                format!(
                    "pair {} -> {}: dominated_retained {} > total_shallow {total}",
                    p.dominator_class, p.dominated_class, p.dominated_retained
                )
            })
            .collect()
    });
}

#[test]
/// Direct holder rows (and the "(GC Root)" row) partition the class's
/// top-level instances, so they never sum above its retained size. A
/// multi-hop row ("A via B") is a subset of its direct holder B's row, so it
/// never exceeds that row. (Multi-hop rows used to carry B's whole retained
/// size and summed to ~2x the class's retained.)
fn biggest_class_holders_do_not_exceed_class_retained() {
    for_all(|r| {
        let mut bad = Vec::new();
        for c in &r.top.biggest_classes {
            let direct: u64 = c
                .holders
                .iter()
                .filter(|h| h.via_class.is_empty())
                .map(|h| h.retained)
                .sum();
            if direct > c.retained + 1 {
                bad.push(format!(
                    "biggest class {:?}: direct holders sum {direct} > class retained {}",
                    c.pretty_class, c.retained
                ));
            }
            for h in c.holders.iter().filter(|h| !h.via_class.is_empty()) {
                let via_direct = h.via_class.last().unwrap();
                if let Some(d) = c
                    .holders
                    .iter()
                    .find(|d| d.via_class.is_empty() && &d.holder_class == via_direct)
                {
                    if h.retained > d.retained {
                        bad.push(format!(
                            "class {:?}: {:?} via {:?} retains {} > direct holder {:?} {}",
                            c.pretty_class,
                            h.holder_class,
                            h.via_class,
                            h.retained,
                            d.holder_class,
                            d.retained
                        ));
                    }
                }
                if h.retained > c.retained + 1 {
                    bad.push(format!(
                        "class {:?}: multi-hop holder {:?} retains {} > class retained {}",
                        c.pretty_class, h.holder_class, h.retained, c.retained
                    ));
                }
            }
        }
        bad
    });
}

#[test]
fn resource_handles_are_capped_and_classified() {
    for_all(|r| {
        let mut bad = Vec::new();
        if r.overview.resource_handles.len() > 25 {
            bad.push(format!(
                "{} resource handle rows (cap is 25)",
                r.overview.resource_handles.len()
            ));
        }
        for h in &r.overview.resource_handles {
            match resource_handle_kind(&h.pretty_class) {
                Some(k) if k == h.kind => {}
                other => bad.push(format!(
                    "resource handle {:?} kind {:?} disagrees with resource_handle_kind {other:?}",
                    h.pretty_class, h.kind
                )),
            }
        }
        bad
    });
}

#[test]
fn triage_ids_are_unique() {
    for_all(|r| {
        let mut seen = HashSet::new();
        r.triage
            .iter()
            .filter(|s| !seen.insert(s.id.as_str()))
            .map(|s| format!("duplicate triage id {:?}", s.id))
            .collect()
    });
}

#[test]
fn thread_class_names_are_dotted_not_slashed() {
    for_all(|r| {
        r.threads
            .threads
            .iter()
            .filter_map(|t| {
                let c = t.class_name.as_ref()?;
                c.contains('/')
                    .then(|| format!("thread {} class_name {c:?} contains '/'", t.thread_serial))
            })
            .collect()
    });
}

#[test]
fn json_round_trip_is_lossless() {
    for_all(|r| {
        let v1 = match serde_json::to_value(r) {
            Ok(v) => v,
            Err(e) => return vec![format!("report does not serialize: {e}")],
        };
        let back = match serde_json::from_value::<Report>(v1.clone()) {
            Ok(b) => b,
            Err(e) => return vec![format!("report JSON does not deserialize: {e}")],
        };
        match serde_json::to_value(&back) {
            Ok(v2) if v2 == v1 => Vec::new(),
            Ok(v2) => vec![format!(
                "round-trip changed the report at {}",
                first_diff("", &v1, &v2).unwrap_or_else(|| "?".into())
            )],
            Err(e) => vec![format!("re-serialize failed: {e}")],
        }
    });
}

#[test]
fn json_text_round_trip_is_lossless() {
    // Through actual JSON text (what the CLI writes and `render` reads back),
    // on the smallest fixture only.
    let Some((name, r)) = collections_report() else {
        return;
    };
    let t0 = std::time::Instant::now();
    let js = serde_json::to_string(r).expect("serialize");
    let t1 = t0.elapsed();
    let back: Report = serde_json::from_str(&js).expect("deserialize");
    let t2 = t0.elapsed();
    let js2 = serde_json::to_string(&back).expect("re-serialize");
    eprintln!("{name}: {} bytes JSON; ser {t1:?}, de {t2:?}", js.len());
    // serde_json parses floats without exact round-tripping (one ULP can move
    // when text is re-read), so compare the parsed structures, not the bytes.
    let (a, b): (serde_json::Value, serde_json::Value) = (
        serde_json::from_str(&js).unwrap(),
        serde_json::from_str(&js2).unwrap(),
    );
    assert!(
        a == b,
        "{name}: text round-trip changed the report at {}",
        first_diff("", &a, &b).unwrap_or_else(|| "?".into())
    );
}
