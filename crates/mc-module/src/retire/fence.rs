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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use rusqlite::Connection;

/// Whether this process may be running with the fence standing: set when a
/// delete raises it or a start keeps it, cleared by a start that drops it.
/// While it is clear the message indexer makes no retire statement at all,
/// so indexing costs nothing extra when nobody is retired.
static FENCE_MAY_STAND: AtomicBool = AtomicBool::new(false);

/// Record whether the fence may stand in this process.
pub(crate) fn fence_may_stand(standing: bool) {
    FENCE_MAY_STAND.store(standing, Ordering::SeqCst);
}

/// Whether the message text of chat id `session` must not be indexed now:
/// a retire is deleting the chat, deleted it or parked its delete while the
/// fence still stands (until the next start drops it), since a job that
/// started before the delete may write after it. A fenced write is counted
/// on the chat's row, as the triggers count theirs.
pub(crate) fn message_text_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    if !FENCE_MAY_STAND.load(Ordering::SeqCst) {
        return Ok(false);
    }
    // Another store of this process (tests open many) may have the fence
    // while this one does not.
    let standing: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema
                             WHERE type = 'trigger'
                               AND name = 'retire_fence_message_fts_rowid_map')",
        )?
        .query_row([], |row| row.get(0))?;
    if !standing {
        return Ok(false);
    }
    let fenced = conn
        .prepare_cached(&format!(
            "UPDATE retire_chats SET fenced_writes = fenced_writes + 1
              WHERE session = ?1 AND state IN {}",
            super::rows::CLOSED_STATES
        ))?
        .execute([session])?;
    Ok(fenced > 0)
}

/// [`message_text_fenced`]'s answer without counting anything, for a look
/// before a write transaction starts.
pub(crate) fn chat_closed_while_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    if !FENCE_MAY_STAND.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let standing: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema
                             WHERE type = 'trigger'
                               AND name = 'retire_fence_message_fts_rowid_map')",
        )?
        .query_row([], |row| row.get(0))?;
    if !standing {
        return Ok(false);
    }
    conn.prepare_cached(&format!(
        "SELECT EXISTS (SELECT 1 FROM retire_chats WHERE session = ?1 AND state IN {})",
        super::rows::CLOSED_STATES
    ))?
    .query_row([session], |row| row.get(0))
}

/// What each nightly run saw of the retire when it started, by run id. A
/// run's ids only grow, so the oldest are dropped past a bound.
static RUN_MARKS: Mutex<BTreeMap<i64, Mark>> = Mutex::new(BTreeMap::new());
const RUN_MARKS_KEPT: usize = 1024;

/// What a nightly run saw of the retire when it started.
#[derive(Clone, Copy, Debug)]
struct Mark {
    /// How many chats were deleted or had their delete parked. Those rows
    /// are never removed while the module runs, so the count only grows.
    closed: i64,
    /// Whether a chat is being deleted.
    deleting: bool,
}

fn mark(conn: &Connection) -> rusqlite::Result<Mark> {
    conn.query_row(
        &format!(
            "SELECT (SELECT count(*) FROM retire_chats WHERE state IN {} AND state <> 'deleting'),
                    EXISTS (SELECT 1 FROM retire_chats WHERE state = 'deleting')",
            super::rows::CLOSED_STATES
        ),
        [],
        |row| {
            Ok(Mark {
                closed: row.get(0)?,
                deleting: row.get(1)?,
            })
        },
    )
}

/// Remember, when nightly run `run_id` starts and before it reads anything,
/// what the retire had decided.
pub(crate) fn mark_run(conn: &Connection, run_id: i64) -> rusqlite::Result<()> {
    let seen = mark(conn)?;
    let mut marks = RUN_MARKS.lock().expect("retire run marks");
    marks.insert(run_id, seen);
    while marks.len() > RUN_MARKS_KEPT {
        marks.pop_first();
    }
    Ok(())
}

/// Why nightly run `run_id`'s result must be discarded, whole: a chat is
/// being deleted now, or more chats are deleted or parked than when the run
/// started. A chat that was being deleted when the run started still had
/// rows the run could read; by the commit it is still being deleted, or
/// deleted, or parked, and each of those is caught. In each case what the
/// run showed a model may come from that chat. Any chat counts, not only
/// the ones the run read: retires are rare, and a discarded run is planned
/// again from where it left off. A parked delete counts once, when it is
/// parked; it would otherwise discard every run for good. Checked in the
/// write gate's transaction.
pub(crate) fn chat_closed_since(
    conn: &Connection,
    run_id: i64,
) -> rusqlite::Result<Option<String>> {
    let Some(started) = RUN_MARKS
        .lock()
        .expect("retire run marks")
        .get(&run_id)
        .copied()
    else {
        return Ok(None);
    };
    let now = mark(conn)?;
    Ok(if now.deleting {
        Some("a chat was being deleted by a retire of its agent while this run ran".into())
    } else if now.closed > started.closed {
        Some("a chat was deleted by a retire of its agent since this run started".into())
    } else {
        None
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
