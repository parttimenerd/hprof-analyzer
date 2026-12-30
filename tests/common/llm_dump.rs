//! Shared: build a synthetic HPROF dump from a JSON dataset spec (the format of
//! tests/fixtures/llm/datasets.json). Used by `oql_llm_cases` and `oql_metamorphic`.
//! The including test crate must declare `mod heap_builder;` (see those files).

use std::collections::HashMap;

use crate::heap_builder::{HeapBuilder, T_BYTE, T_INT, T_OBJECT, obj_field};
use serde_json::Value;

const T_BOOL: u8 = 4;
const T_LONG: u8 = 11;
const T_CHAR: u8 = 5;

struct ClassDef {
    id: u64,
    sup: Option<String>,
    fields: Vec<(String, String)>,
}

fn field_type_code(t: &str) -> u8 {
    match t {
        "int" => T_INT,
        "long" => T_LONG,
        "bool" => T_BOOL,
        _ => T_OBJECT, // ref, str
    }
}

pub fn build_dump(ds: &Value) -> tempfile::NamedTempFile {
    let jdk8 = ds["jdk8"].as_bool().unwrap_or(false);
    let mut b = HeapBuilder::new();
    let obj_class = b.class("java/lang/Object", &[]);
    let string_c = if jdk8 {
        b.class("java/lang/String", &[("value", T_OBJECT)])
    } else {
        b.class(
            "java/lang/String",
            &[("value", T_OBJECT), ("coder", T_BYTE)],
        )
    };

    // classes (supers first)
    let mut defs: HashMap<String, ClassDef> = HashMap::new();
    let classes_owned: Vec<Value> = ds["classes"].as_array().cloned().unwrap_or_default();
    let mut pending: Vec<&Value> = classes_owned.iter().collect();
    let mut guard = 0;
    while !pending.is_empty() && guard < 64 {
        guard += 1;
        let mut next = Vec::new();
        for c in pending {
            let name = c["name"].as_str().unwrap().to_string();
            let sup = c["super"].as_str().map(str::to_string);
            let sup_id = match &sup {
                None => None,
                Some(s) => match defs.get(s) {
                    Some(d) => Some(d.id),
                    None => {
                        next.push(c);
                        continue;
                    }
                },
            };
            let fields: Vec<(String, String)> = c["fields"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|f| {
                            (
                                f[0].as_str().unwrap().to_string(),
                                f[1].as_str().unwrap().to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let fs: Vec<(&str, u8)> = fields
                .iter()
                .map(|(n, t)| (n.as_str(), field_type_code(t)))
                .collect();
            let slash = name.replace('.', "/");
            let id = match sup_id {
                Some(s) => b.class_with_super(&slash, s, &fs),
                None => b.class(&slash, &fs),
            };
            defs.insert(name, ClassDef { id, sup, fields });
        }
        pending = next;
    }

    let mut ids: HashMap<String, u64> = HashMap::new();
    let mut all: Vec<u64> = Vec::new();
    let objects = ds["objects"].as_array().cloned().unwrap_or_default();

    let mk_string = |b: &mut HeapBuilder, text: &str, share: Option<u64>| -> (u64, u64) {
        let arr = match share {
            Some(a) => a,
            None => {
                if jdk8 {
                    let bytes: Vec<u8> =
                        text.encode_utf16().flat_map(|u| u.to_be_bytes()).collect();
                    b.prim_array(T_CHAR, &bytes)
                } else {
                    let latin1 = text.chars().all(|c| (c as u32) < 256);
                    let bytes: Vec<u8> = if latin1 {
                        text.chars().map(|c| c as u8).collect()
                    } else {
                        text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
                    };
                    b.prim_array(T_BYTE, &bytes)
                }
            }
        };
        let mut d = Vec::new();
        obj_field(&mut d, arr);
        if !jdk8 {
            let latin1 = text.chars().all(|c| (c as u32) < 256);
            d.push(if latin1 { 0 } else { 1 });
        }
        (b.instance(string_c, &d), arr)
    };

    // 1. standalone strings (non-sharing first, then sharing) and primitive arrays
    let mut str_arr: HashMap<String, u64> = HashMap::new();
    for pass in 0..2 {
        for o in &objects {
            let Some(text) = o["string"].as_str() else {
                continue;
            };
            let id = o["id"].as_str().unwrap().to_string();
            let share = o["shareArrayWith"].as_str();
            if (pass == 0) != share.is_none() || ids.contains_key(&id) {
                continue;
            }
            let share_arr = share.and_then(|s| str_arr.get(s).copied());
            let (sid, arr) = mk_string(&mut b, text, share_arr);
            str_arr.insert(id.clone(), arr);
            ids.insert(id, sid);
            all.push(sid);
        }
    }
    for o in &objects {
        let Some(kind) = o["array"].as_str() else {
            continue;
        };
        let id = o["id"].as_str().unwrap().to_string();
        let aid = match kind {
            "byte" => b.prim_array(T_BYTE, o["text"].as_str().unwrap_or("").as_bytes()),
            "char" => {
                let bytes: Vec<u8> = o["text"]
                    .as_str()
                    .unwrap_or("")
                    .encode_utf16()
                    .flat_map(|u| u.to_be_bytes())
                    .collect();
                b.prim_array(T_CHAR, &bytes)
            }
            "int" => {
                let bytes: Vec<u8> = o["values"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .flat_map(|v| (v.as_i64().unwrap_or(0) as i32).to_be_bytes())
                            .collect()
                    })
                    .unwrap_or_default();
                b.prim_array(T_INT, &bytes)
            }
            _ => continue,
        };
        ids.insert(id, aid);
        all.push(aid);
    }

    // 2. reserve ids for instances (forward / cyclic refs)
    for o in &objects {
        if o["class"].is_string() {
            let id = o["id"].as_str().unwrap().to_string();
            ids.insert(id, b.fresh_id());
        }
    }
    // 3. reference arrays
    for o in &objects {
        if o["array"].as_str() == Some("ref") {
            let id = o["id"].as_str().unwrap().to_string();
            let elems: Vec<u64> = o["elements"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|e| e.as_str().and_then(|s| ids.get(s).copied()).unwrap_or(0))
                        .collect()
                })
                .unwrap_or_default();
            let aid = b.obj_array(obj_class, &elems);
            ids.insert(id, aid);
            all.push(aid);
        }
    }
    // 4. instances (own fields first, then each superclass's, as HPROF lays them out)
    for o in &objects {
        let Some(cname) = o["class"].as_str() else {
            continue;
        };
        let Some(def) = defs.get(cname) else { continue };
        let id = ids[o["id"].as_str().unwrap()];
        let vals = &o["fields"];
        let mut data = Vec::new();
        let mut cur = Some(cname.to_string());
        while let Some(cn) = cur {
            let Some(d) = defs.get(&cn) else { break };
            for (fname, ftype) in &d.fields {
                let v = &vals[fname.as_str()];
                match ftype.as_str() {
                    "int" => {
                        data.extend_from_slice(&(v.as_i64().unwrap_or(0) as i32).to_be_bytes())
                    }
                    "long" => data.extend_from_slice(&v.as_i64().unwrap_or(0).to_be_bytes()),
                    "bool" => data.push(v.as_bool().unwrap_or(false) as u8),
                    "str" => {
                        let r = if let Some(t) = v.as_str() {
                            let (sid, _) = mk_string(&mut b, t, None);
                            all.push(sid);
                            sid
                        } else {
                            v["ref"]
                                .as_str()
                                .and_then(|s| ids.get(s).copied())
                                .unwrap_or(0)
                        };
                        obj_field(&mut data, r);
                    }
                    _ => {
                        // a bare id string or `{"ref": id}` (same form `str` fields use)
                        let r = v
                            .as_str()
                            .or_else(|| v["ref"].as_str())
                            .and_then(|s| ids.get(s).copied())
                            .unwrap_or(0);
                        obj_field(&mut data, r);
                    }
                }
            }
            cur = d.sup.clone();
        }
        b.instance_at(id, def.id, &data);
        all.push(id);
    }
    // `"unreachable": true` objects are left out of the root array, so nothing but
    // other objects can keep them alive: default (reachable-only) queries must skip
    // them and `--all` must count them.
    let unreachable: std::collections::HashSet<u64> = objects
        .iter()
        .filter(|o| o["unreachable"].as_bool() == Some(true))
        .filter_map(|o| o["id"].as_str().and_then(|i| ids.get(i).copied()))
        .collect();
    all.retain(|id| !unreachable.contains(id));
    let roots = b.obj_array(obj_class, &all);
    b.class_with_static_root("app/__Root", "all", roots, &[]);
    let f = tempfile::Builder::new()
        .suffix(".hprof")
        .tempfile()
        .unwrap();
    std::fs::write(f.path(), b.build()).unwrap();
    f
}

/// The same dataset with its `objects` emitted in a deterministic pseudo-random
/// order (`seed` 0 = reversed). Reference ids are symbolic, so the object graph is
/// identical; only the heap order (and therefore dense indices / addresses)
/// changes. Query results must not depend on it.
#[allow(dead_code)]
pub fn build_dump_shuffled(ds: &Value, seed: u64) -> tempfile::NamedTempFile {
    let mut ds = ds.clone();
    if let Some(objs) = ds["objects"].as_array_mut() {
        if seed == 0 {
            objs.reverse();
        } else {
            let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            for i in (1..objs.len()).rev() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                objs.swap(i, (x % (i as u64 + 1)) as usize);
            }
        }
    }
    build_dump(&ds)
}
