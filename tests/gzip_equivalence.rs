//! The flate2 backend switched to zlib-rs: analyzing a gzip-compressed dump
//! (single member, or several concatenated members as produced by streaming
//! writers) must give exactly the report of the plain dump, apart from file
//! metadata (source name/path, file size).

use hprof_analyzer::{AnalyzeOptions, HprofSource};
use std::io::Write;

#[path = "common/heap_builder.rs"]
mod heap_builder;

fn dump_bytes() -> Vec<u8> {
    let mut b = heap_builder::HeapBuilder::new();
    heap_builder::build_linked_list_chain(&mut b);
    heap_builder::build_duplicate_strings(&mut b);
    b.build()
}

fn gzip(bytes: &[u8], level: flate2::Compression) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), level);
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

/// Concatenate independently compressed members of `parts` slices.
fn multi_member(bytes: &[u8], parts: usize) -> Vec<u8> {
    let chunk = bytes.len().div_ceil(parts);
    let mut out = Vec::new();
    for c in bytes.chunks(chunk) {
        out.extend_from_slice(&gzip(c, flate2::Compression::default()));
    }
    out
}

/// Report as JSON minus everything that legitimately depends on the container.
fn normalized(source: &HprofSource, opts: &AnalyzeOptions) -> (serde_json::Value, Vec<u64>) {
    let (report, retained) = hprof_analyzer::analyze_to_report_with_retained(source, opts)
        .unwrap_or_else(|e| panic!("analysis of {} failed: {e}", source.display_name()));
    assert!(
        !report.truncated_input,
        "{} wrongly flagged truncated",
        source.display_name()
    );
    let mut v = serde_json::to_value(&report).unwrap();
    let root = v.as_object_mut().unwrap();
    root.remove("generated");
    let ov = root.get_mut("overview").unwrap().as_object_mut().unwrap();
    for k in ["source_name", "file_path", "file_size"] {
        ov.remove(k);
    }
    (v, retained)
}

fn assert_same(label: &str, a: &(serde_json::Value, Vec<u64>), b: &(serde_json::Value, Vec<u64>)) {
    if a.0 != b.0 {
        let (sa, sb) = (
            serde_json::to_string_pretty(&a.0).unwrap(),
            serde_json::to_string_pretty(&b.0).unwrap(),
        );
        let first = sa
            .lines()
            .zip(sb.lines())
            .enumerate()
            .find(|(_, (x, y))| x != y)
            .map(|(i, (x, y))| format!("line {i}: {x:?} vs {y:?}"))
            .unwrap_or_else(|| "length differs".into());
        panic!("{label}: reports differ; first difference at {first}");
    }
    assert_eq!(a.1, b.1, "{label}: retained sizes differ");
}

fn variants() -> Vec<(&'static str, Vec<u8>)> {
    let plain = dump_bytes();
    vec![
        ("gzip-default", gzip(&plain, flate2::Compression::default())),
        ("gzip-fast", gzip(&plain, flate2::Compression::fast())),
        ("gzip-best", gzip(&plain, flate2::Compression::best())),
        ("gzip-2-members", multi_member(&plain, 2)),
        ("gzip-5-members", multi_member(&plain, 5)),
        // Many tiny members: boundaries land inside records.
        (
            "gzip-many-members",
            multi_member(&plain, (plain.len() / 97).max(2)),
        ),
    ]
}

#[test]
fn gzip_bytes_sources_match_plain_report() {
    let opts = AnalyzeOptions::default();
    let plain = normalized(&HprofSource::from_bytes(dump_bytes(), "d.hprof"), &opts);
    for (label, gz) in variants() {
        let got = normalized(
            &HprofSource::from_bytes(gz, format!("d-{label}.hprof.gz")),
            &opts,
        );
        assert_same(label, &plain, &got);
    }
}

#[test]
fn gzip_file_path_sources_match_plain_report() {
    let opts = AnalyzeOptions::default();
    let dir = tempfile::tempdir().unwrap();
    let plain_path = dir.path().join("d.hprof");
    std::fs::write(&plain_path, dump_bytes()).unwrap();
    let plain = normalized(
        &HprofSource::path(plain_path.to_string_lossy().into_owned()),
        &opts,
    );
    for (label, gz) in variants() {
        let p = dir.path().join(format!("d-{label}.hprof.gz"));
        std::fs::write(&p, &gz).unwrap();
        let got = normalized(&HprofSource::path(p.to_string_lossy().into_owned()), &opts);
        assert_same(label, &plain, &got);
        // File metadata is the part that is allowed to differ - and it does.
        let (report, _) = hprof_analyzer::analyze_to_report_with_retained(
            &HprofSource::path(p.to_string_lossy().into_owned()),
            &opts,
        )
        .unwrap();
        assert_eq!(report.overview.file_size, gz.len() as u64, "{label}");
    }
}

#[test]
fn gzip_matches_plain_with_collections_analysis_too() {
    let opts = AnalyzeOptions {
        collections: true,
        ..AnalyzeOptions::default()
    };
    let plain = normalized(&HprofSource::from_bytes(dump_bytes(), "d.hprof"), &opts);
    let gz = multi_member(&dump_bytes(), 3);
    let got = normalized(&HprofSource::from_bytes(gz, "d.hprof.gz"), &opts);
    assert_same("collections + multi-member", &plain, &got);
}

#[test]
fn truncated_gzip_is_flagged_not_presented_as_complete() {
    let gz = gzip(&dump_bytes(), flate2::Compression::default());
    let cut = gz[..gz.len() * 2 / 3].to_vec();
    let src = HprofSource::from_bytes(cut, "cut.hprof.gz");
    // Either an error or a report flagged truncated_input; never a silent "complete".
    if let Ok((report, _)) =
        hprof_analyzer::analyze_to_report_with_retained(&src, &AnalyzeOptions::default())
    {
        assert!(report.truncated_input);
    }
}
