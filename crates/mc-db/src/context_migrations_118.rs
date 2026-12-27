use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::replica_schema::replace_memory_triggers;
use super::{cjk_117, live_schema_version, open_rollback_store};

pub(crate) const VERSION: i64 = 118;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    replace_memory_triggers(tx, true)?;
    // A computer that already joined the stream won't run first-join capture
    // again. Queue the agent memories the old triggers left local.
    let has_unsent_agent: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM memories WHERE level = 'agent' AND global_id IS NULL)",
        [],
        |row| row.get(0),
    )?;
    // SQLite initializes the outbox's AUTOINCREMENT sequence even for an
    // INSERT that selects no rows. Leave the outbox untouched on an empty backfill.
    if !has_unsent_agent {
        return Ok(());
    }
    tx.execute(
        "INSERT OR IGNORE INTO replica_outbox
             (kind, local_id, revision, base_revision, change, created_at, actor)
         SELECT 'memory', id, revision, 0, 'create', ?1, COALESCE(source_type, 'ck-mc')
             FROM memories WHERE level = 'agent' AND global_id IS NULL ORDER BY id",
        [crate::memory_writes::now_ms()],
    )?;
    Ok(())
}

/// Verify that the selected store is ready for an offline downgrade.
pub fn check_rollback_context_118(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

fn check_rollback(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let has_parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [cjk_117::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_parent {
        return Err("schema migration 117 is missing".into());
    }
    Ok(())
}

/// Downgrade to schema 117. Stop every program using the store first.
pub fn rollback_context_118(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback(&tx)?;
    restore_capture(&tx).map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

fn restore_capture(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    replace_memory_triggers(tx, false)?;
    // Frozen changes (including tombstones) carry their own address. The
    // sender instead looks up the current owner for an unfrozen change.
    tx.execute(
        "DELETE FROM replica_outbox WHERE kind = 'memory' AND state <> 'published' AND
            ((frozen IS NOT NULL AND level = 'agent') OR
             (frozen IS NULL AND local_id IN (SELECT id FROM memories WHERE level = 'agent')))",
        [],
    )?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_118_tests.rs"]
pub mod tests;
