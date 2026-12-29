//! Beside an old plugin, unapproved settings can only stop work or exposure.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::{json, Value};

use super::{convert, edit, jsonc, nightly_tasks, settings_catalog, UserTier};

const FALSE_SETTINGS: &[&str] = &[
    "/dreamer/enabled",
    "/memory/enabled",
    "/memory/auto_promote",
    "/memory/auto_search/enabled",
    "/memory/git_commit_indexing/enabled",
    "/mural/enabled",
    "/project_docs/enabled",
    "/caveman_text_compression/enabled",
    "/commit_cluster_trigger/enabled",
    "/rerank/enabled",
];

#[derive(Default)]
pub(super) struct Files(Mutex<HashMap<(PathBuf, bool), Cached>>);

#[derive(Default)]
struct Cached {
    initialized: bool,
    modified: Option<SystemTime>,
    value: Option<Value>,
    warned: bool,
}

impl Files {
    pub(super) fn read(
        &self,
        path: &Path,
        project: bool,
        installed: Option<&BTreeSet<String>>,
    ) -> Option<Value> {
        let installed = installed?;
        let mut files = self.0.lock().expect("plugin opt-out cache");
        let entry = files.entry((path.to_owned(), project)).or_default();
        let modified = fs::metadata(path).and_then(|meta| meta.modified()).ok();
        if !entry.initialized || entry.modified != modified {
            let result = match fs::read_to_string(path) {
                Ok(text) => {
                    entry.initialized = true;
                    entry.modified = modified;
                    opt_outs(&text, project, installed, path)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    entry.initialized = true;
                    entry.modified = modified;
                    Ok(None)
                }
                // Retry a failed read even if the file did not change; the
                // cause could be temporary. Never include the file text in a log.
                Err(_) => Err(()),
            };
            match result {
                Ok(value) => entry.value = value,
                Err(()) if !entry.warned => {
                    entry.warned = true;
                    tracing::warn!(
                        target: "mc_module::config::managed", path = %path.display(),
                        "ck-mc: could not read opt-outs from the Magic Context plugin's settings file"
                    );
                }
                Err(()) => {}
            }
        }
        entry.value.clone()
    }
}

fn opt_outs(
    text: &str,
    project: bool,
    installed: &BTreeSet<String>,
    path: &Path,
) -> Result<Option<Value>, ()> {
    let parsed = jsonc::parse(text);
    if parsed.issue.is_some() || !parsed.value.is_object() {
        return Err(());
    }
    let (edits, _) = convert::convert_with_tasks(&parsed.value, installed);
    let text = edit::apply(text, &edits).map_err(|_| ())?;
    let converted = jsonc::parse(&text);
    if converted.issue.is_some() {
        return Err(());
    }
    for task in nightly_tasks::unused(&parsed.value, installed) {
        nightly_tasks::log_unused(path, task);
    }

    let mut result = json!({});
    for path in FALSE_SETTINGS {
        if converted.value.pointer(path).and_then(Value::as_bool) == Some(false) {
            keep(&mut result, path, Value::Bool(false), project);
        }
    }
    if parsed
        .value
        .pointer("/embedding/provider")
        .and_then(Value::as_str)
        == Some("off")
    {
        keep(&mut result, "/embedding/provider", json!("off"), project);
    }
    for (task, value) in converted.value["dreamer"]["tasks"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if value["schedule"]
            .as_str()
            .is_some_and(|s| s.trim().is_empty())
        {
            let path = edit::child(&edit::child("/dreamer/tasks", task), "schedule");
            keep(&mut result, &path, json!(""), project);
        }
    }
    Ok((result != json!({})).then(|| UserTier::from_managed(result).into_value()))
}

