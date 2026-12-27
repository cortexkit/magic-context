use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, removal_120};

/// Rows with no chat id can remain; a held move or import repairs its own rows.
pub const CLEANUP_DONE: &str = "message_fts_rowid_cleanup_done";

pub const SCAN: &str = "message_fts_rowid_cleanup_scan";
pub const RETRY: &str = "message_fts_rowid_cleanup_retry";
pub const DEFERRED: &str = "message_fts_rowid_cleanup_deferred:";
pub const DEFERRED_END: &str = "message_fts_rowid_cleanup_deferred;";

pub(crate) const VERSION: i64 = 121;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // The unique constraint starts with the session id because the full-text
    // tables know a chat by that id alone (see `storage_name`).
    super::retire_114::drop_stored_fence(tx)?;
    tx.execute_batch(
        "CREATE TABLE chat_storage_names (
            session_id TEXT NOT NULL,
            harness TEXT NOT NULL,
            storage_session_id TEXT NOT NULL,
            storage_harness TEXT NOT NULL,
            PRIMARY KEY (session_id, harness),
            UNIQUE (storage_session_id, storage_harness)
         );",
    )?;
    // The clean-up that gives every search row a map entry runs once and
    // remembers it. An older build that ran since can have left rows without
    // one, also before the point an unfinished clean-up has reached, and from
    // here on no older build opens the store: check everything once more.
    for key in [CLEANUP_DONE, SCAN, RETRY] {
        tx.execute("DELETE FROM schema_migrations_meta WHERE key = ?1", [key])?;
    }
    tx.execute(
        "DELETE FROM schema_migrations_meta WHERE key >= ?1 AND key < ?2",
        [DEFERRED, DEFERRED_END],
    )?;
    Ok(())
}

fn check_rollback(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [removal_120::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 120 is missing".into());
    }
    let chats: i64 = conn
        .query_row("SELECT count(*) FROM chat_storage_names", [], |row| {
            row.get(0)
        })
        .map_err(|error| error.to_string())?;
    if chats > 0 {
        return Err(format!(
            "{chats} chats switched harness and kept their message index under an earlier name; an older build would take those rows for another chat's and could delete them, so this store can't go back while the chats exist"
        ));
    }
    Ok(())
}

/// Verify that no chat's rows are stored under another name.
pub fn check_rollback_context_121(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

/// Downgrade to 120, which only a store without a mapping allows.
pub fn rollback_context_121(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback(&tx)?;
    // Their text reads the table; the older build puts its own back.
    super::retire_114::drop_stored_fence(&tx).map_err(|error| error.to_string())?;
    tx.execute_batch("DROP TABLE chat_storage_names")
        .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

#[cfg(any(test, feature = "test-support"))]
#[path = "context_migrations_121_tests.rs"]
pub mod tests;
