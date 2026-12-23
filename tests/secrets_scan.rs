//! End-to-end regression tests for `detect-secrets`' String scan over small
//! synthetic dumps (no JVM): full coverage past any cap, and credentials held
//! as map key/value pairs (including `ProcessEnvironment` wrapper objects).

#[path = "common/heap_builder.rs"]
mod heap_builder;

use heap_builder::{HeapBuilder, T_BYTE, T_OBJECT, obj_field};
use hprof_analyzer::HprofSource;
use hprof_analyzer::query::run::ReplCache;
use hprof_analyzer::secrets::{ScanState, SecretFinding, SecretPatterns};

/// `java.lang.String` class (JDK 9+ layout: `value` byte[] ref + `coder` byte).
fn string_class(b: &mut HeapBuilder) -> u64 {
    b.class(
        "java/lang/String",
        &[("value", T_OBJECT), ("coder", T_BYTE)],
    )
}

fn make_string(b: &mut HeapBuilder, class: u64, text: &str) -> u64 {
    let arr = b.prim_array(8, text.as_bytes());
    let mut data = Vec::new();
    obj_field(&mut data, arr);
    data.push(0); // coder LATIN1
    b.instance(class, &data)
}

fn scan(bytes: Vec<u8>, batch: usize) -> (Vec<SecretFinding>, usize, usize) {
    let source = HprofSource::from_bytes(bytes, "secrets-scan");
    let cache = ReplCache::build(&source, false).expect("cache");
    let patterns = SecretPatterns::new();
    let mut state = ScanState::new();
    let stats = cache
        .scan_strings_in_batches(batch, &mut |_| {}, &mut |values, attribution| {
            patterns.scan_batch(values, attribution, &mut state)
        })
        .expect("scan");
    let findings = patterns.finish_with_symbol_table(state, &Default::default());
    (findings, stats.total, stats.batches)
}

/// A secret that sits AFTER many filler Strings must be found: the old path kept
/// only the first 500,000 Strings in file order and silently dropped the rest.
#[test]
fn secret_after_many_strings_is_found_in_batches() {
    let mut b = HeapBuilder::new();
    let sc = string_class(&mut b);
    for i in 0..50 {
        make_string(&mut b, sc, &format!("filler-string-{i}"));
    }
    make_string(&mut b, sc, "AKIAIOSFODNN7EXAMPLE");
    let (findings, total, batches) = scan(b.build(), 8);
    assert_eq!(total, 51, "every String must be scanned");
    assert_eq!(batches, 7);
    assert!(
        findings.iter().any(|f| f.value == "AKIAIOSFODNN7EXAMPLE"),
        "AWS key after the batch boundary missed: {findings:?}"
    );
}

#[test]
fn many_bearer_tokens_all_found_across_batches() {
    let mut b = HeapBuilder::new();
    let sc = string_class(&mut b);
    for i in 0..40 {
        make_string(
            &mut b,
            sc,
            &format!("Bearer tok{i:04}abcdefghijklmnopqrstuv"),
        );
    }
    let (findings, total, _) = scan(b.build(), 6);
    assert_eq!(total, 40);
    let n = findings
        .iter()
        .filter(|f| f.category == "Bearer token")
        .count();
    assert_eq!(n, 40);
}

#[test]
fn properties_style_map_password_is_found_with_key_label() {
    // Batch size 1 puts every key and value String in a different batch: the key
    // text must still be resolved for the label.
    for batch in [1000, 1] {
        let mut b = HeapBuilder::new();
        let sc = string_class(&mut b);
        let node = b.class(
            "java/util/Hashtable$Entry",
            &[("key", T_OBJECT), ("value", T_OBJECT)],
        );
        let k = make_string(&mut b, sc, "db.password");
        let v = make_string(&mut b, sc, "s3cr3t-Pa55");
        let k2 = make_string(&mut b, sc, "db.pool.size");
        let v2 = make_string(&mut b, sc, "changeme-not-a-secret");
        for (k, v) in [(k, v), (k2, v2)] {
            let mut d = Vec::new();
            obj_field(&mut d, k);
            obj_field(&mut d, v);
            b.instance(node, &d);
        }
        let (findings, _, _) = scan(b.build(), batch);
        let hit = findings
            .iter()
            .find(|f| f.value == "s3cr3t-Pa55")
            .unwrap_or_else(|| panic!("batch {batch}: db.password value missed: {findings:?}"));
        assert_eq!(hit.locations[0].1, "db.password", "batch {batch}");
        assert!(
            !findings.iter().any(|f| f.value == "changeme-not-a-secret"),
            "non-credential key must not flag: {findings:?}"
        );
    }
}

