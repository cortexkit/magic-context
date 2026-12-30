use mc_share::{Content, Version};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::{
    context_migrations::replica_schema::MEMORIES,
    memory_levels::{is_agent_staging_key, is_reserved_project_key},
    replica_writer::snapshot::{self, LINK_COLUMNS},
};

/// A fleet's project policy, read from the same SQLite view as the version.
pub type ProjectEligibility = dyn Fn(&Connection, &str) -> rusqlite::Result<bool> + Send + Sync;

/// The common placement and size decision for a body, whether being frozen,
/// reconsidered, or offered to the hub. An absent policy or a failed lookup
/// does not authorize a project export.
pub fn may_leave(conn: &Connection, version: &Version, fleet: Option<&ProjectEligibility>) -> bool {
    may_export(conn, version, fleet, false)
}

/// A recognized project address and whether it also needs fleet admission.
/// A project mark can hold observations on this computer, but observations
/// do not need fleet admission. Keep recognizable addresses even when this
/// build cannot display their bodies.
pub fn placed_project(version: &Version) -> Option<(&str, bool)> {
    let Content::Body { fields } = version.content() else {
        return None;
    };
    let text = |key| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    match (text("row_kind"), text("level")) {
        (Some("observation"), _) => text("project_id").map(|id| (id, false)),
        (Some("primer"), _) => text("project_path").map(|id| (id, true)),
        (_, Some("project")) => text("owner_id").map(|id| (id, true)),
        (Some("memory"), Some("agent" | "workspace" | "global")) => None,
        _ => text("project_path")
            .map(|id| (id, true))
            .or_else(|| text("project_id").map(|id| (id, false))),
    }
}

pub(crate) fn may_export(
    conn: &Connection,
    version: &Version,
    fleet: Option<&ProjectEligibility>,
    received: bool,
) -> bool {
    let allowed = export_audience(conn, version, fleet, received);
    mc_share::may_leave(version, allowed, allowed).unwrap_or(false)
}

/// Determine the audience separately so conversion can distinguish a body
/// that is too large from one that must stay on this computer.
pub(crate) fn export_audience(
    conn: &Connection,
    version: &Version,
    fleet: Option<&ProjectEligibility>,
    received: bool,
) -> bool {
    let Content::Body { fields } = version.content() else {
        return true;
    };
    let text = |key| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    if placed_project(version).is_some_and(|(id, _)| super::project_held(conn, id).unwrap_or(true))
    {
        return false;
    }
    let project = |key| {
        text(key)
            .filter(|id| !is_reserved_project_key(id))
            .zip(fleet)
            .is_some_and(|(id, eligible)| eligible(conn, id).unwrap_or(false))
    };
    match text("row_kind") {
        Some("observation") => true,
        Some("primer") => project("project_path"),
        Some("memory") => match text("level") {
            Some("global") => true,
            Some("workspace") => text("owner_id").is_some(),
            Some("agent") => text("owner_id").is_some_and(|id| !is_agent_staging_key(id)),
            Some("project") => project("owner_id"),
            _ => received && (!fields.contains_key("project_path") || project("project_path")),
        },
        // This exact version came from the same hub, encrypted for this
        // person's computers. Giving it back may save the last copy without
        // disclosing it to anyone new. Still honor a recognizable project.
        _ if received && text("level") == Some("project") => project("owner_id"),
        _ if received && fields.contains_key("project_path") => project("project_path"),
        _ => received,
    }
}

