//! Restore an agent- or dreamer-archived project memory through `ctx_memory`.

use super::{
    decision_key, history_json, history_snapshot, immediate, now_ms, person, record_history,
    record_receipt, History,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const UNKNOWN_ARCHIVER: &str = "no record of who archived it";

/// Find the transition into the archived revision that is still in the store.
/// Find the history row before reading the journal: a missing decision for
/// the matching transition must not let an earlier row authorize the restore.
fn archive_decision(
    conn: &Connection,
    id: i64,
    revision: i64,
) -> rusqlite::Result<Option<(String, &'static str)>> {
    let mut statement = conn.prepare_cached(
        "SELECT decision_key, before_json, after_json FROM memory_history
          WHERE memory_id = ?1 ORDER BY applied_at DESC, id DESC",
    )?;
    let mut rows = statement.query([id])?;
    while let Some(row) = rows.next()? {
        let snapshot = |index: usize| -> rusqlite::Result<Value> {
            let json: Option<String> = row.get(index)?;
            Ok(json
                .and_then(|json| serde_json::from_str::<Value>(&json).ok())
                .unwrap_or(Value::Null))
        };
        let after = snapshot(2)?;
        if after["snapshot"]["status"] != "archived"
            || after["snapshot"]["revision"].as_i64() != Some(revision)
        {
            continue;
        }
        let before = snapshot(1)?;
        let status = match before["snapshot"]["status"].as_str() {
            Some("active") => "active",
            Some("permanent") => "permanent",
            _ => continue,
        };
        let decision: Option<String> = conn
            .query_row(
                "SELECT after_json FROM memory_journal WHERE decision_key = ?1",
                [row.get::<_, String>(0)?],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        return Ok(decision
            .and_then(|json| serde_json::from_str::<Value>(&json).ok())
            .and_then(|value| Some((value["writer"].as_str()?.to_owned(), status))));
    }
    Ok(None)
}

pub(crate) fn restore(
    conn: &mut Connection,
    project: &str,
    id: i64,
    archived_revision: Option<i64>,
    reader: &crate::memory_profile::visibility::Reader,
) -> Result<(), String> {
    let store = |error: rusqlite::Error| error.to_string();
    let refuse = |reason: &str| format!("Error: Cannot restore memory [ID: {id}]: {reason}.");
    let tx = immediate(conn).map_err(store)?;
    let memory = super::get_agent_memory(&tx, id, reader)
        .map_err(store)?
        .filter(|memory| memory.is_project_owned_by(project))
        .ok_or_else(|| format!("Error: Memory with ID {id} was not found."))?;
    if archived_revision.is_some_and(|revision| revision != memory.revision) {
        return Err(refuse("the archived revision differs"));
    }
    if memory.status != "archived" {
        return Err(refuse("the memory is not archived"));
    }
    let (writer, status) = archive_decision(&tx, id, memory.revision)
        .map_err(store)?
        .ok_or_else(|| refuse(UNKNOWN_ARCHIVER))?;
    if writer == person::WRITER {
        return Err(refuse("a person archived this memory"));
    }
    if writer != "ctx_memory" && !writer.starts_with("dreamer:") {
        return Err(refuse(UNKNOWN_ARCHIVER));
    }
    let owner = person::OwnerRef {
        level: memory.level,
        owner_id: memory.owner_id,
    };
    let duplicate = person::live_duplicate(
        &tx,
        &owner,
        &memory.category_id,
        &memory.normalized_hash,
        id,
    )
    .map_err(store)?;
    if let Some(duplicate) = duplicate {
        if super::get_agent_memory(&tx, duplicate, reader)
            .map_err(store)?
            .is_none()
        {
            return Err(refuse("this text is already stored"));
        }
        if super::has_ended(&tx, duplicate).map_err(store)? {
            return Err(refuse(&format!(
                "the same text is stored as ID {duplicate}, which has ended and is not shown; save the text with action 'write' to show it again"
            )));
        }
        return Err(refuse(&format!("the same text is live as ID {duplicate}")));
    }

    let snapshot = || {
        history_snapshot(&tx, id)
            .map_err(store)?
            .ok_or_else(|| refuse("the memory cannot be recorded in undo history"))
    };
    let before = snapshot()?;
    let now = now_ms();
    tx.execute(
        "UPDATE memories SET status = ?2, superseded_by_memory_id = NULL,
                             updated_at = ?3, revision = revision + 1 WHERE id = ?1",
        params![id, status, now],
    )
    .map_err(store)?;
    // A restore also lifts the memory's expiry: a restored memory whose expiry
    // has passed would otherwise be live but hidden from every read. The
    // history snapshot taken above keeps the old expiry for undo.
    super::renew_end(&tx, id, crate::memory_levels::Expiry::Never).map_err(store)?;
    tx.execute(
        "DELETE FROM memory_successor_links WHERE source_id = ?1",
        [id],
    )
    .map_err(store)?;
    person::carry_evidence(&tx, id, memory.revision, memory.revision + 1).map_err(store)?;
    let after = snapshot()?;
    let key = decision_key();
    let decision = record_history(
        &tx,
        &History {
            key: &key,
            project,
            writer: "ctx_memory",
            operation: "restore",
            reason: "ctx_memory_restore",
            now,
            before: &[Some(before)],
            after: &[Some(after)],
            source_ids: &[id],
            survivor_id: None,
            evidence: json!([]),
        },
    )
    .map_err(store)?;
    record_receipt(
        &tx,
        &key,
        project,
        "ctx_memory_restore",
        &json!({"state": "applied", "reason": "restore", "memoryId": id, "adoptionClass": "live", "supersededIds": []}),
        true,
    )
    .map_err(store)?;
    tx.execute(
        "UPDATE memory_journal SET before_json = ?2, after_json = ?2 WHERE decision_key = ?1",
        params![key, history_json(&decision)],
    )
    .map_err(store)?;
    tx.commit().map_err(store)
}

#[cfg(test)]
#[path = "memory_restore_tests.rs"]
pub(crate) mod tests;
