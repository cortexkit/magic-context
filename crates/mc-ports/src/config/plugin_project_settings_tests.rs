//! What the 0.49 plugin accepts in a project's settings file, compared with
//! `assets/settings-schema.json` by the validator the daemon uses.
//!
//! The daemon leaves out the settings of a project file that the schema doesn't
//! take, and uses the rest. `testdata/plugin-project-settings` has every path the
//! plugin accepts (written by `packages/plugin/scripts/project-settings-paths.ts`)
//! and, in `comparison.json`, what the schema makes of each.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use subc_config::{Layer, LayerValue, Refusal, RefusalRule, Schema, ValidationContext};

use super::settings_catalog as catalog_value;

/// The module takes every value the plugin does, at project level.
const SAME: &str = "same";
/// The schema doesn't have the setting, or the group it is in.
const UNKNOWN: &str = "unknown to the module";
/// The schema has the setting but refuses some value the plugin takes.
const OTHER_SHAPE: &str = "other shape";
/// The module takes the plugin's values, but in the user's file alone.
const USER_ONLY: &str = "user only";

fn folder() -> PathBuf {
    Path::new(env!("MC_MODULE_MANIFEST_DIR")).join("testdata/plugin-project-settings")
}

fn read(name: &str) -> Value {
    let path = folder().join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// A schema for the comparison, made from the catalog with every nightly task.
/// The schema ck-mc declares names only the tasks that the memory packs
/// installed on the computer bring, so it would differ between computers.
fn schema_of(declaration: &Value) -> Schema {
    Schema::new(declaration.clone()).expect("the daemon's rules accept the schema")
}

fn review(schema: &Schema, layer: Layer, document: &Value) -> Result<Value, Refusal> {
    let project = (layer == Layer::Project).then(|| "pj-0123456789abcdef".to_owned());
    schema
        .review_tuple(
            &[LayerValue::new(layer, document.clone())],
            &ValidationContext::new(crate::MODULE_ID, project),
        )
        .map(|tuple| tuple.effective)
}

/// The schema node at `path`, found with the keys an example file uses.
fn module_node<'a>(declaration: &'a Value, path: &str, example: &Value) -> Option<&'a Value> {
    let mut node = declaration;
    let mut value = example;
    for part in path.split('/').skip(1) {
        if part == "[]" {
            node = node.get("items")?;
            value = &value[0];
            continue;
        }
        let key = if part == "*" {
            value.as_object()?.keys().next()?.clone()
        } else {
            part.replace("~1", "/").replace("~0", "~")
        };
        node = subc_config::child_schema(node, &key)?;
        value = &value[key.as_str()];
    }
    Some(node)
}

/// What the module takes at a setting, in the words of the plugin's shapes.
fn module_shape(node: &Value) -> Value {
    let mut shape = Map::new();
    for key in ["type", "enum", "minimum", "maximum", "pattern"] {
        if let Some(value) = node.get(key) {
            shape.insert(key.into(), value.clone());
        }
    }
    if let Some(branches) = node["oneOf"].as_array() {
        let (name, constants): (_, Vec<_>) = if node["type"] == "string" {
            (
                "enum",
                branches.iter().map(|branch| &branch["const"]).collect(),
            )
        } else {
            let kinds = branches
                .iter()
                .map(|branch| &branch["properties"]["kind"]["const"]);
            ("kinds", kinds.collect())
        };
        shape.insert(name.into(), json!(constants));
    }
    if let Some(patterns) = node["patternProperties"].as_object() {
        shape.insert("keys".into(), json!(patterns.keys().next()));
    }
    shape.insert("layers".into(), node["x-ck-layers"].clone());
    Value::Object(shape)
}

/// One accepted path beside the module's schema.
fn compare(schema: &Schema, declaration: &Value, accepted: &Value) -> Value {
    let path = accepted["path"].as_str().expect("a path");
    let examples = accepted["examples"].as_array().expect("examples");
    assert!(!examples.is_empty(), "{path}: no example");
    // The user's file can set all settings but the ones that only an old
    // project file still has. So a value that neither layer takes has another
    // shape, and one that only the user's takes is refused for its layer.
    let mut unknown = false;
    let mut refused = Vec::new();
    for example in examples {
        if review(schema, Layer::Project, example).is_ok() {
            continue;
        }
        if let Err(refusal) = review(schema, Layer::User, example) {
            unknown |= matches!(refusal.rule.as_deref(), Some(RefusalRule::Undeclared));
            refused.push(example.clone());
        }
    }
    let verdict = if unknown {
        UNKNOWN
    } else if !refused.is_empty() {
        OTHER_SHAPE
    } else if examples
        .iter()
        .all(|example| review(schema, Layer::Project, example).is_ok())
    {
        SAME
    } else {
        USER_ONLY
    };
    let mut entry = json!({
        "path": path,
        "comparison": verdict,
        "plugin": accepted["shapes"],
        "module": module_node(declaration, path, &examples[0]).map(module_shape),
    });
    if verdict == OTHER_SHAPE {
        entry["refused"] = json!(refused);
    }
    entry
}

fn comparison(declaration: &Value, accepted: &Value) -> Vec<Value> {
    let schema = schema_of(declaration);
    accepted
        .as_array()
        .expect("a list of paths")
        .iter()
        .map(|accepted| compare(&schema, declaration, accepted))
        .collect()
}

fn by_path(entries: &[Value]) -> BTreeMap<&str, &Value> {
    entries
        .iter()
        .map(|entry| (entry["path"].as_str().expect("a path"), entry))
        .collect()
}

