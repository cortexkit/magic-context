//! The shared store’s closed-chat records and message-index write fence.

use std::sync::atomic::Ordering;

use rusqlite::{Connection, OptionalExtension};

pub use crate::context_migrations::retire_114::{closed_sql, CLOSED_STATES};

/// The closed states in which a part of the chat can still be stored: its
/// deletion runs, or failed and waits to be taken up again.
pub const UNFINISHED_DELETE_STATES: &str = "('deleting', 'parked')";

use crate::context_migrations::retire_114::RETIRE_SEEN;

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

fn retire_chat_closed(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS (SELECT 1 FROM retire_chats WHERE session = ?1 AND state IN {})",
        CLOSED_STATES
    ))?
    .query_row([session], |row| row.get(0))
}

fn count_refused_write(conn: &Connection, session: &str) -> rusqlite::Result<usize> {
    conn.prepare_cached(&format!(
        "UPDATE retire_chats SET fenced_writes = fenced_writes + 1
          WHERE session = ?1 AND state IN {}",
        CLOSED_STATES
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
pub fn message_text_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    if !RETIRE_SEEN.load(Ordering::SeqCst) {
        return Ok(false);
    }
    match retire_in_store(conn)? {
        (true, _) => Ok(count_refused_write(conn, session)? > 0),
        (false, true) => {
            if !retire_chat_closed(conn, session)? {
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
pub fn chat_closed_while_fenced(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    if !RETIRE_SEEN.load(Ordering::SeqCst) {
        return Ok(false);
    }
    match retire_in_store(conn)? {
        (_, true) => retire_chat_closed(conn, session),
        (_, false) => Ok(false),
    }
}

/// Whether chat id `session` is closed by a retire or a started project removal.
/// A store from before either fence was added has no holds of that kind.
pub fn closed_chat(conn: &Connection, session: &str) -> rusqlite::Result<bool> {
    let (retire, removal): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'retire_chats'),
                EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'project_removal_chats')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !retire && !removal {
        return Ok(false);
    }
    // The setup hold is in memory. Move-in can run in another process, so
    // it must refuse again from the durable decision, including after a crash.
    let removal_sql =
        "EXISTS (SELECT 1 FROM project_removal_chats WHERE session = ?1 AND state = 'started')";
    let check = match (retire, removal) {
        (true, true) => format!("{} OR {removal_sql}", closed_sql("?1")),
        (true, false) => closed_sql("?1"),
        _ => removal_sql.to_owned(),
    };
    conn.prepare_cached(&format!("SELECT {check}"))?
        .query_row([session], |row| row.get(0))
}

pub const PLAN_PREFIX: &str = "retire_plan:";

pub fn plan_key(session: &str) -> String {
    format!("{PLAN_PREFIX}{session}")
}

pub const UNFINISHED_PLAN_QUERY: &str = "SELECT value FROM schema_migrations_meta WHERE key = ?1";

fn named_plans(conn: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    let value: Option<String> = conn
        .query_row(UNFINISHED_PLAN_QUERY, [plan_key(session)], |row| row.get(0))
        .optional()?;
    Ok(value
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}

/// The unfinished re-keying plans that name chat id `session`, by their
/// progress key. A plan whose mover died stays named until a mover resumes
/// it to its end; `ck doctor` names it with the chats it keeps stored.
pub fn unfinished_plans(conn: &Connection, session: &str) -> rusqlite::Result<Vec<String>> {
    named_plans(conn, session)
}
