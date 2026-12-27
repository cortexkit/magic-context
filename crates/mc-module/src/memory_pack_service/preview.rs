use cortexkit_role_compaction::wire::Refusal;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::memory_profile::{
    installed, list, load, refuse, resolve_project_default, text, ProjectDefault,
};
use crate::{app_read, head_memories};

pub(crate) const PACK_CHANGE_PREVIEW: &str = "memory.pack_change_preview";

/// Count active project-level rows a proposed pack would no longer maintain.
/// A clear uses the project's default rather than caller-supplied manifests.
/// `as_of_ms` is both the expiry cutoff and the time reported in the answer.
pub fn pack_change_preview(
    conn: &Connection,
    request: &Value,
    as_of_ms: u64,
) -> Result<Value, Refusal> {
    let params = app_read::object(request, &["schema", "project_id", "manifests", "clear"])?;
    if params.get("schema").and_then(Value::as_u64) != Some(1) {
        return Err(app_read::invalid("schema"));
    }
    let project = app_read::string(params, "project_id")?;
    if project.strip_prefix("pj-").is_none_or(str::is_empty) {
        return Err(app_read::invalid("project_id"));
    }
    let (unmaintained, default) = match (params.get("manifests"), params.get("clear")) {
        (Some(manifests), None) => {
            let manifests = manifests
                .as_array()
                .filter(|manifests| !manifests.is_empty())
                .ok_or_else(|| app_read::invalid("manifests"))?;
            let body = resolve_manifests(manifests)?;
            (count(conn, project, as_of_ms, Some(&body))?, None)
        }
        (None, Some(clear)) => {
            let domain = clear_domain(clear)?;
            let installed = installed();
            let selection = resolve_project_default(domain, &installed);
            let (body, default) = match &selection {
                ProjectDefault::Chosen {
                    profile,
                    selected_by,
                } => (
                    Some(&profile.body),
                    json!({
                        "state": "chosen",
                        "name": profile.name,
                        "version": profile.version,
                        "selected_by": selected_by,
                    }),
                ),
                ProjectDefault::Unresolved => (None, json!({"state": "unresolved"})),
                ProjectDefault::Conflict(candidates) => {
                    (None, json!({"state": "conflict", "candidates": candidates}))
                }
            };
            (count(conn, project, as_of_ms, body)?, Some(default))
        }
        _ => return Err(app_read::invalid("manifests")),
    };
    let mut answer = json!({
        "schema": 1,
        "op": PACK_CHANGE_PREVIEW,
        "project_id": project,
        "unmaintained": unmaintained,
        "as_of_ms": as_of_ms,
    });
    if let Some(default) = default {
        answer["default"] = default;
    }
    Ok(answer)
}

fn clear_domain(clear: &Value) -> Result<Option<&str>, Refusal> {
    let domain = clear
        .as_object()
        .filter(|clear| clear.len() == 1)
        .and_then(|clear| clear.get("domain"));
    match domain {
        Some(Value::Null) => Ok(None),
        Some(Value::String(domain)) if !domain.is_empty() => Ok(Some(domain)),
        _ => Err(app_read::invalid("clear")),
    }
}

fn count(
    conn: &Connection,
    project: &str,
    as_of_ms: u64,
    body: Option<&Value>,
) -> Result<Value, Refusal> {
    let categories: std::collections::BTreeSet<_> = body
        .into_iter()
        .flat_map(|body| list(body, "categories"))
        .map(|category| text(category, "id"))
        .collect();

    let store_error =
        |_| app_read::error("store_unavailable", "The memory store could not be read.");
    let tx = conn.unchecked_transaction().map_err(store_error)?;
    let mut query = tx
        .prepare(&format!(
            "SELECT category, COUNT(*) FROM memories
         WHERE level = 'project' AND owner_id = ?2 AND {live}
         GROUP BY category ORDER BY category",
            live = head_memories::LIVE,
        ))
        .map_err(store_error)?;
    let cutoff = i64::try_from(as_of_ms).unwrap_or(i64::MAX);
    let rows = query
        .query_map(params![cutoff, project], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(store_error)?;
    let mut memories = 0;
    let mut by_category = Vec::new();
    for row in rows {
        let (id, count) = row.map_err(store_error)?;
        if !categories.contains(id.as_str()) {
            memories += count;
            by_category.push(json!({"id": id, "memories": count}));
        }
    }
    Ok(json!({"memories": memories, "by_category": by_category}))
}

fn unreadable(index: usize, reason: impl Into<String>) -> Refusal {
    Refusal::new(
        "manifest_unreadable",
        "The proposed memory pack could not be read.",
        Some(json!({"index": index, "reason": reason.into()})),
    )
}

fn resolve_manifests(manifests: &[Value]) -> Result<Value, Refusal> {
    let mut indexes = Vec::new();
    let mut index = 0;
    loop {
        let manifest = &manifests[index];
        load::validate_preview_size(manifest)
            .and_then(|manifest_bytes| {
                load::validate_manifest(manifest)?;
                load::validate_members(manifest, None, manifest_bytes)
            })
            .map_err(|err| unreadable(index, err.detail))?;
        if index == 0 {
            match load::Role::of(manifest) {
                Some(load::Role::Agent) => {
                    return Err(unreadable(
                        index,
                        "an agent pack cannot be a project's memory pack",
                    ))
                }
                Some(load::Role::Base) => {
                    return Err(unreadable(
                        index,
                        "a base pack cannot be a project's memory pack",
                    ))
                }
                _ => {}
            }
        }
        indexes.push(index);
        let Some(parent) = manifest["body"]["extends"].as_str() else {
            break;
        };
        if indexes.len() == load::MAX_LAYERS {
            return Err(unreadable(index, load::chain_shape_refusal().detail));
        }
        index = parent_index(manifests, index, parent)?;
    }
    indexes.reverse();
    let chain: Vec<_> = indexes.iter().map(|&index| &manifests[index]).collect();
    let body = load::merge_chain(&chain, |_| Ok(()))
        .map_err(|(layer, err)| unreadable(indexes[layer], err.detail))?;
    load::validate_resolved(&body, text(&manifests[0], "name"), None)
        .map_err(|err| unreadable(0, format!("{}: {}", err.code, err.detail)))?;
    Ok(body)
}

fn parent_index(manifests: &[Value], child: usize, parent: &str) -> Result<usize, Refusal> {
    let range = text(&manifests[child]["requires"]["packages"], parent);
    let mut seen_name = false;
    let mut matched = None;
    for (index, manifest) in manifests
        .iter()
        .enumerate()
        .filter(|(_, m)| m["name"] == parent)
    {
        seen_name = true;
        if load::parent_matches(manifest, range) && matched.replace(index).is_some() {
            let refusal = refuse(
                "profile_chain_invalid",
                format!("more than one sent manifest matches {parent}"),
            );
            return Err(unreadable(
                child,
                format!("{}: {}", refusal.code, refusal.detail),
            ));
        }
    }
    matched.ok_or_else(|| {
        let reason = if seen_name {
            load::version_mismatch(parent, range).detail
        } else {
            format!("extends {parent} was not sent")
        };
        unreadable(child, reason)
    })
}
#[cfg(test)]
#[path = "preview_tests.rs"]
mod tests;
