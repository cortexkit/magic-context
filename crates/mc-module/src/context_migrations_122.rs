//! Migration 122: `session_moved_numbers`, what memory and note numbers
//! meant to a chat on the computer it came from ([`crate::moved_numbers`]).

use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, storage_names_121};
use crate::moved_numbers::TABLE;

pub(crate) const VERSION: i64 = 122;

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

/// How many chats have old numbers, which the downgrade forgets.
fn check_rollback(conn: &Connection) -> Result<i64, String> {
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
    conn.query_row(&format!("SELECT count(*) FROM {TABLE}"), [], |row| {
        row.get(0)
    })
    .map_err(|error| error.to_string())
}

/// Check whether the offline rollback from schema 122 to 121 can run, and
/// count the chats whose old numbers it would forget.
pub fn check_rollback_context_122(path: &Path) -> Result<i64, String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

/// Downgrade to 121, returning how many chats lost their old numbers. The
/// older build then takes every number as this computer's, as it always did.
pub fn rollback_context_122(path: &Path) -> Result<i64, String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let chats = check_rollback(&tx)?;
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
    Ok(chats)
}

#[cfg(test)]
#[path = "context_migrations_122_tests.rs"]
mod tests;
