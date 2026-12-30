//! Restore an agent- or dreamer-archived project memory through `ctx_memory`.

use super::{
    decision_key, history_json, history_snapshot, now_ms, person, record_history, record_receipt,
    History,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

const UNKNOWN_ARCHIVER: &str = "no record of who archived it";

/// The memory as a history row holds it, `Null` when the row holds none.
fn snapshot(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Value> {
    let json: Option<String> = row.get(index)?;
    Ok(json
        .and_then(|json| serde_json::from_str::<Value>(&json).ok())
        .and_then(|mut value| value.get_mut("snapshot").map(Value::take))
        .unwrap_or_default())
}

/// The status a change took the memory from when it archived it.
fn archived_from(before: &Value, after: &Value) -> Option<&'static str> {
    if after["status"] != "archived" {
        return None;
    }
    match before["status"].as_str() {
        Some("active") => Some("active"),
        Some("permanent") => Some("permanent"),
        _ => None,
    }
}

/// Whether `listed` is what an older version's nightly list calls the archived
/// revision `present`.
///
/// On a computer that shares memories, a released version raised a memory's
/// revision twice when it archived one, and wrote the revision after the first
/// raise into its list. The agent may still have that list, and its text can't
/// be changed. The history row holds both revisions as they were stored. It
/// speaks for `present` only while the archiving is the memory's last change.
fn listed_one_raise_short(
    conn: &Connection,
    id: i64,
    listed: i64,
    present: i64,
) -> rusqlite::Result<bool> {
    let last = conn
        .prepare_cached(
            "SELECT before_json, after_json FROM memory_history
              WHERE memory_id = ?1 ORDER BY applied_at DESC, id DESC LIMIT 1",
        )?
        .query_row([id], |row| Ok((snapshot(row, 0)?, snapshot(row, 1)?)))
        .optional()?;
    Ok(last.is_some_and(|(before, after)| {
        archived_from(&before, &after).is_some()
            && after["revision"].as_i64() == Some(present)
            && before["revision"].as_i64() == listed.checked_sub(1)
    }))
}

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
        let after = snapshot(row, 2)?;
        if after["revision"].as_i64() != Some(revision) {
            continue;
        }
        let Some(status) = archived_from(&snapshot(row, 1)?, &after) else {
            continue;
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

/// Restore memory `id` in the write transaction the caller found it in, and
/// commit it.
pub fn restore(
    tx: Transaction<'_>,
    project: &str,
    id: i64,
    archived_revision: Option<i64>,
    reader: &crate::memory_profile::visibility::Reader,
) -> Result<(), String> {
    let store = |error: rusqlite::Error| error.to_string();
    let agent_named = crate::shared_changes::name_agent(&tx).map_err(store)?;
    let refuse = |reason: &str| format!("Error: Cannot restore memory [ID: {id}]: {reason}.");
    let memory = super::get_agent_memory(&tx, id, reader)
        .map_err(store)?
        .filter(|memory| memory.is_project_owned_by(project))
        .ok_or_else(|| format!("Error: Memory with ID {id} was not found."))?;
    if let Some(listed) = archived_revision.filter(|revision| *revision != memory.revision) {
        if !listed_one_raise_short(&tx, id, listed, memory.revision).map_err(store)? {
            return Err(refuse("the archived revision differs"));
        }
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
    crate::shared_changes::commit_agent(tx, agent_named).map_err(store)
}

#[cfg(any(test, feature = "test-support"))]
#[path = "memory_restore_tests.rs"]
pub mod tests;
