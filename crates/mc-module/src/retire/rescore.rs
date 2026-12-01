//! A retired chat's rows in the summary rescore's records.
//!
//! The rescore (run by the standalone plugin) re-grades a project's or a
//! chat's summaries in jobs. Its records name chats and summaries by id,
//! and an admitted attempt keeps the model's free-text reasons for the
//! summaries it graded. When a chat is deleted:
//!
//! - its items go, and so does every job, batch and attempt of a snapshot
//!   that named only this chat, with the snapshot;
//! - a snapshot that named several chats loses this chat's entries (it is
//!   rewritten: the table refuses updates of a snapshot's lists, which are
//!   meant to stay as the job saw them);
//! - an attempt still admitted for a batch that held one of the chat's
//!   items loses its stored reasons (`payload`).

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

/// Whether the store has the rescore's tables.
fn present(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'rescore_snapshots')",
        [],
        |row| row.get(0),
    )
}

/// Whether `value` (an entry of a snapshot's lists) names chat `session`.
fn names(value: &Value, session: &str) -> bool {
    match value {
        Value::String(id) => id == session,
        Value::Object(entry) => ["sessionId", "session_id", "session"]
            .iter()
            .any(|key| entry.get(*key).and_then(Value::as_str) == Some(session)),
        _ => false,
    }
}

/// The rowids of the snapshots that name `session` in their lists.
pub(crate) fn snapshots(conn: &Connection, session: &str) -> rusqlite::Result<Vec<i64>> {
    if !present(conn)? {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    let mut statement =
        conn.prepare("SELECT rowid, target_sessions, items FROM rescore_snapshots ORDER BY rowid")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let (id, targets, items): (i64, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let lists = [targets, items];
        let named = lists.iter().any(|list| {
            serde_json::from_str::<Value>(list)
                .ok()
                .and_then(|value| value.as_array().cloned())
                .is_some_and(|entries| entries.iter().any(|entry| names(entry, session)))
        });
        if named {
            found.push(id);
        }
    }
    Ok(found)
}

/// Remove chat `session` from the rescore's records of the snapshot with
/// rowid `rowid`, in the caller's transaction. Returns how many rows
/// changed.
pub(crate) fn remove(conn: &Connection, rowid: i64, session: &str) -> rusqlite::Result<u64> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT id, target_sessions, items FROM rescore_snapshots WHERE rowid = ?1",
            [rowid],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((snapshot, targets, items)) = row else {
        return Ok(0);
    };
    let snapshot = snapshot.as_str();
    let keep = |list: &str| -> Value {
        let entries = serde_json::from_str::<Value>(list)
            .ok()
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        Value::Array(
            entries
                .into_iter()
                .filter(|entry| !names(entry, session))
                .collect(),
        )
    };
    let (targets, items) = (keep(&targets), keep(&items));
    let jobs: Vec<String> = conn
        .prepare("SELECT id FROM rescore_jobs WHERE snapshot_id = ?1")?
        .query_map([snapshot], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = 0u64;
    let only_this_chat = targets.as_array().is_some_and(Vec::is_empty)
        && items.as_array().is_some_and(Vec::is_empty);
    for job in &jobs {
        if only_this_chat {
            for table in ["rescore_items", "rescore_attempts", "rescore_batches"] {
                changed +=
                    conn.execute(&format!("DELETE FROM {table} WHERE job_id = ?1"), [job])? as u64;
            }
            changed += conn.execute("DELETE FROM rescore_jobs WHERE id = ?1", [job])? as u64;
            continue;
        }
        // The reasons a still-admitted attempt holds for a batch with one of
        // the chat's items go; the attempt's other bookkeeping stays.
        let batches: BTreeSet<String> = conn
            .prepare(
                "SELECT DISTINCT batch_id FROM rescore_items
                  WHERE job_id = ?1 AND target_session_id = ?2 AND batch_id IS NOT NULL",
            )?
            .query_map(params![job, session], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for batch in &batches {
            changed += conn.execute(
                "UPDATE rescore_attempts SET payload = NULL
                  WHERE batch_id = ?1 AND state = 'admitted' AND payload IS NOT NULL",
                [batch],
            )? as u64;
        }
        changed += conn.execute(
            "DELETE FROM rescore_items WHERE job_id = ?1 AND target_session_id = ?2",
            params![job, session],
        )? as u64;
    }
    if only_this_chat {
        changed += conn.execute("DELETE FROM rescore_snapshots WHERE id = ?1", [snapshot])? as u64;
    } else {
        // Rewritten, not updated: the table refuses changes to a snapshot's
        // lists. Its jobs refer to it, so their foreign keys are checked at
        // the commit, when the row is back under the same id.
        conn.execute_batch("PRAGMA defer_foreign_keys = ON")?;
        conn.execute(
            "CREATE TEMP TABLE IF NOT EXISTS retire_snapshot AS SELECT * FROM rescore_snapshots WHERE 0",
            [],
        )?;
        conn.execute("DELETE FROM temp.retire_snapshot", [])?;
        conn.execute(
            "INSERT INTO temp.retire_snapshot SELECT * FROM rescore_snapshots WHERE id = ?1",
            [snapshot],
        )?;
        conn.execute(
            "UPDATE temp.retire_snapshot SET target_sessions = ?1, items = ?2",
            params![targets.to_string(), items.to_string()],
        )?;
        conn.execute("DELETE FROM rescore_snapshots WHERE id = ?1", [snapshot])?;
        conn.execute(
            "INSERT INTO rescore_snapshots SELECT * FROM temp.retire_snapshot",
            [],
        )?;
        conn.execute("DELETE FROM temp.retire_snapshot", [])?;
        changed += 1;
    }
    // Items of the chat in jobs of other snapshots (none expected).
    changed += conn.execute(
        "DELETE FROM rescore_items WHERE target_session_id = ?1
            AND job_id IN (SELECT id FROM rescore_jobs WHERE snapshot_id = ?2)",
        params![session, snapshot],
    )? as u64;
    Ok(changed)
}

/// Items of the chat whose snapshot does not name it: deleted on their own.
pub(crate) fn stray_items(conn: &Connection, session: &str) -> rusqlite::Result<Vec<i64>> {
    if !present(conn)? {
        return Ok(Vec::new());
    }
    conn.prepare("SELECT rowid FROM rescore_items WHERE target_session_id = ?1 ORDER BY rowid")?
        .query_map([session], |row| row.get(0))?
        .collect()
}
