#[cfg(feature = "managed-settings")]
use std::collections::BTreeSet;

use serde_json::Value;

/// The task names accepted under `dreamer.tasks` in both settings sources.
/// The schema ck-mc declares names only the kinds the installed memory packs
/// declare ([`super::review::settings_schema`]), and the startup conversion
/// removes any other kind's settings from the user file.
pub(super) const TASK_KINDS: [&str; 13] = [
    "classify-memories",
    "compress-cues",
    "curate",
    "curate-workspace",
    "keeper",
    "lift-workspace",
    "maintain-docs",
    "map-memories",
    "reflect-events",
    "refresh-primers",
    "review-user-memories",
    "verify",
    "verify-broad",
];

pub(super) fn note(kind: &str) -> String {
    format!("unknown nightly task setting dreamer.tasks.{kind}; ignored")
}

/// Report only recognized kinds, and only when the installed inventory is
/// known; an absent inventory is not evidence that a task will never run.
#[cfg(feature = "managed-settings")]
pub(super) fn unused<'a>(
    value: &'a Value,
    installed: &'a BTreeSet<String>,
) -> impl Iterator<Item = &'static str> + 'a {
    TASK_KINDS
        .into_iter()
        .filter(|kind| value["dreamer"]["tasks"].get(*kind).is_some() && !installed.contains(*kind))
}

#[cfg(feature = "managed-settings")]
pub(super) fn log_unused(path: &std::path::Path, task: &str) {
    tracing::warn!(
        target: "mc_module::config::managed", path = %path.display(), %task,
        "ck-mc: the settings name a nightly task that no installed memory pack runs"
    );
}

pub(super) fn notes(value: &Value) -> impl Iterator<Item = String> + '_ {
    value
        .pointer("/dreamer/tasks")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|tasks| tasks.keys())
        .filter(|kind| !TASK_KINDS.contains(&kind.as_str()))
        .map(|kind| note(kind))
}

pub(super) fn remove_unknown(value: &mut Value, mut ignored: impl FnMut(&str)) {
    if let Some(tasks) = value
        .pointer_mut("/dreamer/tasks")
        .and_then(Value::as_object_mut)
    {
        tasks.retain(|kind, _| {
            if TASK_KINDS.contains(&kind.as_str()) {
                true
            } else {
                ignored(kind);
                false
            }
        });
    }
}
