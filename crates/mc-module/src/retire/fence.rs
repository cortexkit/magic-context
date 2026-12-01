//! Write gates for code paths the store's fence triggers cannot cover.
//!
//! Migration 114 puts a trigger on every table a retire deletes from, which
//! drops a row written for a chat while it is being deleted. Two kinds of
//! write need a check of their own, made inside the writer's transaction:
//! the full-text message index, a virtual table that cannot carry a
//! trigger, and writes derived from a chat's rows by a task that does not
//! belong to the chat (the nightly reflection), whose rows are keyed to the
//! task, not to the chat.

use rusqlite::{params, Connection};

/// Whether the message text of chat `session` must not be indexed now: the
/// chat is being deleted and the delete reaches its rows keyed by the chat
/// id alone, as the full-text index is. A fenced write is counted on the
/// chat's row, as the triggers count theirs.
pub(crate) fn message_text_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let fenced = conn
        .prepare_cached(
            "UPDATE session_agent SET fenced_writes = fenced_writes + 1
              WHERE session = ?1 AND state = 'deleting' AND reach = 2",
        )?
        .execute([session])?;
    Ok(fenced > 0)
}

/// Whether every summary event `events` names still exists and none of
/// their chats is being deleted. A task that read the events before a
/// retire must not write what it learned from them afterwards: once a
/// chat's events are deleted, or while they are being deleted, a learning
/// that cites them is dropped. An event of a chat in state `deleted` that
/// still exists was written after the delete, by the chat started again as
/// a new chat, and counts.
pub(crate) fn events_live(conn: &Connection, events: &[i64]) -> rusqlite::Result<bool> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM compartment_events e WHERE e.id = ?1)
            AND NOT EXISTS (SELECT 1 FROM compartment_events e
                              JOIN session_agent a ON a.session = e.session_id
                               AND a.harness = e.harness
                             WHERE e.id = ?1 AND a.state = 'deleting' AND a.reach >= 1)",
    )?;
    for event in events {
        let live: bool = statement.query_row(params![event], |row| row.get(0))?;
        if !live {
            return Ok(false);
        }
    }
    Ok(true)
}