/// Rebuild the row's own body without assigning identities or queuing side
/// effects. `previous` supplies fields that do not have a column here.
/// A scoped removal replaces the preceding version, so an unlisted computer
/// cannot recover unknown members of that body, but retains all known fields.
pub fn build_body(
    conn: &Connection,
    kind: &str,
    id: i64,
    previous: Option<&Version>,
) -> rusqlite::Result<Option<Map<String, Value>>> {
    let Some(mut fields) = snapshot::read_with_links(conn, kind, id, true, |local| {
        conn.prepare_cached("SELECT global_id FROM memories WHERE id = ?1")?
            .query_row([local], |row| row.get::<_, Option<String>>(0))
            .optional()
            .map(Option::flatten)
    })?
    else {
        return Ok(None);
    };
    fields.insert("row_kind".into(), json!(kind));
    if kind == MEMORIES.kind {
        if fields.get("status").and_then(Value::as_str) == Some("archived") {
            let prior = previous.and_then(|v| match v.content() {
                Content::Body { fields }
                    if fields.get("status").and_then(Value::as_str) == Some("archived") =>
                {
                    fields
                        .get(snapshot::STATUS_BEFORE_ARCHIVE)
                        .and_then(Value::as_str)
                }
                _ => None,
            });
            let status = match prior {
                Some(prior) => prior,
                None => crate::memory_writes::person::restored_status(conn, id)?,
            };
            fields.insert(snapshot::STATUS_BEFORE_ARCHIVE.into(), json!(status));
        }
        let person_edited: bool = conn
            .prepare_cached(&format!(
                "SELECT {} FROM memories m WHERE m.id = ?1",
                crate::keeper_protect::PERSON_EDIT
            ))?
            .query_row([id], |r| r.get(0))?;
        if person_edited {
            fields.insert(snapshot::PERSON_EDITED.into(), json!(true));
        }
        if fields["metadata_json"]
            .as_object()
            .is_some_and(Map::is_empty)
            && !matches!(previous.map(Version::content), Some(Content::Body { fields }) if fields.get("metadata_json").and_then(Value::as_object).is_some_and(Map::is_empty))
        {
            fields.insert("metadata_json".into(), Value::Null);
        }
        add_waiting_links(conn, id, &mut fields)?;
        for key in ["merged_from", "supersedes", "conflicts"] {
            if let Some(Value::Array(links)) = fields.get_mut(key) {
                links.sort_by(|a, b| link_key(key, a).cmp(&link_key(key, b)));
                links.dedup_by(|a, b| link_key(key, a) == link_key(key, b));
            }
        }
    }
    if let Some(Content::Body { fields: old }) = previous.map(Version::content) {
        for (key, value) in old {
            if key == snapshot::STATUS_BEFORE_ARCHIVE && fields["status"] != "archived" {
                continue;
            }
            fields.entry(key.clone()).or_insert_with(|| value.clone());
        }
        for key in ["files", "supersedes", "conflicts"] {
            let Some(before) = old.get(key).and_then(Value::as_array) else {
                continue;
            };
            if let Some(Value::Array(items)) = fields.get_mut(key) {
                for item in items {
                    let Some(old) = before
                        .iter()
                        .find(|old| link_key(key, old) == link_key(key, item))
                        .and_then(Value::as_object)
                    else {
                        continue;
                    };
                    if let Some(item) = item.as_object_mut() {
                        for (key, value) in old {
                            item.entry(key.clone()).or_insert_with(|| value.clone());
                        }
                    }
                }
            }
        }
    }
    Ok(Some(fields))
}

fn link_key<'a>(field: &str, value: &'a Value) -> Option<&'a str> {
    match field {
        "files" => value["file_path"].as_str(),
        "supersedes" => value["source"].as_str(),
        "conflicts" => value["other"].as_str(),
        _ => value.as_str(),
    }
}

fn add_waiting_links(
    conn: &Connection,
    id: i64,
    body: &mut Map<String, Value>,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached("SELECT field, target_global_id, detail
        FROM replica_pending_links WHERE kind = 'memory' AND local_id = ?1 ORDER BY field, target_global_id")?;
    let waiting = statement.query_map([id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in waiting {
        let (field, target, detail) = row?;
        if LINK_COLUMNS.contains(&field.as_str()) {
            if body[&field].is_null() {
                body.insert(field, json!(target));
            }
            continue;
        }
        let value = match field.as_str() {
            "merged_from" => json!(target),
            "supersedes" => json!({"source": target, "decision_key": detail.unwrap_or_default()}),
            "conflicts" => json!({"other": target, "decision_key": detail.unwrap_or_default()}),
            _ => continue,
        };
        let slot = body.entry(field).or_insert(Value::Null);
        match slot {
            Value::Array(values) => values.push(value),
            _ => *slot = Value::Array(vec![value]),
        }
    }
    Ok(())
}
