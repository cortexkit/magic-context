//! Write gates for code paths the store's fence triggers cannot cover.
//!
//! While a retire deletes a chat, a trigger on every table it deletes from
//! drops a row written for that chat (see `context_migrations_114`). Two
//! kinds of write need a check of their own, made inside the writer's
//! transaction: the full-text message index, a virtual table that cannot
//! carry a trigger, and the nightly tasks' results, which a model derived
//! from chats' rows read before a retire and which are keyed to the task,
//! not to the chat.

use std::collections::BTreeMap;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension};

/// Whether the message text of chat id `session` must not be indexed now:
/// a retire is deleting the chat or deleted it while the fence still stands
/// (until the next start drops it), since a job that started before the
/// delete may write after it. A fenced write is counted on the chat's row,
/// as the triggers count theirs.
pub(crate) fn message_text_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let fenced = conn
        .prepare_cached(
            "UPDATE retire_chats SET fenced_writes = fenced_writes + 1
              WHERE session = ?1 AND state IN ('deleting', 'deleted')
                AND EXISTS (SELECT 1 FROM sqlite_schema
                             WHERE type = 'trigger'
                               AND name = 'retire_fence_message_fts_rowid_map')",
        )?
        .execute([session])?;
    Ok(fenced > 0)
}

/// The newest `retire_chats` row each nightly run saw when it started, by
/// run id. A run's ids only grow, so the oldest are dropped past a bound.
static RUN_MARKS: Mutex<BTreeMap<i64, i64>> = Mutex::new(BTreeMap::new());
const RUN_MARKS_KEPT: usize = 1024;

fn newest_decision(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(rowid), 0) FROM retire_chats",
        [],
        |row| row.get(0),
    )
}

/// Remember, when nightly run `run_id` starts and before it reads anything,
/// which retire decisions already existed.
pub(crate) fn mark_run(conn: &Connection, run_id: i64) -> rusqlite::Result<()> {
    let newest = newest_decision(conn)?;
    let mut marks = RUN_MARKS.lock().expect("retire run marks");
    marks.insert(run_id, newest);
    while marks.len() > RUN_MARKS_KEPT {
        marks.pop_first();
    }
    Ok(())
}

/// Why nightly run `run_id`'s result must be discarded, whole: a retire
/// started deleting a chat after the run started, so what the run showed a
/// model may come from that chat. Any chat counts, not only the ones the run
/// read: retires are rare, and a discarded run is planned again from where
/// it left off. Checked in the write gate's transaction.
pub(crate) fn chat_closed_since(
    conn: &Connection,
    run_id: i64,
) -> rusqlite::Result<Option<String>> {
    let Some(mark) = RUN_MARKS
        .lock()
        .expect("retire run marks")
        .get(&run_id)
        .copied()
    else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT session FROM retire_chats
          WHERE rowid > ?1 AND state IN ('deleting', 'deleted') LIMIT 1",
        [mark],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map(|closed| {
        closed.map(|session| {
            format!("chat {session} was deleted by a retire of its agent since this run started")
        })
    })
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
