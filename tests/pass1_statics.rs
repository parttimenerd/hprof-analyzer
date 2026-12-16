//! Pass 1 keeps class static field values only for the MAT export
//! (`capture_hprof_offsets`), which writes them into the `.index` class
//! records; the normal analysis does not pay for them.

#[path = "common/raw_hprof.rs"]
mod raw;

use hprof_analyzer::HprofSource;
use hprof_analyzer::pass1::Pass1;
use raw::*;

fn dump() -> Vec<u8> {
    let mut d = RawDump::new();
    d.class(
        0x2000,
        "com/example/Holder",
        OBJECT,
        0,
        &[("v", T_INT)],
        &[("INSTANCE", 0x3000), ("NONE", 0)],
    );
    d.instance(0x3000, 0x2000, &7i32.to_be_bytes());
    d.build()
}

#[test]
fn class_statics_are_captured_only_for_the_mat_export() {
    let src = HprofSource::from_bytes(dump(), "statics.hprof");
    let with = Pass1::run(&src, true).unwrap();
    let statics = with
        .class_statics
        .get(&0x2000)
        .expect("statics of com/example/Holder");
    let named: Vec<(String, u8, u64)> = statics
        .iter()
        .map(|&(nid, ty, v)| (with.strings[&nid].clone(), ty, v))
        .collect();
    assert_eq!(
        named,
        vec![
            ("INSTANCE".to_string(), T_OBJECT, 0x3000),
            ("NONE".to_string(), T_OBJECT, 0),
        ]
    );

    let src = HprofSource::from_bytes(dump(), "statics.hprof");
    let without = Pass1::run(&src, false).unwrap();
    assert!(without.class_statics.is_empty());
}
