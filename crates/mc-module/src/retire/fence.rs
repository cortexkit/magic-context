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

/// Whether a retire has closed a chat in this process since it started:
/// set when a delete raises the fence or a start keeps it for an unfinished
/// delete, cleared only by a start with no delete unfinished. A parked
/// delete takes the fence down but leaves this set, because an index call
/// that was already running for the parked chat must still find it closed.
/// While it is clear the message indexer makes no retire statement at all,
/// so indexing costs nothing extra when nobody is retired.
static RETIRE_SEEN: AtomicBool = AtomicBool::new(false);

/// Record whether a retire has closed a chat in this process since start.
pub(crate) fn retire_seen(seen: bool) {
    RETIRE_SEEN.store(seen, Ordering::SeqCst);
}

/// What the store holds of the retire, in one read of its catalog: whether
/// the fence stands (its trigger on the search rowid map exists) and whether
/// the store has the retire's record at all (a store of an older schema,
/// which tests open, has none and closes nothing).
const RETIRE_IN_STORE: &str =
    "SELECT coalesce(max(type = 'trigger'), 0), coalesce(max(type = 'table'), 0)
       FROM (SELECT type FROM sqlite_schema
              WHERE (type = 'trigger' AND name = 'retire_fence_message_fts_rowid_map')
                 OR (type = 'table' AND name = 'retire_chats'))";

fn retire_in_store(conn: &Connection) -> rusqlite::Result<(bool, bool)> {
    conn.prepare_cached(RETIRE_IN_STORE)?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
}

fn closed_chat(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS (SELECT 1 FROM retire_chats WHERE session = ?1 AND state IN {})",
        super::rows::CLOSED_STATES
    ))?
    .query_row([session], |row| row.get(0))
}

fn count_refused_write(conn: &Connection, session: &str) -> rusqlite::Result<usize> {
    conn.prepare_cached(&format!(
        "UPDATE retire_chats SET fenced_writes = fenced_writes + 1
          WHERE session = ?1 AND state IN {}",
        super::rows::CLOSED_STATES
    ))?
    .execute([session])
}

/// Whether the message text of chat id `session` must not be indexed now:
/// a retire is deleting the chat, deleted it or parked its delete, as the
/// chat's retire row says. While the fence stands, one counting update both
/// asks and records the refused write, as the triggers count theirs. A park
/// takes the fence down while its chat stays closed, and a job that started
/// before the delete may write after it: then the row is read by key, and
/// only a closed chat's refused write is counted, so an ordinary chat's
/// write makes no change to the retire's records.
pub(crate) fn message_text_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    if !RETIRE_SEEN.load(Ordering::SeqCst) {
        return Ok(false);
    }
    match retire_in_store(conn)? {
        (true, _) => Ok(count_refused_write(conn, session)? > 0),
        (false, true) => {
            if !closed_chat(conn, session)? {
                return Ok(false);
            }
            count_refused_write(conn, session)?;
            Ok(true)
        }
        (false, false) => Ok(false),
    }
}

/// [`message_text_fenced`]'s answer without counting anything, for a look
/// before a write transaction starts.
pub(crate) fn chat_closed_while_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    if !RETIRE_SEEN.load(Ordering::SeqCst) {
        return Ok(false);
    }
    match retire_in_store(conn)? {
        (_, true) => closed_chat(conn, session),
        (_, false) => Ok(false),
    }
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
