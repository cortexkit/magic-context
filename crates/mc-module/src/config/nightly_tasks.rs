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