/// `System.getenv()` keys/values are `ProcessEnvironment$Variable`/`$Value`
/// wrappers around the String (field `str`); the wrapper instances are written
/// AFTER the map node here to cover the order-independence.
#[test]
fn process_environment_wrapped_password_is_found() {
    let mut b = HeapBuilder::new();
    let sc = string_class(&mut b);
    let node = b.class(
        "java/util/HashMap$Node",
        &[("key", T_OBJECT), ("value", T_OBJECT)],
    );
    let var = b.class(
        "java/lang/ProcessEnvironment$Variable",
        &[("str", T_OBJECT)],
    );
    let val = b.class("java/lang/ProcessEnvironment$Value", &[("str", T_OBJECT)]);
    let var_id = b.fresh_id();
    let val_id = b.fresh_id();
    let mut d = Vec::new();
    obj_field(&mut d, var_id);
    obj_field(&mut d, val_id);
    b.instance(node, &d);
    let name = make_string(&mut b, sc, "SPRING_DATASOURCE_PASSWORD");
    let secret = make_string(&mut b, sc, "Env-Secret-123");
    let mut d = Vec::new();
    obj_field(&mut d, name);
    b.instance_at(var_id, var, &d);
    let mut d = Vec::new();
    obj_field(&mut d, secret);
    b.instance_at(val_id, val, &d);
    let (findings, _, _) = scan(b.build(), 1000);
    let hit = findings
        .iter()
        .find(|f| f.value == "Env-Secret-123")
        .unwrap_or_else(|| panic!("env password missed: {findings:?}"));
    assert_eq!(hit.locations[0].1, "SPRING_DATASOURCE_PASSWORD");
}

/// Only `java.lang.String` instances are Strings: other classes with an Object field
/// named `value` (`HashMap$Node.value`, `AtomicReference`, ...) must not be decoded
/// from that field as if it were a backing array.
#[test]
fn non_string_class_with_value_field_is_not_a_string() {
    let mut b = HeapBuilder::new();
    let sc = string_class(&mut b);
    make_string(&mut b, sc, "plain");
    let holder = b.class("shop/Holder", &[("value", T_OBJECT)]);
    let arr = b.prim_array(8, b"AKIAIOSFODNN7EXAMPLE");
    let mut d = Vec::new();
    obj_field(&mut d, arr);
    b.instance(holder, &d);
    let (_, total, _) = scan(b.build(), 1000);
    assert_eq!(total, 1, "Holder.value must not be treated as a String");
}

/// Personal data held by an object is reported in its own group with the holder
/// (`shop.Customer.email`) as location; a valid IBAN / Luhn card / e-mail match,
/// look-alikes (wrong checksum, `git@host`) do not.
#[test]
fn personal_data_is_grouped_and_attributed_to_the_holder() {
    use hprof_analyzer::secrets::FindingGroup;
    let mut b = HeapBuilder::new();
    let sc = string_class(&mut b);
    let cust = b.class(
        "shop/Customer",
        &[
            ("email", T_OBJECT),
            ("iban", T_OBJECT),
            ("card", T_OBJECT),
            ("note", T_OBJECT),
        ],
    );
    let email = make_string(&mut b, sc, "anna.muster7@example.com");
    let iban = make_string(&mut b, sc, "CH9300762011623852957");
    let card = make_string(&mut b, sc, "4000001234567899");
    let note = make_string(&mut b, sc, "git@github.com:org/repo.git");
    let mut d = Vec::new();
    for id in [email, iban, card, note] {
        obj_field(&mut d, id);
    }
    b.instance(cust, &d);
    // Wrong checksum / non-Luhn twins held by a second customer.
    let bad_iban = make_string(&mut b, sc, "CH9300762011623852958");
    let bad_card = make_string(&mut b, sc, "4000001234567898");
    let mut d = Vec::new();
    for id in [0, bad_iban, bad_card, 0] {
        obj_field(&mut d, id);
    }
    b.instance(cust, &d);
    let (findings, _, _) = scan(b.build(), 1000);
    let pii: Vec<&SecretFinding> = findings
        .iter()
        .filter(|f| f.group() == FindingGroup::PersonalData)
        .collect();
    let want = [
        ("Email address", "anna.muster7@example.com", "email"),
        ("IBAN", "CH9300762011623852957", "iban"),
        ("Payment card number", "4000001234567899", "card"),
    ];
    for (cat, value, field) in want {
        let f = pii
            .iter()
            .find(|f| f.value == value)
            .unwrap_or_else(|| panic!("{cat} {value} missing: {findings:?}"));
        assert_eq!(f.category, cat);
        assert_eq!(
            f.locations,
            [("shop.Customer".to_string(), field.to_string())]
        );
    }
    assert_eq!(pii.len(), 3, "look-alikes must not be reported: {pii:?}");
}