fn keep(result: &mut Value, path: &str, value: Value, project: bool) {
    let keys = edit::keys(path).expect("setting pointer");
    let mut schema = settings_catalog();
    let mut layers = &schema["x-ck-layers"];
    for key in &keys {
        let Some(node) = schema["properties"].get(key) else {
            return;
        };
        schema = node;
        if let Some(own_layers) = schema.get("x-ck-layers") {
            layers = own_layers;
        }
    }
    if project
        && !layers
            .as_array()
            .is_some_and(|layers| layers.iter().any(|l| l == "project"))
    {
        return;
    }
    let mut node = result;
    for key in &keys[..keys.len() - 1] {
        let map = node.as_object_mut().expect("opt-out parent is an object");
        node = map.entry(key).or_insert_with(|| json!({}));
    }
    node[keys.last().expect("setting pointer has a leaf")] = value;
}

/// Keep every approved sibling of an opt-out, including non-off settings.
pub(super) fn overlay(base: &mut Value, opt_outs: Value) {
    match (base, opt_outs) {
        (Value::Object(base), Value::Object(opt_outs)) => {
            for (key, value) in opt_outs {
                overlay(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, opt_out) => *base = opt_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unapproved_file_supplies_only_the_explicit_off_allow_list() {
        let input = r#"{
            "dreamer":{"disable":true,"inject_docs":false,"tasks":{"curate":{"schedule":""}}},
            "memory":{"enabled":false,"auto_promote":false,"auto_search":{"enabled":false},
                "git_commit_indexing":{"enabled":false},"injection_budget_tokens":19000},
            "mural":{"enabled":false},"caveman_text_compression":{"enabled":false},
            "commit_cluster_trigger":{"enabled":false},"rerank":{"enabled":false},
            "embedding":{"provider":"off","endpoint":"https://unapproved.invalid","api_key":"unapproved-credential"},
            "keep_subagents":true
        }"#;
        let installed = crate::memory_profile::bundled_task_kinds();
        let actual = opt_outs(input, false, &installed, Path::new("settings.jsonc"))
            .unwrap()
            .unwrap();
        assert_eq!(
            actual,
            json!({
                "dreamer":{"disable":true,"tasks":{"curate":{"schedule":""}}},
                "project_docs":{"enabled":false},
                "memory":{"enabled":false,"auto_promote":false,"auto_search":{"enabled":false},
                    "git_commit_indexing":{"enabled":false}},
                "mural":{"enabled":false},"caveman_text_compression":{"enabled":false},
                "commit_cluster_trigger":{"enabled":false},"rerank":{"provider":"off"},
                "embedding":{"provider":"off"}
            })
        );
    }

    /// A repository may leave something out of its own project. The person's
    /// nightly work and search provider are not its to switch off.
    #[test]
    fn a_projects_file_switches_off_only_what_a_project_may_set() {
        let input = r#"{
            "dreamer":{"disable":true,"inject_docs":false,"tasks":{"curate":{"schedule":""}}},
            "memory":{"enabled":false},"mural":{"enabled":false},
            "rerank":{"provider":"off"},"embedding":{"provider":"off"}
        }"#;
        let installed = crate::memory_profile::bundled_task_kinds();
        let actual = opt_outs(input, true, &installed, Path::new("settings.jsonc")).unwrap();
        assert_eq!(
            actual,
            Some(json!({
                "project_docs":{"enabled":false},"memory":{"enabled":false},
                "mural":{"enabled":false},"rerank":{"provider":"off"}
            }))
        );
    }

    /// While somebody is typing, the file is broken for a moment. That must not
    /// switch everything on again, so it's an error and not "nothing is off".
    #[test]
    fn a_file_that_is_no_settings_object_is_an_error() {
        let installed = crate::memory_profile::bundled_task_kinds();
        for text in [
            "[]",
            "false",
            "",
            r#"{"memory":{"enabled":false},"mural":{"#,
        ] {
            assert!(
                opt_outs(text, false, &installed, Path::new("settings.jsonc")).is_err(),
                "{text}"
            );
        }
    }
}
