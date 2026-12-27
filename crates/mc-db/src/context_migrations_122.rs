//! Migration 122: `session_moved_numbers`, what memory and note numbers
//! meant to a chat on the computer it came from ([`crate::moved_numbers`]).

use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, storage_names_121};

pub(crate) const VERSION: i64 = 122;
pub const TABLE: &str = "session_moved_numbers";

/// One key for each Engram session ref to discard after an erase, in the
/// shared metadata table: a project removal or `chat.erase` has no
/// `retire_chats` row to keep them in.
pub const ERASED_DISCARD_PREFIX: &str = "engram_discard:";

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "CREATE TABLE {TABLE} (
            session_id TEXT NOT NULL,
            harness TEXT NOT NULL,
            memories TEXT NOT NULL,
            notes TEXT NOT NULL,
            PRIMARY KEY (session_id, harness)
         );"
    ))
}

/// What an older build does without after the downgrade.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GivenUp {
    /// Chats whose old memory and note numbers the downgrade forgets.
    pub chats: i64,
    /// Files with the texts of damaged summaries. An older build doesn't know
    /// them, so it leaves them behind when it deletes their chat.
    pub damaged_summaries: usize,
    /// Copies of deleted chats that Engram is still to discard. An older build
    /// doesn't ask it to.
    pub discards: i64,
}

fn check_rollback(conn: &Connection, path: &Path) -> Result<GivenUp, String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [storage_names_121::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 121 is missing".into());
    }
    let (chats, discards) = conn
        .query_row(
            &format!(
                "SELECT (SELECT count(*) FROM {TABLE}),
                        (SELECT count(*) FROM schema_migrations_meta WHERE key LIKE ?1 || '%')"
            ),
            [ERASED_DISCARD_PREFIX],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    Ok(GivenUp {
        chats,
        damaged_summaries: crate::context_db::damaged_summaries::count(path),
        discards,
    })
}

/// Check whether the offline rollback from schema 122 to 121 can run, and
/// count what the older build would then do without.
pub fn check_rollback_context_122(path: &Path) -> Result<GivenUp, String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx, path)
}

/// Downgrade to 121. The older build then takes every number as this
/// computer's, as it always did.
pub fn rollback_context_122(path: &Path) -> Result<GivenUp, String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let given_up = check_rollback(&tx, path)?;
    // SQLite drops the table's triggers with it, also the one that keeps
    // writes off chats a retire is deleting.
    tx.execute_batch(&format!("DROP TABLE {TABLE}"))
        .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())?;
    Ok(given_up)
}

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_122_tests.rs"]
pub mod tests;
