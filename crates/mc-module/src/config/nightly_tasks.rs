use serde_json::Value;

/// The task names accepted under `dreamer.tasks` in both settings sources.
/// The schema ck-mc declares names only the kinds the installed memory packs
/// declare ([`super::review::settings_schema`]); every name here, and any
/// other name that fits [`TASK_PATTERN`], is still valid there.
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

/// The pattern under `dreamer.tasks` in the settings schema for a task no
/// installed memory pack declares. Every task kind is lowercase letters and
/// digits joined by hyphens. The schema file states it; tests hold the two
/// equal.
#[cfg(test)]
pub(super) const TASK_PATTERN: &str = "^[a-z0-9][a-z0-9-]*$";

/// Whether `kind` fits [`TASK_PATTERN`].
#[cfg(any(test, feature = "managed-settings"))]
pub(super) fn fits_task_pattern(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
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
