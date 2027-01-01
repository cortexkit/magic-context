//! `assets/settings-schema.json` against the daemon's rules, the keys today's
//! readers take, and the settings documented on the module page.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};
use subc_client_rs::config::{Layer, LayerValue, ValidationContext};
use subc_config::{settings_coverage, SettingsCoverage};

use crate::config::review::{catalog_value, schema, schema_value};

fn context() -> ValidationContext {
    ValidationContext::new("magic-context", None)
}

fn review(user: Value) -> Result<subc_client_rs::config::ConfigView, String> {
    schema()
        .review_tuple(&[LayerValue::new(Layer::User, user)], &context())
        .map(|tuple| {
            subc_client_rs::config::ConfigView::new(
                1,
                tuple.effective,
                tuple.sources,
                vec![],
                subc_client_rs::config::ConfigStatus::Active,
            )
        })
        .map_err(|refusal| format!("{refusal:?}"))
}

#[test]
fn the_schema_follows_the_daemons_rules() {
    let _: subc_config::Schema = subc_client_rs::config::Schema::new(schema_value().clone())
        .expect("the daemon's rules accept it");
    let _: subc_config::Layer = Layer::User;
}

/// With Settings protection on, the Alfonso app saves a change of an ordinary
/// setting without asking who is there. Every other setting is named here, so
/// that a new one gets a decision: it can start paid work or more of it, send
/// text to another service, change what is remembered, or put free text or a
/// file into prompts. A number that is ordinary has a maximum, so that a
/// typing mistake can't make every request huge.
#[test]
fn only_settings_that_guard_something_ask_who_is_there() {
    let schema = subc_client_rs::config::Schema::new(catalog_value().clone()).unwrap();
    let mut guarding: Vec<String> = schema
        .settings_without_classification()
        .into_iter()
        // When a nightly task runs, and for which projects.
        .filter(|path| !path.starts_with("/dreamer/tasks/"))
        .collect();
    guarding.sort();
    let mut expected = vec![
        // When a summary is made, and whether memories get short forms.
        "/execute_threshold_percentage/*",
        "/execute_threshold_tokens/*",
        "/mural/enabled",
        "/project_docs/enabled",
        "/own_chats/manage",
        "/protected_tools/*",
        "/memory/enabled",
        "/memory/auto_promote",
        "/memory/auto_search/enabled",
        "/memory/auto_search/min_prompt_chars",
        "/memory/git_commit_indexing/enabled",
        "/memory/git_commit_indexing/since_days",
        "/memory/git_commit_indexing/max_commits",
        "/commit_cluster_trigger/enabled",
        "/commit_cluster_trigger/min_clusters",
        "/prompt_surface/tool_descriptions/ctx_reduce",
        "/prompt_surface/tool_descriptions/ctx_expand",
        "/prompt_surface/tool_descriptions/ctx_note",
        "/prompt_surface/tool_descriptions/ctx_memory",
        "/prompt_surface/tool_descriptions/ctx_search",
        "/prompt_surface/tool_descriptions/ctx_keep",
        "/prompt_surface/guidance_override_path",
        "/prompt_surface/guidance_override_text",
        "/rerank/enabled",
        "/rerank/provider",
        "/rerank/top_n",
        "/dreamer/enabled",
        "/dreamer/max_tokens",
        "/dreamer/maintenance_default",
        "/dreamer/project_settings/*/maintenance",
        "/dreamer/project_settings/*/branches",
    ];
    expected.sort_unstable();
    let services =
        |path: &&String| path.starts_with("/embedding/") || path.starts_with("/rerank_backend/");
    assert!(guarding.iter().any(|path| services(&path)));
    guarding.retain(|path| !services(&path));
    assert_eq!(guarding, expected);

    let mut nodes = Vec::new();
    walk(catalog_value(), String::new(), &mut nodes);
    for (path, node) in nodes {
        if node["x-ck-guards"] == false
            && matches!(node["type"].as_str(), Some("integer" | "number"))
        {
            assert!(node["maximum"].is_number(), "{path} has no maximum");
        }
    }
}

#[test]
fn module_page_documents_settings_schema() {
    let page = std::fs::read_to_string("../../docs/module/magic-context.md")
        .expect("read docs/module/magic-context.md from the workspace");
    // The page documents the settings of every task kind, not only the
    // kinds the packs installed on the computer running the test declare.
    let coverage =
        settings_coverage(catalog_value(), &page).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        coverage,
        SettingsCoverage {
            section_found: true,
            missing: vec![],
            unknown: vec![],
            duplicate: vec![],
        }
    );
}

/// Every node under `node`, by pointer, with what kind of node it is.
fn walk<'a>(node: &'a Value, path: String, out: &mut Vec<(String, &'a Value)>) {
    out.push((path.clone(), node));
    for (key, child) in node["properties"].as_object().into_iter().flatten() {
        walk(child, crate::config::edit::child(&path, key), out);
    }
    for child in node["patternProperties"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, child)| child)
    {
        walk(child, format!("{path}/*"), out);
    }
    if let Some(items) = node.get("items") {
        walk(items, format!("{path}/[]"), out);
    }
    for (index, branch) in node["oneOf"].as_array().into_iter().flatten().enumerate() {
        walk(branch, format!("{path}|{index}"), out);
    }
}

const LEVEL: &str = "x-ck-level";
const SHOWN_WHEN: &str = "x-ck-shown-when";

#[test]
fn daemon_rules_refuse_a_simpler_child_and_an_unknown_level() {
    for level in ["simple", "intermediate"] {
        let mut declaration = schema_value().clone();
        declaration["properties"]["mural"]["properties"]["enabled"][LEVEL] = json!(level);
        let refusal = subc_client_rs::config::Schema::new(declaration)
            .expect_err("the daemon's rules refuse this level");
        assert_eq!(refusal.code, subc_config::RefusalCode::SchemaInvalid);
        assert_eq!(refusal.path, "/mural/enabled");
        println!("{level}: {:?} at {}", refusal.code, refusal.path);
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SettingsLevel {
    Simple,
    Advanced,
    Expert,
}

fn settings_level(node: &Value) -> Option<SettingsLevel> {
    match node[LEVEL].as_str()? {
        "simple" => Some(SettingsLevel::Simple),
        "advanced" => Some(SettingsLevel::Advanced),
        "expert" => Some(SettingsLevel::Expert),
        _ => None,
    }
}

fn is_settings_group(node: &Value) -> bool {
    node["type"] == "object"
        && node.get("x-ck-kind").is_none()
        && node.get("patternProperties").is_none()
        && node.get("oneOf").is_none()
}

/// Walk the named settings and groups, without entering a setting's value schema.
fn named_settings(schema: &Value) -> BTreeMap<String, &Value> {
    fn add_children<'a>(node: &'a Value, path: &str, nodes: &mut BTreeMap<String, &'a Value>) {
        for (key, child) in node["properties"].as_object().into_iter().flatten() {
            let pointer = crate::config::edit::child(path, key);
            if is_settings_group(child) {
                add_children(child, &pointer, nodes);
            }
            nodes.insert(pointer, child);
        }
    }

    let mut nodes = BTreeMap::new();
    add_children(schema, "", &mut nodes);
    nodes
}

fn settings_level_nodes() -> BTreeMap<String, &'static Value> {
    named_settings(schema_value())
}

fn declared_schema() -> Value {
    #[cfg(feature = "managed-settings")]
    {
        let temp = tempfile::tempdir().unwrap();
        crate::config::Loader::with_user_path(temp.path().join("magic-context.jsonc"))
            .managed(temp.path())
            .config_declaration()
            .unwrap()
            .schema
    }
    #[cfg(not(feature = "managed-settings"))]
    schema_value().clone()
}

const PROVIDER_FIELDS: [&str; 2] = ["embedding", "rerank_backend"];
const REQUIRES: &str = "x-ck-requires";
// The Local AI Engine module declares this capability when the engine is
// present, even when no model is installed.
const LOCAL_ENGINE: &str = "local-embed-rerank/v1";

fn provider_schema<'a>(declaration: &'a Value, group: &str) -> &'a Value {
    &declaration["properties"][group]["properties"]["provider"]
}

