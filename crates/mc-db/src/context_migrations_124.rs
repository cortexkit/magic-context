//! Find the summarizer's attempts by chat without scanning both tables each
//! time a chat is retired.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, summary_search_123};

pub(crate) const VERSION: i64 = 124;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // Include every row so retirement can find all of a chat's attempts. A
    // covering index lets it read the harness without loading prompts or replies.
    tx.execute_batch(
        "CREATE INDEX idx_memory_stage_attempts_session
             ON memory_stage_attempts(session_id, harness);
         CREATE INDEX idx_memory_check_attempts_session
             ON memory_check_attempts(session_id, harness);",
    )
}

fn check_rollback(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [summary_search_123::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 123 is missing".into());
    }
    Ok(())
}

/// Verify that the store is at this version.
pub fn check_rollback_context_124(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

/// Downgrade to 123 without losing application data.
pub fn rollback_context_124(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback(&tx)?;
    tx.execute_batch(
        "DROP INDEX idx_memory_stage_attempts_session;
         DROP INDEX idx_memory_check_attempts_session;
         DROP TABLE cortexkit_schema_needed;",
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}
