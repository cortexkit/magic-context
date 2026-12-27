use serde_json::{json, Value};

use super::*;

#[test]
fn a_key_repeated_at_any_depth_is_refused() {
    for document in [
        r#"{"a":1,"a":1}"#,
        r#"{"a":{"b":1,"b":2}}"#,
        r#"{"a":[{"b":1},{"c":1,"c":1}]}"#,
        r#"[{"x":null,"x":null}]"#,
    ] {
        let error = from_slice(document.as_bytes()).unwrap_err();
        assert!(error.contains("repeated"), "{document}: {error}");
    }
}

#[test]
fn a_document_without_repeats_reads_as_serde_json_reads_it() {
    let document = br#" {"a":[1,-2,3.5,"x",true,null],"b":{"c":{}}} "#;
    assert_eq!(
        from_slice(document).unwrap(),
        serde_json::from_slice::<Value>(document).unwrap()
    );
    assert!(from_slice(br#"{"a":1} x"#).is_err(), "trailing data");
    assert!(from_slice(b"\xEF\xBB\xBF{}").is_err(), "byte-order mark");
}

#[test]
fn integral_numbers_become_the_exact_integer_and_nothing_else_changes() {
    let mut value: Value =
        from_slice(br#"{"a":3.0,"b":-2.0,"c":3.5,"d":4.31e2,"e":1e30,"f":7,"g":[0.0,"3.0"]}"#)
            .unwrap();
    integral_numbers_as_integers(&mut value);
    assert_eq!(value["a"].as_u64(), Some(3));
    assert_eq!(value["b"].as_i64(), Some(-2));
    assert_eq!(value["c"], json!(3.5));
    assert_eq!(value["d"].as_u64(), Some(431));
    assert!(value["e"].is_f64(), "too large for an integer");
    assert_eq!(value["f"].as_u64(), Some(7));
    assert_eq!(value["g"], json!([0, "3.0"]));
}

/// The compiled packs read the same through the strict reader and the
/// integer step as through `serde_json`: neither repeats a key or writes a
/// number with a fraction.
#[test]
fn the_compiled_manifests_read_exactly_as_before() {
    crate::memory_profile::embedded_packages(|name, ck, _| {
        let mut strict = from_slice(ck).unwrap();
        integral_numbers_as_integers(&mut strict);
        assert_eq!(
            strict,
            serde_json::from_slice::<Value>(ck).unwrap(),
            "{name}"
        );
    });
}
