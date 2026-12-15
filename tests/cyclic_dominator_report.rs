//! Generator + sanity check for the Playwright flame-graph regression
//! (`tests/playwright/flame-cyclic-dominators.spec.ts`): renders the
//! philosophers report with class-level dominator pairs forming a cycle
//! (Root -> A, A -> B, B -> A). Set `HPA_CYCLIC_HTML_OUT` to keep the HTML.

#[test]
fn cyclic_dominator_pairs_render_into_a_self_contained_report() {
    let p = format!(
        "{}/tests/fixtures/dump_4_philosophers_report.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let Ok(text) = std::fs::read_to_string(&p) else {
        return;
    };
    if text.len() < 1024 {
        return; // unhydrated LFS pointer
    }
    let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let pair = |dom: &str, sub: &str, retained: u64| {
        serde_json::json!({
            "dominator_class": dom, "dominated_class": sub,
            "pair_count": 3, "dominated_retained": retained, "dominated_shallow": retained / 4,
        })
    };
    let pairs = serde_json::json!([
        pair("com.cyc.Root", "com.cyc.A", 5000),
        pair("com.cyc.A", "com.cyc.B", 4000),
        pair("com.cyc.B", "com.cyc.A", 3000),
    ]);
    v["dominator_analysis"]["immediate_dominators"]["pairs"] = pairs;
    let json = serde_json::to_string(&v).unwrap();
    let html = hprof_analyzer::render_report_html("cyclic.hprof", &json);
    assert!(html.len() > 100_000, "self-contained report expected");
    if let Some(out) = std::env::var_os("HPA_CYCLIC_HTML_OUT") {
        std::fs::write(&out, &html).unwrap();
        println!("wrote {}", std::path::Path::new(&out).display());
    }
}