#[test]
fn provider_choices_pin_the_declared_labels_and_values() {
    let declaration = declared_schema();
    let local_engine = json!({
        "const": "synapse",
        "title": "Local AI Engine",
        "description": "Runs on this computer."
    });
    let expected = [
        json!([
            local_engine,
            {"const": "openai-compatible", "title": "OpenAI-compatible service", "description": "A remote endpoint with the OpenAI embeddings API."},
            {"const": "off", "title": "Off", "description": "Search by words only."}
        ]),
        json!([
            local_engine,
            {"const": "remote", "title": "Remote service", "description": "A hosted /rerank endpoint."}
        ]),
    ];
    for (group, choices) in PROVIDER_FIELDS.into_iter().zip(expected) {
        let provider = provider_schema(&declaration, group);
        assert_eq!(provider["type"], "string", "/{group}/provider");
        assert_eq!(provider["default"], "synapse", "/{group}/provider");
        assert!(provider.get("enum").is_none(), "/{group}/provider");
        let mut branches = provider["oneOf"].as_array().unwrap().clone();
        for branch in &mut branches {
            branch.as_object_mut().unwrap().remove(REQUIRES);
        }
        assert_eq!(json!(branches), choices, "/{group}/provider");
    }
}

#[test]
fn synapse_provider_choices_require_the_local_engine() {
    let declaration = declared_schema();
    for group in PROVIDER_FIELDS {
        let local = provider_schema(&declaration, group)["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|branch| branch["const"] == "synapse")
            .expect("a synapse choice");
        assert_eq!(local[REQUIRES], json!([LOCAL_ENGINE]), "/{group}/provider");
    }
}

#[test]
fn no_other_provider_choice_requires_the_local_engine() {
    let declaration = declared_schema();
    for group in PROVIDER_FIELDS {
        let provider = provider_schema(&declaration, group);
        assert!(provider.get(REQUIRES).is_none(), "/{group}/provider");
        for branch in provider["oneOf"].as_array().unwrap() {
            if branch["const"] != "synapse" {
                assert!(
                    branch.get(REQUIRES).is_none(),
                    "/{group}/provider: {} must not carry a requirement",
                    branch["const"]
                );
            }
        }
    }
}

#[test]
fn titled_provider_choices_validate_like_the_previous_enums() {
    use subc_config::{Refusal, RefusalCode, RefusalRule, Schema};

    let enums: [&[&str]; 2] = [
        &["synapse", "openai-compatible", "off"],
        &["synapse", "remote"],
    ];
    let titled = declared_schema();
    let mut previous = titled.clone();
    for (group, values) in PROVIDER_FIELDS.into_iter().zip(enums) {
        let field = previous["properties"][group]["properties"]["provider"]
            .as_object_mut()
            .unwrap();
        field.remove("oneOf");
        field.insert("enum".into(), json!(values));
    }
    let [previous, titled] =
        [previous, titled].map(|declaration| Schema::new(declaration).unwrap());
    let context = context();
    let review = |schema: &Schema, value| {
        schema.review_tuple(&[LayerValue::new(Layer::User, value)], &context)
    };

    let defaults = review(&previous, json!({})).unwrap();
    assert_eq!(review(&titled, json!({})).unwrap(), defaults);
    for embedding in enums[0] {
        for rerank in enums[1] {
            let user = json!({
                "embedding": {"provider": embedding},
                "rerank_backend": {"provider": rerank}
            });
            let old = review(&previous, user.clone()).unwrap();
            let new = review(&titled, user).unwrap();
            assert_eq!(new.effective["embedding"]["provider"], *embedding);
            assert_eq!(new.effective["rerank_backend"]["provider"], *rerank);
            assert_eq!(new, old);
        }
    }

    for (group, values) in PROVIDER_FIELDS.into_iter().zip(enums) {
        let user = json!({(group): {"provider": "not-a-provider"}});
        let expected = Refusal::new(
            RefusalCode::ValueInvalid,
            format!("/{group}/provider"),
            None,
        )
        .with_rule(RefusalRule::Enum {
            values: values.iter().map(|value| json!(value)).collect(),
        });
        assert_eq!(review(&previous, user.clone()).unwrap_err(), expected);
        assert_eq!(review(&titled, user).unwrap_err(), expected);
    }
}

#[test]
fn shown_when_annotations_name_other_visible_leaves() {
    check_shown_when(&declared_schema()).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn hidden_embedding_dimensions_are_retained_and_still_validated() {
    let mut user = json!({"embedding": {"provider": "synapse", "dimensions": 256}});
    let approved = review(user.clone()).unwrap();
    assert_eq!(approved.effective["embedding"]["dimensions"], 256);
    user["embedding"]["dimensions"] = json!(8193);
    assert!(review(user).unwrap_err().contains("/embedding/dimensions"));
}

#[test]
fn shown_when_matches_only_the_supported_conditions() {
    let schema = declared_schema();
    let hints: BTreeMap<_, _> = named_settings(&schema)
        .into_iter()
        .filter_map(|(path, node)| node.get(SHOWN_WHEN).map(|hint| (path, hint.clone())))
        .collect();
    let mut expected = BTreeMap::new();
    for (group, setting, equals, fields) in [
        (
            "/embedding",
            "/embedding/provider",
            json!("openai-compatible"),
            &[
                "endpoint",
                "api_key",
                "input_type",
                "query_input_type",
                "query_instruction",
                "document_prefix",
                "truncate",
                "dimensions",
            ][..],
        ),
        (
            "/embedding",
            "/embedding/provider",
            json!("synapse"),
            &["module"][..],
        ),
        (
            "/rerank",
            "/rerank_backend/provider",
            json!("remote"),
            &["timeout_ms", "top_n"],
        ),
        (
            "/rerank_backend",
            "/rerank_backend/provider",
            json!("remote"),
            &["endpoint", "api_key", "model"],
        ),
        (
            "/memory/auto_search",
            "/memory/auto_search/enabled",
            json!(true),
            &["score_threshold", "min_prompt_chars"],
        ),
        (
            "/memory/git_commit_indexing",
            "/memory/git_commit_indexing/enabled",
            json!(true),
            &["since_days", "max_commits"],
        ),
        (
            "/commit_cluster_trigger",
            "/commit_cluster_trigger/enabled",
            json!(true),
            &["min_clusters"],
        ),
        (
            "/caveman_text_compression",
            "/caveman_text_compression/enabled",
            json!(true),
            &["min_chars"],
        ),
    ] {
        for field in fields {
            expected.insert(
                format!("{group}/{field}"),
                json!({"setting":setting,"equals":equals}),
            );
        }
    }
    assert_eq!(hints, expected);
}

fn check_shown_when(schema: &Value) -> Result<(), String> {
    fn check(
        node: &Value,
        schema_path: &str,
        named: &BTreeMap<String, &Value>,
    ) -> Result<(), String> {
        if let Some(hint) = node.get(SHOWN_WHEN) {
            let (path, _) = named
                .iter()
                .find(|(_, candidate)| std::ptr::eq(node, **candidate))
                .ok_or_else(|| {
                    format!("{schema_path}: {SHOWN_WHEN} is not on a named setting or group")
                })?;
            if !hint.as_object().is_some_and(|members| members.len() == 2) {
                return Err(format!(
                    "{path}: {SHOWN_WHEN} must contain only setting and equals"
                ));
            }
            let target = hint["setting"]
                .as_str()
                .ok_or_else(|| format!("{path}: {SHOWN_WHEN} needs a settings pointer"))?;
            if path == target {
                return Err(format!("{path}: {SHOWN_WHEN} refers to itself"));
            }
            let leaf = named.get(target).ok_or_else(|| {
                format!("{path}: {SHOWN_WHEN} refers to nonexistent setting {target}")
            })?;
            if is_settings_group(leaf) {
                return Err(format!("{path}: {target} is a group, not a leaf"));
            }
            if named.iter().any(|(prefix, node)| {
                node["x-ck-hidden"] == true
                    && (prefix == target
                        || target
                            .strip_prefix(prefix)
                            .is_some_and(|tail| tail.starts_with('/')))
            }) {
                return Err(format!(
                    "{path}: {SHOWN_WHEN} refers to hidden setting {target}"
                ));
            }
            if !matches!(
                hint["equals"],
                Value::String(_) | Value::Number(_) | Value::Bool(_)
            ) {
                return Err(format!(
                    "{path}: {SHOWN_WHEN} comparison must be a string, number or boolean"
                ));
            }
        }
        // Check the whole declaration, including branches never visited by the
        // named-settings walk. A hint inside one of those branches is invalid.
        match node {
            Value::Object(members) => {
                for (key, value) in members {
                    check(value, &crate::config::edit::child(schema_path, key), named)?;
                }
            }
            Value::Array(values) => {
                for (i, value) in values.iter().enumerate() {
                    check(value, &format!("{schema_path}/{i}"), named)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    check(schema, "", &named_settings(schema))
}

#[test]
fn shown_when_invalid_annotations_are_refused_by_both_checks() {
    const SOURCE: &str = "/properties/embedding/properties/input_type";
    let hint = |setting, equals| json!({"setting": setting, "equals": equals});
    let good = hint("/embedding/provider", json!("openai-compatible"));
    for (location, mark, reason) in [
        (
            SOURCE,
            hint("/embedding/missing", json!(true)),
            "nonexistent setting",
        ),
        (
            SOURCE,
            hint("/embedding/input_type", json!(true)),
            "refers to itself",
        ),
        (SOURCE, hint("/embedding", json!(true)), "not a leaf"),
        (
            SOURCE,
            hint("/embedding/provider", json!([])),
            "string, number or boolean",
        ),
        ("", good.clone(), "not on a named setting"),
        (
            "/properties/embedding/properties/query_instruction/oneOf/0",
            good.clone(),
            "not on a named setting",
        ),
        (
            "/properties/dreamer/properties/project_settings/patternProperties/^pj-[0-9a-f]{16}$",
            good.clone(),
            "not on a named setting",
        ),
        (
            "/properties/dreamer/properties/project_settings/patternProperties/^pj-[0-9a-f]{16}$/properties/branches/items",
            good.clone(),
            "not on a named setting",
        ),
    ] {
        let mut invalid = declared_schema();
        invalid.pointer_mut(location).unwrap()[SHOWN_WHEN] = mark;
        let diagnostic = check_shown_when(&invalid).unwrap_err();
        assert!(diagnostic.contains(reason), "{diagnostic}");
        assert_eq!(
            subc_config::Schema::new(invalid).unwrap_err().code,
            subc_config::RefusalCode::SchemaInvalid
        );
    }

    let mut invalid = declared_schema();
    invalid["properties"]["embedding"]["properties"]["provider"]["x-ck-hidden"] = json!(true);
    invalid.pointer_mut(SOURCE).unwrap()[SHOWN_WHEN] = good;
    assert!(check_shown_when(&invalid)
        .unwrap_err()
        .contains("hidden setting"));
    assert_eq!(
        subc_config::Schema::new(invalid).unwrap_err().code,
        subc_config::RefusalCode::SchemaInvalid
    );
}

#[test]
fn only_settings_and_groups_declare_valid_levels() {
    let settings = settings_level_nodes();
    let mut all_nodes = Vec::new();
    walk(schema_value(), String::new(), &mut all_nodes);
    for (path, node) in all_nodes {
        if settings.contains_key(&path) {
            assert!(
                settings_level(node).is_some(),
                "{path}: missing or invalid {LEVEL} ({})",
                node[LEVEL]
            );
        } else {
            assert!(node.get(LEVEL).is_none(), "{path}: unexpected {LEVEL}");
        }
    }
}

#[test]
fn settings_group_levels_match_their_simplest_child() {
    let nodes = settings_level_nodes();
    let mut simplest = BTreeMap::new();
    for (path, node) in &nodes {
        let (parent, _) = path.rsplit_once('/').unwrap();
        if let (Some(level), Some(parent_level)) = (
            settings_level(node),
            nodes.get(parent).and_then(|node| settings_level(node)),
        ) {
            assert!(
                level >= parent_level,
                "{path}: {level:?} is simpler than {parent} ({parent_level:?})"
            );
            simplest
                .entry(parent)
                .and_modify(|minimum: &mut SettingsLevel| *minimum = (*minimum).min(level))
                .or_insert(level);
        }
    }
    for (parent, minimum) in simplest {
        assert_eq!(
            settings_level(nodes[parent]),
            Some(minimum),
            "{parent}: the group must match its simplest child"
        );
    }
}

#[test]
fn simple_and_expert_settings_are_pinned() {
    let nodes = settings_level_nodes();
    let paths_at = |level| {
        nodes
            .iter()
            .filter(|(_, node)| !is_settings_group(node) && settings_level(node) == Some(level))
            .map(|(path, _)| path.as_str())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(
        paths_at(SettingsLevel::Simple),
        BTreeSet::from([
            "/clock_note",
            "/dreamer/enabled",
            "/language",
            "/memory/auto_promote",
            "/memory/auto_search/enabled",
            "/memory/enabled",
            "/own_chats/manage",
            "/project_docs/enabled",
        ])
    );
    assert_eq!(
        paths_at(SettingsLevel::Expert),
        BTreeSet::from([
            "/caveman_text_compression/min_chars",
            "/commit_cluster_trigger/min_clusters",
            "/dreamer/tasks/keeper/projects",
            "/dreamer/tasks/keeper/schedule",
            "/embedding/dimensions",
            "/embedding/document_prefix",
            "/embedding/input_type",
            "/embedding/max_input_tokens",
            "/embedding/module",
            "/embedding/query_input_type",
            "/embedding/query_instruction",
            "/embedding/truncate",
            "/execute_threshold_tokens",
            "/history_budget_percentage",
            "/keep_reasoning_tokens",
            "/keep_subagents",
            "/memory/auto_search/min_prompt_chars",
            "/memory/auto_search/score_threshold",
            "/prompt_surface/default",
            "/prompt_surface/guidance_override_path",
            "/prompt_surface/guidance_override_text",
            "/prompt_surface/models",
            "/prompt_surface/tool_descriptions/ctx_expand",
            "/prompt_surface/tool_descriptions/ctx_keep",
            "/prompt_surface/tool_descriptions/ctx_memory",
            "/prompt_surface/tool_descriptions/ctx_note",
            "/prompt_surface/tool_descriptions/ctx_reduce",
            "/prompt_surface/tool_descriptions/ctx_search",
            "/protected_tokens",
            "/protected_tools",
            "/rerank/provider",
            "/rerank/timeout_ms",
            "/rerank/top_n",
        ])
    );
}

#[test]
fn every_schema_node_has_a_title() {
    let mut nodes = Vec::new();
    walk(schema_value(), String::new(), &mut nodes);
    assert!(nodes.len() > 100, "{}", nodes.len());
    for (path, node) in nodes {
        assert!(
            node["title"]
                .as_str()
                .is_some_and(|title| !title.trim().is_empty()),
            "{path}: no title"
        );
    }
    assert_eq!(schema_value()["title"], "Magic Context");
}

#[test]
fn every_node_carries_its_metadata_and_keeps_the_daemons_rules() {
    let mut nodes = Vec::new();
    walk(schema_value(), String::new(), &mut nodes);
    assert!(nodes.len() > 100, "{}", nodes.len());
    let titled_values: BTreeSet<_> = nodes
        .iter()
        .filter(|(_, node)| node["type"] == "string")
        .filter_map(|(_, node)| node["oneOf"].as_array())
        .flatten()
        .map(std::ptr::from_ref)
        .collect();
    for (path, node) in nodes {
        let map = node.as_object().expect("a schema node is an object");
        for refused in [
            "allOf",
            "anyOf",
            "if",
            "then",
            "else",
            "$ref",
            "$dynamicRef",
        ] {
            assert!(!map.contains_key(refused), "{path}: {refused}");
        }
        if !path.is_empty() {
            assert!(
                node["description"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{path}: no description"
            );
        }
        // A titled value labels a scalar choice; layer and apply policy belong
        // to the string field, not to its individual choices.
        if titled_values.contains(&std::ptr::from_ref(node)) {
            continue;
        }
        assert_eq!(node["x-ck-apply"], "live", "{path}");
        let shared = path.is_empty()
            || [
                "/execute_threshold_percentage",
                "/execute_threshold_tokens",
                "/protected_tokens",
                "/history_budget_percentage",
                "/keep_reasoning_tokens",
                "/protected_tools",
                "/memory",
                "/mural",
                "/commit_cluster_trigger",
                "/caveman_text_compression",
                "/prompt_surface/default",
                "/prompt_surface/models",
                "/rerank/enabled",
            ]
            .iter()
            .any(|base| {
                path == *base
                    || path
                        .strip_prefix(base)
                        .is_some_and(|suffix| suffix.starts_with(['/', '|']))
            })
            || matches!(path.as_str(), "/prompt_surface" | "/rerank");
        assert_eq!(
            node["x-ck-layers"],
            if shared {
                json!(["user", "workspace", "project"])
            } else if matches!(path.as_str(), "/project_docs" | "/project_docs/enabled") {
                json!(["user", "project"])
            } else if path == "/rerank/provider" {
                // Only a project's file from the 0.49 plugin still has it.
                json!(["project"])
            } else {
                json!(["user"])
            },
            "{path}"
        );
        // Only the switch that lets the keeper change memories by itself has a
        // stricter side: turning it on is marked as loosening a protection.
        let bound = (path == "/dreamer/tasks/keeper/apply")
            .then(|| json!(["raise_only", ["when_sure", "propose"]]));
        let found = map
            .get("x-ck-bound")
            .map(|bound| json!([bound, map.get("x-ck-ordering")]));
        assert_eq!(found, bound, "{path}");
        if path.is_empty() {
            continue;
        }
        let union = map.contains_key("oneOf") && node["type"] != "string";
        if union {
            // A union carries no default: the default is merged as the
            // lowest layer, and a layer may not switch a union's variant.
            assert!(!map.contains_key("default"), "{path}");
            assert!(!map.contains_key("type"), "{path}");
            for branch in node["oneOf"].as_array().unwrap() {
                assert_eq!(branch["type"], "object", "{path}");
                assert!(
                    branch["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("kind")),
                    "{path}"
                );
                assert!(branch["properties"]["kind"]["const"].is_string(), "{path}");
            }
            continue;
        }
        let kind = node["type"]
            .as_str()
            .unwrap_or_else(|| panic!("{path}: type is one string"));
        assert_ne!(kind, "null", "{path}");
        let section = kind == "object" && node.get("x-ck-kind").is_none();
        if section {
            assert_eq!(node["unevaluatedProperties"], false, "{path}");
            if let Some(patterns) = node["patternProperties"].as_object() {
                assert_eq!(patterns.len(), 1, "{path}");
                assert!(
                    node.get("additionalProperties")
                        .is_none_or(|open| open == false),
                    "{path}"
                );
            }
        }
        let required = node["x-ck-required"] == true;
        // A section holds fields and carries no value of its own. A union's
        // payload and a credential are required where they appear; every
        // other field has a default.
        if !section || node.get("patternProperties").is_some() {
            assert!(
                map.contains_key("default") != required,
                "{path}: exactly one of default and x-ck-required"
            );
        }
        if node["x-ck-kind"] == "credential_ref" {
            assert!(required, "{path}");
        }
    }
}

#[test]
fn every_union_variant_can_be_chosen_over_the_defaults() {
    for user in [
        json!({"protected_tokens": {"kind": "auto"}}),
        json!({"protected_tokens": {"kind": "tokens", "tokens": 4000}}),
        json!({"embedding": {"query_instruction": {"kind": "auto"}}}),
        json!({"embedding": {"query_instruction": {"kind": "none"}}}),
        json!({"embedding": {"query_instruction": {"kind": "text", "text": "q: "}}}),
        json!({"embedding": {"document_prefix": {"kind": "auto"}}}),
        json!({"embedding": {"document_prefix": {"kind": "text", "text": ""}}}),
        json!({"embedding": {"api_key": {"kind": "none"}}}),
        json!({"embedding": {"api_key": {"kind": "vault", "key": {"vault_ref": "openai"}}}}),
        json!({"rerank_backend": {"api_key": {"kind": "vault", "key": {"vault_ref": "cohere"}}}}),
    ] {
        review(user.clone()).unwrap_or_else(|refusal| panic!("{user}: {refusal}"));
    }
    for refused in [
        json!({"protected_tokens": {"kind": "tokens"}}),
        json!({"protected_tokens": 8000}),
        json!({"embedding": {"document_prefix": {"kind": "none"}}}),
        json!({"embedding": {"api_key": "sk-literal"}}),
        json!({"embedding": {"api_key": {"kind": "vault", "key": "sk-literal"}}}),
        json!({"embedding": {"endpoint": "{env:URL}"}}),
        json!({"clock_note": false}),
        json!({"dreamer": {"disable": true}}),
        json!({"temporal_awareness": true}),
        // Replaced by the per-project keys.
        json!({"dreamer": {"projects": {"kind": "all"}}}),
        json!({"dreamer": {"branches": {"pj-0123456789abcdef": ["next"]}}}),
    ] {
        assert!(review(refused.clone()).is_err(), "{refused}");
    }
}

#[test]
fn project_and_workspace_can_disable_rerank_but_cannot_redirect_a_user_key() {
    use subc_client_rs::config::{Layer, LayerValue, ValidationContext};
    let schema = crate::config::review::schema();
    let context = ValidationContext::new(crate::MODULE_ID, Some("pj-example".into()));
    let user = LayerValue::new(
        Layer::User,
        json!({"rerank_backend": {
            "provider": "remote", "endpoint": "https://user.example", "model": "user-model",
            "api_key": {"kind":"vault", "key":{"vault_ref":"user-key"}}
        }}),
    );
    for layer in [Layer::Workspace, Layer::Project] {
        let review = |overlay| {
            schema.review_tuple(&[user.clone(), LayerValue::new(layer, overlay)], &context)
        };
        let approved = review(json!({"rerank": {"enabled": false}})).unwrap();
        assert_eq!(approved.effective["rerank"]["enabled"], false);
        assert_eq!(
            approved.effective["rerank_backend"]["endpoint"],
            "https://user.example"
        );
        for overlay in [
            json!({"rerank_backend": {"provider":"synapse"}}),
            json!({"rerank_backend": {"module":"other"}}),
            json!({"rerank_backend": {"endpoint":"https://other.example"}}),
            json!({"rerank_backend": {"model":"other-model"}}),
            json!({"rerank_backend": {"api_key":{"kind":"vault", "key":{"vault_ref":"other-key"}}}}),
            json!({"rerank": {"timeout_ms":123}}),
            json!({"rerank": {"top_n":1}}),
            json!({"rerank": {"endpoint":"https://other.example"}}),
            json!({"language": "de"}),
        ] {
            assert!(
                review(overlay.clone()).is_err(),
                "accepted {layer:?} {overlay}"
            );
        }
    }
}

/// The schema's fields by pointer, map entries as `*`.
fn schema_fields() -> BTreeSet<String> {
    crate::config::review::fields()
        .iter()
        .flat_map(|field| {
            let node = schema_value()
                .pointer(&field.pointer.replace('/', "/properties/"))
                .unwrap_or_else(|| panic!("{}", field.pointer));
            if node.get("patternProperties").is_some() {
                vec![field.pointer.clone(), format!("{}/*", field.pointer)]
            } else {
                vec![field.pointer.clone()]
            }
        })
        .collect()
}

/// Every key today's readers take from the user's file, by pointer, with
/// `*` for a map's entries, from the code that reads it.
fn reader_keys() -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = [
        // config.rs `resolve_tiers` and `execute_threshold`.
        "/execute_threshold_percentage",
        "/execute_threshold_percentage/*",
        "/execute_threshold_tokens",
        "/execute_threshold_tokens/*",
        "/keep_reasoning_tokens",
        "/keep_reasoning_tokens/*",
        "/protected_tokens",
        "/protected_tools",
        "/protected_tools/*",
        "/history_budget_percentage",
        "/memory/enabled",
        "/memory/auto_promote",
        "/memory/injection_budget_tokens",
        "/mural/enabled",
        "/project_docs/enabled",
        "/memory/auto_search/enabled",
        "/memory/auto_search/score_threshold",
        "/memory/auto_search/min_prompt_chars",
        "/memory/git_commit_indexing/enabled",
        "/memory/git_commit_indexing/since_days",
        "/memory/git_commit_indexing/max_commits",
        "/language",
        "/keep_subagents",
        "/clock_note",
        // `Config::personal_mode`.
        "/own_chats/manage",
        // `commit_clusters` and `caveman`.
        "/commit_cluster_trigger/enabled",
        "/commit_cluster_trigger/min_clusters",
        "/caveman_text_compression/enabled",
        "/caveman_text_compression/min_chars",
        // `catalog_config` and `guidance_override`.
        "/prompt_surface/default",
        "/prompt_surface/models",
        "/prompt_surface/models/*",
        "/prompt_surface/tool_descriptions/ctx_expand",
        "/prompt_surface/tool_descriptions/ctx_keep",
        "/prompt_surface/tool_descriptions/ctx_memory",
        "/prompt_surface/tool_descriptions/ctx_note",
        "/prompt_surface/tool_descriptions/ctx_reduce",
        "/prompt_surface/tool_descriptions/ctx_search",
        "/prompt_surface/guidance_override_path",
        "/prompt_surface/guidance_override_text",
        // embedding.rs: `module`, read on its own.
        "/embedding/module",
        // search/rerank.rs `Reranker::from_tiers_in`.
        "/rerank/provider",
        "/rerank/module",
        "/rerank/endpoint",
        "/rerank/model",
        "/rerank/api_key",
        "/rerank/timeout_ms",
        "/rerank/top_n",
        // `dreamer_settings`.
        "/dreamer/disable",
        "/dreamer/maxTokens",
        "/dreamer/projects",
        "/dreamer/branches",
        "/dreamer/branches/*",
        "/dreamer/maintenance_default",
        "/dreamer/project_settings",
        "/dreamer/project_settings/*",
        "/dreamer/tasks/keeper/projects",
        "/dreamer/tasks/keeper/apply",
        "/dreamer/tasks/keeper/apply_min_confidence",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    keys.extend(
        crate::embedding::USER_KEYS
            .iter()
            .map(|key| format!("/embedding/{key}")),
    );
    keys.extend(
        crate::config::test_support::SECRET_SETTINGS
            .iter()
            .map(|key| (*key).to_owned()),
    );
    // The declared schema names only the installed packs' tasks. The startup
    // conversion removes any other task's settings from the user file, so
    // its reader never finds one.
    let named = crate::config::review::declared_task_kinds();
    keys.extend(
        crate::dreamer::tasks()
            .iter()
            .filter(|task| named.contains(task.kind()))
            .map(|task| format!("/dreamer/tasks/{}/schedule", task.kind())),
    );
    keys
}

/// A reader key's field in the schema, where the schema renamed or
/// reshaped it.
fn renamed(key: &str) -> &str {
    match key {
        "/dreamer/disable" => "/dreamer/enabled",
        "/dreamer/maxTokens" => "/dreamer/max_tokens",
        "/rerank/provider" => "/rerank_backend/provider",
        "/rerank/module" => "/rerank_backend/module",
        "/rerank/endpoint" => "/rerank_backend/endpoint",
        "/rerank/model" => "/rerank_backend/model",
        "/rerank/api_key" => "/rerank_backend/api_key",
        // Read when `apply` is unset, so older files keep their meaning.
        "/dreamer/tasks/keeper/apply_min_confidence" => "/dreamer/tasks/keeper/apply",
        // Read only from a file that sets neither per-project key; the
        // conversion moves them into those keys.
        "/dreamer/projects" => "/dreamer/maintenance_default",
        "/dreamer/branches" => "/dreamer/project_settings",
        "/dreamer/branches/*" => "/dreamer/project_settings/*",
        other => other,
    }
}

#[test]
fn each_key_todays_reader_takes_appears_in_the_schema_and_no_other() {
    let fields = schema_fields();
    let readers: BTreeSet<String> = reader_keys()
        .iter()
        .map(|key| renamed(key).to_owned())
        .collect();
    let missing: Vec<_> = readers.difference(&fields).collect();
    assert!(
        missing.is_empty(),
        "read today, missing from the schema: {missing:?}"
    );
    // `rerank.enabled` is how the schema says `rerank.provider: "off"`, and
    // only a project's file from the 0.49 plugin may still say it that way.
    let extra: Vec<_> = fields
        .difference(&readers)
        .filter(|field| !["/rerank/enabled", "/rerank/provider"].contains(&field.as_str()))
        .collect();
    assert!(
        extra.is_empty(),
        "in the schema, read by nothing today: {extra:?}"
    );
}

#[test]
fn the_dreamer_tasks_are_the_tasks_ck_mc_runs_with_their_default_schedules() {
    let registered: BTreeSet<&str> = crate::dreamer::tasks()
        .iter()
        .map(|task| task.kind())
        .collect();
    let listed: BTreeSet<&str> = crate::config::test_support::TASK_KINDS
        .into_iter()
        .collect();
    assert_eq!(registered, listed);
    // The asset has every kind; the declared schema names only the installed
    // packs' kinds, with these nodes (`task_schema_tests`).
    let tasks = catalog_value()
        .pointer("/properties/dreamer/properties/tasks/properties")
        .and_then(Value::as_object)
        .unwrap();
    assert_eq!(
        tasks.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        listed
    );
    for (kind, task) in tasks {
        assert_eq!(
            task["properties"]["schedule"]["default"],
            crate::dreamer::engine::default_schedule(kind),
            "{kind}"
        );
    }
}

#[test]
fn tool_descriptions_take_exactly_the_catalogs_tools() {
    let node = schema_value()
        .pointer("/properties/prompt_surface/properties/tool_descriptions")
        .unwrap();
    assert!(node.get("patternProperties").is_none());
    assert_eq!(node["additionalProperties"], false);
    let fields = node["properties"].as_object().unwrap();
    let catalog: BTreeSet<&str> = crate::catalog::definition()
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(
        fields.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        catalog
    );
    for (tool, field) in fields {
        assert_eq!(field["type"], "string", "{tool}");
        assert_eq!(field["title"], format!("{tool} description"), "{tool}");
        assert_eq!(
            field["description"],
            "Replaces the tool's built-in description; empty keeps the built-in one.",
            "{tool}"
        );
    }
    review(json!({"prompt_surface": {"tool_descriptions": {"ctx_search": "Search everything."}}}))
        .unwrap();
    for other in ["todowrite", "ctx_reduce_x", "CTX_REDUCE"] {
        assert!(
            review(json!({"prompt_surface": {"tool_descriptions": {(other): "x"}}})).is_err(),
            "{other}"
        );
    }
}

#[test]
fn model_maps_take_the_model_keys_todays_lookup_matches() {
    let pattern = regex::Regex::new(crate::config::convert::MODEL_KEY_PATTERN).unwrap();
    for key in [
        "default",
        "anthropic/claude-opus-5-5",
        "claude-opus-5",
        "openai/*",
        "openrouter/anthropic/claude-3.5-sonnet",
        "google-vertex-anthropic/claude-3-5-sonnet@20240620",
        "qwen2.5:7b",
        "bedrock/anthropic.claude-3-5-sonnet-20240620-v1:0",
    ] {
        assert!(pattern.is_match(key), "{key}");
    }
    // Every key today's lookup tries for a model is one a map can hold.
    for model in [
        "openrouter/anthropic/claude-3.5-sonnet",
        "openai-codex/gpt-5-codex",
        "google-vertex-anthropic/claude-3-5-sonnet@20240620",
        "ollama/qwen2.5:7b",
    ] {
        for key in crate::config::test_support::model_key_lookup_order(model) {
            assert!(pattern.is_match(&key), "{model}: {key}");
        }
    }
    for key in ["", "a b", "/x", "x/", "x/ y"] {
        assert!(!pattern.is_match(key), "{key:?}");
    }
    for pointer in [
        "/execute_threshold_percentage",
        "/execute_threshold_tokens",
        "/keep_reasoning_tokens",
        "/prompt_surface/models",
    ] {
        let node = schema_value()
            .pointer(&pointer.replace('/', "/properties/"))
            .unwrap();
        assert_eq!(
            node["patternProperties"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap(),
            crate::config::convert::MODEL_KEY_PATTERN,
            "{pointer}"
        );
    }
}

#[test]
fn key_kind_display_hint_inventory_is_exact() {
    let schema = declared_schema();
    let mut nodes = Vec::new();
    walk(&schema, String::new(), &mut nodes);
    let key_kinds: BTreeMap<_, _> = nodes
        .iter()
        .filter_map(|(path, node)| node.get("x-ck-key-kind").map(|kind| (path.as_str(), kind)))
        .collect();
    println!(
        "Schema x-ck-key-kind by settings path: {}",
        json!(key_kinds)
    );
    let model_ref = json!("model_ref");
    let project_ref = json!("project_ref");
    assert_eq!(
        key_kinds,
        BTreeMap::from([
            ("/dreamer/project_settings", &project_ref),
            ("/execute_threshold_percentage", &model_ref),
            ("/execute_threshold_tokens", &model_ref),
            ("/keep_reasoning_tokens", &model_ref),
            ("/prompt_surface/models", &model_ref),
        ])
    );
}

#[test]
fn model_key_kind_keeps_provider_wildcards_in_settings() {
    let view = review(json!({
        "keep_reasoning_tokens": {"openai/*": 3000},
        "prompt_surface": {"models": {"openai/*": "light"}}
    }))
    .expect("the daemon's schema rules accept provider wildcard keys");
    assert_eq!(view.effective["keep_reasoning_tokens"]["openai/*"], 3000);
    assert_eq!(
        view.effective["prompt_surface"]["models"]["openai/*"],
        "light"
    );
}

#[test]
fn the_schema_defaults_are_the_readers_defaults() {
    use crate::config::UserTier;
    let defaults = schema().defaults();
    let from_code =
        crate::config::resolve_for_test(json!({}), json!({}), "anthropic/claude-opus-5-5", 200_000);
    // Read as values the person set, every default resolves to what the
    // code does with nothing set; only the threshold's source says the
    // person set it.
    let tier = UserTier::from_managed(defaults.clone());
    let from_schema = crate::config::resolve_for_test(
        tier.value().clone(),
        json!({}),
        "anthropic/claude-opus-5-5",
        200_000,
    );
    assert_eq!(from_schema.execute_threshold_source, "user_percentage");
    let mut relabelled = from_schema.clone();
    relabelled.execute_threshold_source = from_code.execute_threshold_source;
    crate::ports_joined_tests::config_equivalence::assert_same(
        &relabelled,
        &from_code,
        "schema defaults",
    );
    let path = std::path::Path::new("/settings/magic-context.jsonc");
    assert_eq!(
        format!(
            "{:?}",
            crate::config::catalog_config_for_test(Some(tier.value()), &[], path)
        ),
        format!(
            "{:?}",
            crate::config::catalog_config_for_test(None, &[], path)
        )
    );
    let dreamer = crate::config::test_support::dreamer_settings(Some(tier.value())).unwrap();
    let default = crate::dreamer::engine::Settings::default();
    assert_eq!(dreamer.budget_tokens, default.budget_tokens);
    assert_eq!(dreamer.projects, default.projects);
    assert_eq!(dreamer.keeper_projects, default.keeper_projects);
    assert_eq!(dreamer.apply_min_confidence, default.apply_min_confidence);
    assert_eq!(default.apply_min_confidence, 90);
    // Each task the installed packs declare gets its schedule from the
    // schema; any other falls back to the code's default schedule
    // (`Settings::schedule`), which is the same.
    let named = schema_value()
        .pointer("/properties/dreamer/properties/tasks/properties")
        .and_then(Value::as_object)
        .unwrap();
    for kind in crate::config::test_support::TASK_KINDS {
        assert_eq!(
            dreamer.schedules.get(kind).map(String::as_str),
            named
                .contains_key(kind)
                .then(|| crate::dreamer::engine::default_schedule(kind)),
            "{kind}"
        );
    }
    // A delivered view marks the defaults as defaults, so the user tier
    // leaves them out.
    let view = review(json!({})).unwrap();
    assert_eq!(view.effective, defaults);
    let tier = UserTier::from_view(&view.effective, &view.sources);
    assert_eq!(tier.value(), &json!({}));
}

#[test]
fn keeper_projects_survive_conversion_without_changing_other_task_settings() {
    let user = json!({"dreamer":{"tasks":{
        "keeper":{"projects":{"kind":"listed", "projects":["one", "two"]}, "schedule":"0 1 * * *"},
        "curate":{"schedule":"0 4 * * 0"},
        "maintain-docs":{"schedule":""}
    }}});
    assert!(crate::config::convert::convert_0_49(&user).0.is_empty());
    let checked = review(user).unwrap();
    let tier = crate::config::UserTier::from_view(&checked.effective, &checked.sources);
    let settings = crate::config::test_support::dreamer_settings(Some(tier.value())).unwrap();
    assert_eq!(
        settings.keeper_projects,
        Some(vec!["one".into(), "two".into()])
    );
    assert_eq!(settings.schedules["keeper"], "0 1 * * *");
    assert_eq!(settings.schedules["curate"], "0 4 * * 0");
    assert_eq!(settings.schedules["maintain-docs"], "");
    let invalid = json!({"dreamer":{"tasks":{"keeper":{"projects":{"kind":"listed", "projects":["one", 2]}}}}});
    assert!(review(invalid.clone()).is_err());
    let (edits, _) = crate::config::convert::convert_0_49(&invalid);
    assert_eq!(
        edits,
        [crate::config::edit::Edit::set(
            "/dreamer/tasks/keeper/projects",
            json!({"kind":"listed", "projects":[]})
        )]
    );
}

#[test]
fn absent_and_empty_keeper_projects_stay_distinct_through_managed_settings() {
    let path = "/dreamer/tasks/keeper/projects";
    for (user, expected) in [
        (
            json!({"dreamer":{"tasks":{"keeper":{"schedule":"0 1 * * *"}}}}),
            None,
        ),
        (
            json!({"dreamer":{"tasks":{"keeper":{"projects":{"kind":"all"}}}}}),
            None,
        ),
        (
            json!({"dreamer":{"tasks":{"keeper":{"projects":{"kind":"listed", "projects":[]}}}}}),
            Some(json!([])),
        ),
    ] {
        assert!(crate::config::convert::convert_0_49(&user).0.is_empty());
        let file_tier =
            crate::config::UserTier::from_file(user.clone(), std::path::Path::new("user.jsonc"));
        assert_eq!(file_tier.value().pointer(path), expected.as_ref());
        let selection = user.pointer(path).cloned();
        let view = review(user).unwrap();
        assert_eq!(view.effective.pointer(path), selection.as_ref());
        let tier = crate::config::UserTier::from_view(&view.effective, &view.sources);
        assert_eq!(tier.value().pointer(path), expected.as_ref());
        let settings = crate::config::test_support::dreamer_settings(Some(tier.value())).unwrap();
        assert_eq!(settings.keeper_runs_for("a-project"), expected.is_none());
    }
}

/// The keeper threshold a user file gives.
fn keeper_threshold(user: Value) -> u64 {
    let tier = crate::config::UserTier::from_file(user, std::path::Path::new("user.jsonc"));
    crate::config::test_support::dreamer_settings(Some(tier.value()))
        .unwrap()
        .apply_min_confidence
}

#[test]
fn keeper_apply_choices_map_to_thresholds() {
    for (choice, expected) in [("propose", 101), ("when_sure", 90)] {
        let user = json!({"dreamer":{"tasks":{"keeper":{"apply":choice}}}});
        assert!(
            crate::config::convert::convert_0_49(&user).0.is_empty(),
            "{choice}"
        );
        review(user.clone()).unwrap_or_else(|refusal| panic!("{choice}: {refusal}"));
        assert_eq!(keeper_threshold(user), expected, "{choice}");
    }
    let apply = &schema_value()["properties"]["dreamer"]["properties"]["tasks"]["properties"]
        ["keeper"]["properties"]["apply"];
    assert_eq!(apply["default"], "when_sure");
    let labels: Vec<_> = apply["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|branch| {
            (
                branch["const"].as_str().unwrap(),
                branch["title"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        labels,
        [
            ("propose", "Propose every change"),
            (
                "when_sure",
                "Apply when very sure (90 or above), propose the rest"
            ),
        ]
    );
    // The older number is no longer offered.
    assert!(schema_value()
        .pointer("/properties/dreamer/properties/tasks/properties/keeper/properties/apply_min_confidence")
        .is_none());
    assert!(review(json!({"dreamer":{"tasks":{"keeper":{"apply":"always"}}}})).is_err());
}

#[test]
fn older_apply_min_confidence_values_keep_their_meaning() {
    for (value, expected, converted) in [
        (json!(0), 0, "when_sure"),
        (json!(75), 75, "when_sure"),
        (json!(90), 90, "when_sure"),
        (json!(95), 95, "propose"),
        (json!(100), 100, "propose"),
        (json!(101), 101, "propose"),
    ] {
        let user = json!({"dreamer":{"tasks":{"keeper":{"apply_min_confidence":value}}}});
        assert_eq!(keeper_threshold(user.clone()), expected, "{value}");
        // The schema no longer declares the number; the converter turns it
        // into the choice that never applies more than the number did.
        assert!(review(user.clone()).is_err(), "{value}");
        let (converted_file, _) = crate::config::convert_tests::convert(&user);
        assert_eq!(
            converted_file,
            json!({"dreamer":{"tasks":{"keeper":{"apply":converted}}}}),
            "{value}"
        );
        review(converted_file).unwrap_or_else(|refusal| panic!("{value}: {refusal}"));
    }
}

#[test]
fn keeper_apply_wins_over_the_older_number() {
    for (choice, old, expected) in [
        ("propose", 0, 101),
        ("when_sure", 101, 90),
        ("when_sure", 75, 90),
    ] {
        let user =
            json!({"dreamer":{"tasks":{"keeper":{"apply":choice, "apply_min_confidence":old}}}});
        assert_eq!(keeper_threshold(user.clone()), expected, "{choice} {old}");
        let (converted, _) = crate::config::convert_tests::convert(&user);
        assert_eq!(
            converted,
            json!({"dreamer":{"tasks":{"keeper":{"apply":choice}}}}),
            "{choice} {old}"
        );
    }
    // An `apply` that is neither choice is ignored with a warning, and the
    // older number still applies.
    let (threshold, logs) = crate::test_log::logged(|| {
        keeper_threshold(
            json!({"dreamer":{"tasks":{"keeper":{"apply":"always", "apply_min_confidence":101}}}}),
        )
    });
    assert_eq!(threshold, 101);
    assert!(logs.lines().any(|line| {
        line.trim_start().starts_with("WARN ")
            && line.contains("ck-mc: dreamer.tasks.keeper.apply is neither \"propose\" nor \"when_sure\"; it is ignored")
    }), "{logs}");
}

#[test]
fn out_of_range_apply_min_confidence_keeps_90_and_warns() {
    for invalid in [
        json!(102),
        json!(1000),
        json!(-1),
        json!(95.5),
        json!("high"),
        Value::Null,
    ] {
        let user = json!({"dreamer":{"tasks":{"keeper":{"apply_min_confidence":invalid}}}});
        assert!(review(user.clone()).is_err(), "{invalid}");
        let (edits, _) = crate::config::convert::convert_0_49(&user);
        assert!(!edits.is_empty(), "{invalid}: the converter keeps it");
        let (settings, logs) = crate::test_log::logged(|| {
            let tier = crate::config::UserTier::from_file(user, std::path::Path::new("user.jsonc"));
            crate::config::test_support::dreamer_settings(Some(tier.value())).unwrap()
        });
        assert_eq!(settings.apply_min_confidence, 90, "{invalid}");
        assert!(logs.lines().any(|line| {
            line.trim_start().starts_with("WARN ") && line.contains(
                "ck-mc: dreamer.tasks.keeper.apply_min_confidence is not a whole number from 0 to 101; the default of 90 applies",
            )
        }), "{invalid}: {logs}");
    }
}

#[test]
fn unreadable_keeper_projects_disable_the_keeper_and_warn() {
    for unreadable in [
        json!("one"),
        json!({"kind":"listed", "projects":["one", 2]}),
        json!({"kind":"all", "projects":[]}),
        json!({"kind":"listed"}),
        Value::Null,
    ] {
        let user = json!({"dreamer":{"tasks":{"keeper":{"projects":unreadable}}}});
        let (settings, logs) = crate::test_log::logged(|| {
            let tier = crate::config::UserTier::from_file(user, std::path::Path::new("user.jsonc"));
            crate::config::test_support::dreamer_settings(Some(tier.value())).unwrap()
        });
        assert!(!settings.keeper_runs_for("one"));
        assert!(!settings.keeper_runs_for("another"));
        assert!(logs.lines().any(|line| {
            line.trim_start().starts_with("WARN ") && line.contains(
                "ck-mc: dreamer.tasks.keeper.projects is not a list of project ids; the keeper runs for no project",
            )
        }), "{unreadable}: {logs}");
    }
}

/// Each ranged field's bounds against the conversion: at the bounds the
/// schema takes the value and the converter keeps it; past them the schema
/// refuses it and the converter removes or corrects it, as today's reader
/// ignores or clamps it.
#[test]
fn ranges_are_the_ranges_the_readers_accept() {
    let mut nodes = Vec::new();
    walk(schema_value(), String::new(), &mut nodes);
    let mut checked = 0;
    for (path, node) in nodes {
        let Some(minimum) = node["minimum"].as_f64() else {
            continue;
        };
        // Union payloads and map entries are covered by the conversion's
        // tests; plain fields are written directly here.
        if path.contains('|') || path.contains('*') {
            continue;
        }
        let integer = node["type"] == "integer";
        let maximum = node["maximum"].as_f64();
        let at = |value: f64| {
            let mut file = "{}".to_owned();
            let number = if integer {
                json!(value as i64)
            } else {
                json!(value)
            };
            let keys = crate::config::edit::keys(&path).unwrap();
            let path: Vec<_> = keys.iter().map(String::as_str).collect();
            subc_jsonc::set_member(&mut file, &path, &number).unwrap();
            serde_json::from_str::<Value>(&file).unwrap()
        };
        let step = if integer { 1.0 } else { 0.001 };
        let mut inside = vec![minimum];
        inside.extend(maximum);
        let mut outside = vec![minimum - step];
        outside.extend(maximum.map(|maximum| maximum + step));
        for value in inside {
            let file = at(value);
            review(file.clone()).unwrap_or_else(|refusal| panic!("{path} = {value}: {refusal}"));
            assert!(
                crate::config::convert::convert_0_49(&file).0.is_empty(),
                "{path} = {value}"
            );
        }
        for value in outside {
            let file = at(value);
            assert!(review(file.clone()).is_err(), "{path} = {value}");
            let (edits, _) = crate::config::convert::convert_0_49(&file);
            assert!(
                !edits.is_empty(),
                "{path} = {value}: the converter keeps it"
            );
        }
        checked += 1;
    }
    assert!(checked >= 13, "{checked}");
}

/// Counts and percents are whole numbers: the schema refuses a fractional
/// value, the converter removes it, and the reader ignores it.
#[test]
fn whole_number_settings_refuse_fractions() {
    for (path, whole, fraction) in [
        ("/execute_threshold_percentage/default", 70.0, 70.5),
        ("/memory/injection_budget_tokens", 4000.0, 4000.5),
        ("/memory/auto_search/min_prompt_chars", 20.0, 20.5),
        ("/memory/git_commit_indexing/since_days", 365.0, 365.5),
        ("/memory/git_commit_indexing/max_commits", 2000.0, 2000.5),
    ] {
        let at = |value: f64| {
            let mut file = "{}".to_owned();
            let keys = crate::config::edit::keys(path).unwrap();
            let keys: Vec<_> = keys.iter().map(String::as_str).collect();
            subc_jsonc::set_member(&mut file, &keys, &json!(value)).unwrap();
            serde_json::from_str::<Value>(&file).unwrap()
        };
        // A per-model map's entries are its single pattern's schema.
        let node = match path.strip_suffix("/default") {
            Some(map) => schema_value()
                .pointer(&map.replace('/', "/properties/"))
                .and_then(|map| map["patternProperties"].as_object())
                .and_then(|patterns| patterns.values().next()),
            None => schema_value().pointer(&path.replace('/', "/properties/")),
        }
        .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(node["type"], "integer", "{path}");
        review(at(whole)).unwrap_or_else(|refusal| panic!("{path} = {whole}: {refusal}"));
        assert!(review(at(fraction)).is_err(), "{path} = {fraction}");
        assert!(
            !crate::config::convert::convert_0_49(&at(fraction))
                .0
                .is_empty(),
            "{path} = {fraction}: the converter keeps it"
        );
    }
    let budget = crate::config::resolve_for_test(
        json!({"memory": {"injection_budget_tokens": 4000.5}}),
        json!({}),
        "anthropic/claude-opus-5-5",
        200_000,
    );
    assert_eq!(budget.memory_budget_tokens, 4_000);
    // The two real fractions stay numbers.
    for path in [
        "/history_budget_percentage",
        "/memory/auto_search/score_threshold",
    ] {
        let node = schema_value()
            .pointer(&path.replace('/', "/properties/"))
            .unwrap();
        assert_eq!(node["type"], "number", "{path}");
    }
}

/// The summary language is a picker: English (the empty string) first and
/// the default, then the common languages, then every other code the
/// summarizer names, and `en` last. Every value the reader acts on stays
/// valid, so existing files keep their meaning.
#[test]
fn summary_language_offers_every_code_the_summarizer_names() {
    let node = &schema_value()["properties"]["language"];
    assert_eq!(node["type"], "string");
    assert_eq!(node["default"], "");
    let branches = node["oneOf"].as_array().unwrap();
    let consts: Vec<&str> = branches
        .iter()
        .map(|branch| branch["const"].as_str().unwrap())
        .collect();
    assert_eq!(consts.first(), Some(&""));
    assert_eq!(branches[0]["title"], "English");
    assert_eq!(consts.last(), Some(&"en"));
    let turkish = branches
        .iter()
        .find(|branch| branch["const"] == "tr")
        .unwrap();
    assert_eq!(turkish["title"], "Turkish (Türkçe)");
    // The picker's codes are exactly the catalog's language_names, and the
    // summarizer's resolve_language_name names each of them.
    let catalog: BTreeSet<&str> = crate::catalog::definition()
        .language_names
        .keys()
        .map(String::as_str)
        .collect();
    let offered: BTreeSet<&str> = consts
        .iter()
        .copied()
        .filter(|code| !code.is_empty())
        .collect();
    assert_eq!(offered, catalog);
    assert_eq!(offered.len() + 1, consts.len(), "a code is listed twice");
    for code in &offered {
        assert!(
            crate::content_language::resolve_language_name(Some(code)).is_some(),
            "{code}"
        );
        review(json!({"language": code})).unwrap_or_else(|refusal| panic!("{code}: {refusal}"));
        assert!(
            crate::config::convert::convert_0_49(&json!({"language": code}))
                .0
                .is_empty(),
            "{code}"
        );
    }
    review(json!({"language": ""})).unwrap();
    for refused in ["TR", " tr", "en-US", "klingon"] {
        assert!(review(json!({"language": refused})).is_err(), "{refused}");
    }
    // The converter rewrites a spelling the reader reads the same way and
    // turns other text into English.
    for (written, converted) in [("TR", "tr"), (" de ", "de"), ("en-US", ""), ("klingon", "")] {
        let (edits, _) = crate::config::convert::convert_0_49(&json!({"language": written}));
        assert_eq!(
            edits,
            [crate::config::edit::Edit::set(
                "/language",
                json!(converted)
            )],
            "{written}"
        );
    }
}

/// The two per-project maintenance settings, exactly as Alfonso Desktop
/// draws them on each project's page, and the values the daemon takes.
#[test]
fn the_per_project_maintenance_settings_are_pinned() {
    let dreamer = &schema_value()["properties"]["dreamer"]["properties"];
    assert_eq!(
        dreamer["maintenance_default"],
        json!({
            "type": "string",
            "default": "all",
            "oneOf": [
                {
                    "const": "all",
                    "title": "Every project with chats",
                    "description": "Maintenance runs for every project that has chats on this computer, except projects switched off on their own page."
                },
                {
                    "const": "listed",
                    "title": "Only projects switched on",
                    "description": "Maintenance runs only for projects switched on on their own page."
                }
            ],
            "title": "Nightly maintenance for projects",
            "description": "Which projects get background maintenance when a project's own setting follows this one.",
            "x-ck-level": "advanced",
            "x-ck-apply": "live",
            "x-ck-layers": ["user"]
        })
    );
    let user = || json!(["user"]);
    assert_eq!(
        dreamer["project_settings"],
        json!({
            "type": "object",
            "unevaluatedProperties": false,
            "additionalProperties": false,
            "patternProperties": {
                (crate::config::convert::PROJECT_KEY_PATTERN): {
                    "type": "object",
                    "unevaluatedProperties": false,
                    "additionalProperties": false,
                    "properties": {
                        "maintenance": {
                            "type": "string",
                            "default": "follow",
                            "oneOf": [
                                {"const": "follow", "title": "Follow the stack setting", "description": "Nightly maintenance for projects decides."},
                                {"const": "on", "title": "On", "description": "Maintenance runs for this project."},
                                {"const": "off", "title": "Off", "description": "Maintenance never runs for this project."}
                            ],
                            "title": "Nightly maintenance",
                            "description": "Whether background maintenance runs for this project.",
                            "x-ck-apply": "live",
                            "x-ck-layers": user()
                        },
                        "branches": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "default": "",
                                "title": "Branch name",
                                "description": "A branch people run besides the default branch.",
                                "x-ck-apply": "live",
                                "x-ck-layers": user()
                            },
                            "default": [],
                            "title": "Other live branches",
                            "description": "Branches people run besides the default branch; nightly tasks read them too.",
                            "x-ck-apply": "live",
                            "x-ck-layers": user()
                        }
                    },
                    "title": "Project settings",
                    "description": "One project's maintenance settings.",
                    "x-ck-apply": "live",
                    "x-ck-layers": user()
                }
            },
            "default": {},
            "title": "Project settings",
            "description": "Each project's maintenance settings, by project id, shown on the project's page.",
            "x-ck-key-kind": "project_ref",
            "x-ck-level": "advanced",
            "x-ck-apply": "live",
            "x-ck-layers": user()
        })
    );
    assert_eq!(
        crate::config::convert::PROJECT_KEY_PATTERN,
        "^pj-[0-9a-f]{16}$"
    );

    let project = "pj-16a17c32f5e0199b";
    for default in ["all", "listed"] {
        for maintenance in ["follow", "on", "off"] {
            let settings = json!({"dreamer": {
                "maintenance_default": default,
                "project_settings": {(project): {"maintenance": maintenance, "branches": ["release/1.x"]}}
            }});
            assert_eq!(
                crate::config::convert::convert_0_49(&settings),
                (vec![], vec![])
            );
            let view =
                review(settings.clone()).unwrap_or_else(|refusal| panic!("{settings}: {refusal}"));
            assert_eq!(view.effective["dreamer"]["maintenance_default"], default);
            assert_eq!(
                view.effective["dreamer"]["project_settings"],
                settings["dreamer"]["project_settings"]
            );
        }
    }
    for refused in [
        json!({"dreamer": {"maintenance_default": "some"}}),
        json!({"dreamer": {"project_settings": {(project): {"maintenance": "yes"}}}}),
        json!({"dreamer": {"project_settings": {(project): {"other": true}}}}),
        json!({"dreamer": {"project_settings": {"pj-16A17C32F5E0199B": {"maintenance": "on"}}}}),
        json!({"dreamer": {"project_settings": {"pj-a": {"maintenance": "on"}}}}),
        json!({"dreamer": {"project_settings": {"magic-context": {"maintenance": "on"}}}}),
    ] {
        assert!(review(refused.clone()).is_err(), "{refused}");
    }
    // Only the user's settings may say which projects get maintenance.
    let context = ValidationContext::new(crate::MODULE_ID, Some(project.into()));
    for layer in [Layer::Workspace, Layer::Project] {
        for overlay in [
            json!({"dreamer": {"maintenance_default": "listed"}}),
            json!({"dreamer": {"project_settings": {(project): {"maintenance": "on"}}}}),
        ] {
            let refusal = schema()
                .review_tuple(
                    &[
                        LayerValue::new(Layer::User, json!({})),
                        LayerValue::new(layer, overlay.clone()),
                    ],
                    &context,
                )
                .expect_err("only the user layer sets it");
            assert_eq!(
                refusal.code,
                subc_config::RefusalCode::LayerForbidden,
                "{layer:?} {overlay}"
            );
        }
    }
}
