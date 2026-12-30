//! Build a synthetic HPROF dump from a JSON dataset spec (the format of
//! `tests/fixtures/llm/datasets.json`: one object with `classes` and `objects`).
//!
//!     cargo run --example make_dump -- spec.json out.hprof
//!
//! Used by the adversarial OQL test harness (`bug-hunt/adversarial`) to let a
//! model craft small dumps of its own.

#[allow(dead_code)]
#[path = "../tests/common/heap_builder.rs"]
mod heap_builder;
#[allow(dead_code)]
#[path = "../tests/common/llm_dump.rs"]
mod llm_dump;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: make_dump <spec.json> <out.hprof>");
        std::process::exit(2);
    }
    let spec: serde_json::Value = match std::fs::read_to_string(&args[1])
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("bad spec: {e}");
            std::process::exit(1);
        }
    };
    warn_dangling_refs(&spec);
    let f = llm_dump::build_dump(&spec);
    if let Err(e) = std::fs::copy(f.path(), &args[2]) {
        eprintln!("cannot write {}: {e}", args[2]);
        std::process::exit(1);
    }
}

/// Reference ids that name no object silently become null in the dump; say so.
fn warn_dangling_refs(spec: &serde_json::Value) {
    let objs = spec["objects"].as_array().cloned().unwrap_or_default();
    let ids: std::collections::HashSet<&str> =
        objs.iter().filter_map(|o| o["id"].as_str()).collect();
    let mut check = |what: &str, owner: &str, id: &str| {
        if !ids.contains(id) {
            eprintln!("warning: {owner}: {what} `{id}` names no object (becomes null)");
        }
    };
    for o in &objs {
        let owner = o["id"].as_str().unwrap_or("?");
        if let Some(a) = o["elements"].as_array() {
            for e in a.iter().filter_map(|e| e.as_str()) {
                check("element", owner, e);
            }
        }
        if let Some(s) = o["shareArrayWith"].as_str() {
            check("shareArrayWith", owner, s);
        }
        if let Some(f) = o["fields"].as_object() {
            for (name, v) in f {
                if let Some(r) = v["ref"].as_str() {
                    check(&format!("field {name} ref"), owner, r);
                }
            }
        }
    }
}
