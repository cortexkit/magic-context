use mc_share::{Content, Version};
use serde_json::{Map, Value};

fn integer(value: &Value) -> bool {
    value.as_i64().is_some()
}

fn switch(value: &Value) -> bool {
    value.is_boolean() || matches!(value.as_i64(), Some(0 | 1))
}

fn required(fields: &Map<String, Value>, keys: &[&str], check: fn(&Value) -> bool) -> bool {
    keys.iter().all(|key| fields.get(*key).is_some_and(check))
}

fn optional(
    fields: &Map<String, Value>,
    keys: &[&str],
    check: fn(&Value) -> bool,
    nullable: bool,
) -> bool {
    keys.iter().all(|key| {
        fields
            .get(*key)
            .is_none_or(|value| (nullable && value.is_null()) || check(value))
    })
}

fn choice(fields: &Map<String, Value>, key: &str, allowed: &[&str], nullable: bool) -> bool {
    fields.get(key).is_none_or(|value| {
        (nullable && value.is_null()) || value.as_str().is_some_and(|text| allowed.contains(&text))
    })
}

fn items(
    fields: &Map<String, Value>,
    key: &str,
    check: fn(&Value) -> bool,
    nullable: bool,
) -> bool {
    fields.get(key).is_none_or(|value| {
        (nullable && value.is_null())
            || value
                .as_array()
                .is_some_and(|entries| entries.iter().all(check))
    })
}

fn mapped_file(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        required(fields, &["file_path"], Value::is_string)
            && optional(fields, &["verified_at", "mapped_at"], integer, false)
            && optional(fields, &["mapping_origin"], Value::is_string, false)
    })
}

fn child_link(value: &Value, target: &str) -> bool {
    value.as_object().is_some_and(|fields| {
        required(fields, &[target], Value::is_string)
            && optional(fields, &["decision_key"], Value::is_string, false)
    })
}

pub(super) fn reason(version: &Version) -> Option<&'static str> {
    let Content::Body { fields } = version.content() else {
        return None;
    };
    let valid = match fields.get("row_kind").and_then(Value::as_str) {
        Some("memory") => {
            if !choice(
                fields,
                "level",
                &["global", "workspace", "project", "agent"],
                false,
            ) {
                return Some("unsupported memory level");
            }
            if !choice(fields, "authority", &["learned", "policy"], false)
                || !choice(fields, "epistemic", &["confirmed", "claimed"], true)
                || !choice(fields, "status", &["active", "permanent", "archived"], true)
            {
                return Some("unsupported memory state");
            }
            required(
                fields,
                &[
                    "level",
                    "owner_id",
                    "category",
                    "origin_category",
                    "content",
                    "normalized_hash",
                ],
                Value::is_string,
            ) && required(fields, &["first_seen_at", "created_at"], integer)
                && optional(fields, &["scope"], Value::is_string, false)
                && optional(fields, &["shareable", "sensitive"], switch, false)
                && optional(fields, &["safety_critical"], switch, true)
                && optional(fields, &["mural_cue_rejection_count"], integer, false)
                && optional(
                    fields,
                    &[
                        "expires_at",
                        "importance",
                        "overrides_revision",
                        "verified_at",
                        "classified_at",
                        "mural_cue_at",
                    ],
                    integer,
                    true,
                )
                && optional(
                    fields,
                    &[
                        "origin_profile",
                        "origin_profile_version",
                        "origin_profile_digest",
                        "source_project_id",
                        "source_type",
                        "source_agent_id",
                        "applies_to_json",
                        "decay_class",
                        "verification_status",
                        "mural_cue",
                        "mural_cue_hash",
                        "verify_result",
                        "verify_files_json",
                        "verify_commit",
                        "source_branch",
                        "source_commit",
                        "overrides_memory_id",
                        "superseded_by_memory_id",
                    ],
                    Value::is_string,
                    true,
                )
                && optional(
                    fields,
                    &["metadata_json"],
                    |value| value.is_object() || value.is_string(),
                    true,
                )
                && optional(fields, &["person_edited"], Value::is_boolean, false)
                && choice(
                    fields,
                    "status_before_archive",
                    &["active", "permanent"],
                    false,
                )
                && items(fields, "merged_from", Value::is_string, true)
                && items(fields, "files", mapped_file, false)
                && items(fields, "supersedes", |v| child_link(v, "source"), false)
                && items(fields, "conflicts", |v| child_link(v, "other"), false)
        }
        Some("observation") => {
            required(fields, &["content"], Value::is_string)
                && required(fields, &["created_at"], integer)
                && optional(
                    fields,
                    &[
                        "proposed_category",
                        "origin_profile",
                        "origin_profile_version",
                        "origin_profile_digest",
                        "agent_id",
                        "project_id",
                        "workspace_id",
                    ],
                    Value::is_string,
                    true,
                )
                && optional(fields, &["consumed_at"], integer, true)
        }
        Some("primer") => {
            required(
                fields,
                &["project_path", "question", "answer"],
                Value::is_string,
            ) && required(fields, &["created_at"], integer)
                && choice(fields, "status", &["active", "archived"], false)
                && optional(fields, &["total_support"], integer, false)
                && optional(
                    fields,
                    &["last_observed_at", "answer_refreshed_at"],
                    integer,
                    true,
                )
        }
        _ => return Some("unknown row kind"),
    };
    (!valid).then_some("missing or malformed body member")
}
