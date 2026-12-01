//! Write gates for code paths the store's fence triggers cannot cover.
//!
//! While a retire deletes a chat, a trigger on every table it deletes from
//! drops a row written for that chat (see `context_migrations_114`). Two kinds of
//! write need a check of their own, made inside the writer's transaction:
//! the full-text message index, a virtual table that cannot carry a
//! trigger, and writes derived from a chat's rows by a task that does not
//! belong to the chat (the dreamer's nightly reflection, which turns
//! summary events into observations), whose rows are keyed to the task,
//! not to the chat.

use rusqlite::{params, Connection};

/// Whether the message text of chat `session` must not be indexed now: the
/// chat is being deleted and the delete reaches its rows keyed by the chat
/// id alone, as the full-text index is. A fenced write is counted on the
/// chat's row, as the triggers count theirs.
pub(crate) fn message_text_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    // As the triggers do: a chat being deleted, and one deleted while the
    // fence still stands (until the next start drops it), since a job that
    // started before the delete may write after it. The schema lookup runs
    // only for such a chat.
    let fenced = conn
        .prepare_cached(
            "UPDATE session_agent SET fenced_writes = fenced_writes + 1
              WHERE session = ?1 AND reach = 2
                AND (state = 'deleting'
                     OR (state = 'deleted'
                         AND EXISTS (SELECT 1 FROM sqlite_schema
                                      WHERE type = 'trigger'
                                        AND name = 'retire_fence_message_fts_rowid_map')))",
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

impl crate::context_db::ContextDb {
    /// At module start, before anything writes: drop the retire's fence
    /// when no delete is unfinished, or make it complete when one is
    /// ([`crate::context_migrations::retire_114::settle`]). Only the
    /// serving process calls this, once, before it serves.
    pub fn settle_retire_fence(&self) -> rusqlite::Result<crate::context_db::RetireFence> {
        self.with_connection(crate::context_migrations::retire_114::settle)
    }
}