/// Every path whose entry differs between two comparisons.
fn differences(expected: &[Value], found: &[Value]) -> Vec<String> {
    let (expected, found) = (by_path(expected), by_path(found));
    let mut paths: Vec<_> = expected.keys().chain(found.keys()).collect();
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter(|path| expected.get(*path) != found.get(*path))
        .map(|path| (*path).to_owned())
        .collect()
}

fn checked_in() -> Vec<Value> {
    read("comparison.json").as_array().unwrap().clone()
}

#[test]
fn the_comparison_of_plugin_and_module_settings_is_current() {
    let found = comparison(catalog_value(), &read("paths.json"));
    // To renew the file: run this test with MC_PROJECT_SETTINGS_OUT=<path>,
    // then copy that file over comparison.json. A changed verdict is a change
    // in which project files the daemon refuses, so read the difference.
    if let Some(out) = std::env::var_os("MC_PROJECT_SETTINGS_OUT") {
        let lines: Vec<_> = found.iter().map(|entry| format!("  {entry}")).collect();
        std::fs::write(out, format!("[\n{}\n]\n", lines.join(",\n"))).unwrap();
    }
    let changed = differences(&checked_in(), &found);
    assert!(
        changed.is_empty(),
        "comparison.json is stale (see this test for how to renew it): {changed:#?}"
    );
}

#[test]
fn the_comparison_has_each_verdict_where_it_belongs() {
    let entries = checked_in();
    let entries = by_path(&entries);
    for (path, verdict) in [
        ("/memory/enabled", SAME),
        ("/memory/auto_search/score_threshold", SAME),
        ("/prompt_surface/models/*", SAME),
        ("/transform_mode", UNKNOWN),
        ("/cache_ttl", UNKNOWN),
        ("/historian/opencode/model", UNKNOWN),
        ("/memory/retrieval_count_promotion_threshold", UNKNOWN),
        ("/rerank/module", UNKNOWN),
        ("/rerank/provider", OTHER_SHAPE),
        ("/protected_tokens", OTHER_SHAPE),
        ("/execute_threshold_percentage", OTHER_SHAPE),
        ("/keep_reasoning_tokens", OTHER_SHAPE),
        ("/embedding/api_key", OTHER_SHAPE),
        ("/language", USER_ONLY),
        ("/embedding/endpoint", USER_ONLY),
        ("/dreamer/tasks/curate/schedule", USER_ONLY),
    ] {
        assert_eq!(entries[path]["comparison"], verdict, "{path}");
    }
    // Only plain numbers are refused. The example with a map from model names
    // to numbers (here empty) is accepted, so it isn't in this list.
    assert_eq!(
        entries["/keep_reasoning_tokens"]["refused"],
        json!([{"keep_reasoning_tokens": 0}, {"keep_reasoning_tokens": 1_000_000}])
    );
    // A project that switched reranking off keeps that. It can't choose a
    // service, and never could.
    assert_eq!(
        entries["/rerank/provider"]["refused"],
        json!([{"rerank": {"provider": "synapse"}}, {"rerank": {"provider": "remote"}}])
    );
}

#[test]
fn a_change_of_either_side_changes_the_comparison() {
    let accepted = read("paths.json");
    let mut narrower = catalog_value().clone();
    narrower["properties"]["memory"]["properties"]["enabled"]["x-ck-layers"] = json!(["user"]);
    assert_eq!(
        differences(&checked_in(), &comparison(&narrower, &accepted)),
        ["/memory/enabled"]
    );

    let mut newer = accepted;
    newer.as_array_mut().unwrap().push(json!({
        "path": "/memory/new_setting",
        "shapes": [{"type": "boolean"}],
        "examples": [{"memory": {"new_setting": true}}],
    }));
    assert_eq!(
        differences(&checked_in(), &comparison(catalog_value(), &newer)),
        ["/memory/new_setting"]
    );
}

/// `value` without every setting the module doesn't take as the plugin wrote it.
fn shared_part(value: &Value, path: &str, entries: &BTreeMap<&str, &Value>) -> Option<Value> {
    if !path.is_empty() && entries[path]["comparison"] != SAME {
        return None;
    }
    let Some(members) = value.as_object() else {
        return Some(value.clone());
    };
    let kept = members.iter().filter_map(|(key, member)| {
        let named = super::edit::child(path, key);
        let at = if entries.contains_key(named.as_str()) {
            named
        } else {
            format!("{path}/*")
        };
        shared_part(member, &at, entries).map(|member| (key.clone(), member))
    });
    Some(Value::Object(kept.collect()))
}

#[test]
fn a_plugin_file_without_the_settings_that_differ_applies() {
    let entries = checked_in();
    let entries = by_path(&entries);
    let schema = schema_of(catalog_value());
    for name in ["current-1.json", "current-2.json"] {
        let file = read(name);
        let shared = shared_part(&file, "", &entries).unwrap();
        let effective = review(&schema, Layer::Project, &shared)
            .unwrap_or_else(|refusal| panic!("{name}: {refusal:?} in {shared}"));
        for pointer in [
            "/memory/enabled",
            "/memory/auto_search/enabled",
            "/mural/enabled",
            "/history_budget_percentage",
            "/protected_tools/read",
            "/prompt_surface/models/openai~1gpt-5",
        ] {
            let written = file.pointer(pointer).expect(pointer);
            assert_eq!(shared.pointer(pointer), Some(written), "{name}: {pointer}");
            assert_eq!(
                effective.pointer(pointer),
                Some(written),
                "{name}: {pointer}"
            );
        }
    }
}
