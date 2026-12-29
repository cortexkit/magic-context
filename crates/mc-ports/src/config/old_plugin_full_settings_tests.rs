use super::*;
use crate::config::{managed, review, Loader};
use subc_client_rs::config::{Layer, LayerValue, ValidationContext};

/// Author every named property, including properties below optional objects.
/// Give open maps a sample entry and prefer the most detailed union branch.
fn author(schema: &Value) -> Value {
    if let Some(properties) = schema["properties"].as_object() {
        return Value::Object(
            properties
                .iter()
                .map(|(key, value)| (key.clone(), author(value)))
                .collect(),
        );
    }
    if let Some(options) = schema["anyOf"].as_array() {
        return options
            .iter()
            .find(|branch| branch["properties"].is_object())
            .or_else(|| options.first())
            .map(author)
            .unwrap();
    }
    if let Some(value) = schema.get("default").or_else(|| schema.get("const")) {
        return value.clone();
    }
    if let Some(value) = schema["enum"].get(0) {
        return value.clone();
    }
    match schema["type"].as_str() {
        Some("object") if schema["additionalProperties"].is_object() => {
            json!({"example":author(&schema["additionalProperties"])})
        }
        Some("object") => json!({}),
        Some("array") => json!([author(&schema["items"])]),
        Some("integer" | "number") => schema.get("minimum").cloned().unwrap_or(json!(1)),
        Some("boolean") => json!(false),
        _ => json!("example"),
    }
}

#[test]
fn a_full_plugin_file_produces_a_safe_document_equivalent_to_rewriting_it() {
    let plugin_schema: Value =
        serde_json::from_str(include_str!("../../../../assets/magic-context.schema.json")).unwrap();
    let mut plugin = author(&plugin_schema);
    plugin["execute_threshold_percentage"] = json!(78);
    plugin["execute_threshold_tokens"] = json!({"example/model": 120_000});
    plugin["embedding"]["provider"] = json!("openai-compatible");
    plugin["embedding"]["endpoint"] = json!("https://embedding.example/v1");
    plugin["embedding"]["api_key"] = json!("full-schema-embedding-key");
    plugin["rerank"]["provider"] = json!("off");
    plugin["rerank"]["api_key"] = json!("{file:full-schema-rerank-key}");
    let report = report(&plugin, &[]);
    for printable in [
        serde_json::to_string(&report).unwrap(),
        format!("{report:?}"),
    ] {
        assert!(!printable.contains("full-schema-embedding-key"));
        assert!(!printable.contains("full-schema-rerank-key"));
    }
    let document = report.settings.unwrap();
    assert_eq!(document["execute_threshold_percentage"]["default"], 78);
    review::schema()
        .review_tuple(
            &[LayerValue::new(Layer::User, document.clone())],
            &ValidationContext::new(crate::MODULE_ID, None),
        )
        .expect("the module can approve an exported document");

    let root = tempfile::tempdir().unwrap();
    let rewritten = root.path().join("magic-context.module.jsonc");
    // The in-place rewrite deliberately leaves unresolved keys for the person
    // to fix. Compare the settings after removing the same two credentials.
    for provider in ["embedding", "rerank"] {
        plugin[provider].as_object_mut().unwrap().remove("api_key");
    }
    std::fs::write(&rewritten, serde_json::to_vec(&plugin).unwrap()).unwrap();
    assert!(matches!(
        managed::rewrite_0_49(&rewritten, root.path()),
        managed::Rewrite::Rewritten(_)
    ));
    let exported = root.path().join("exported.jsonc");
    std::fs::write(&exported, document.to_string()).unwrap();

    let read = |file| Loader::with_user_path(file).resolve(None, "example/model", 150_000);
    let mut expected = read(rewritten);
    let mut actual = read(exported);
    assert_eq!(actual.execute_threshold_percentage, 80.0);
    assert!(actual.rerank == expected.rerank);
    let provider = |settings: &mut crate::config::pass_settings::Settings| {
        let provider = settings
            .embedding
            .take()
            .expect("remote embedding is configured");
        (
            provider.model_id(),
            provider.endpoint().map(str::to_owned),
            format!("{provider:?}"),
        )
    };
    assert_eq!(provider(&mut actual), provider(&mut expected));
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
}
