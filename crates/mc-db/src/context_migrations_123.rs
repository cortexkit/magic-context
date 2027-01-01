//! Migration 123: a derived word index of the history summaries.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, moved_numbers_122, open_rollback_store};

pub const VERSION: i64 = 123;
pub const CURSOR: &str = "compartments_fts_backfill";

/// Old flat summaries have `content` instead of `p1`. A partly populated row
/// may have neither but still carry a shorter tier.
pub fn body(row: &str) -> String {
    let columns = ["p1", "content", "p2", "p3", "p4"]
        .map(|column| format!("NULLIF(trim({row}.{column}), '')"));
    format!("COALESCE({}, '')", columns.join(", "))
}

// Match the chat inside FTS, not after reading hits for every other chat.
// The separators are outside hex; the final digit prevents Porter stemming.
pub const SCOPE: &str = "'h' || hex(%h) || 'x' || hex(%s) || '0'";

pub(super) fn scope(row: &str) -> String {
    SCOPE
        .replace("%h", &format!("{row}.harness"))
        .replace("%s", &format!("{row}.session_id"))
}

pub(super) fn insert_values(row: &str, key: &str) -> String {
    format!(
        "{row}.id, mc_cjk_split(CAST({row}.title AS TEXT)), mc_cjk_split({}), {key}",
        body(row)
    )
}

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE VIRTUAL TABLE compartments_fts USING fts5(
             title, body, chat, content='', tokenize='porter unicode61');
         INSERT INTO compartments_fts(compartments_fts, rank) VALUES ('secure-delete', 1);",
    )?;
    install_triggers(tx, false)?;
    tx.execute(
        "INSERT INTO schema_migrations_meta(key, value)
         SELECT ?1, '0' WHERE EXISTS (SELECT 1 FROM compartments)",
        [CURSOR],
    )?;
    Ok(())
}

pub(super) const DROP_TRIGGERS: &str = "DROP TRIGGER compartments_fts_insert;
    DROP TRIGGER compartments_fts_delete;
    DROP TRIGGER compartments_fts_update;";

pub(super) fn install_triggers(conn: &Connection, stable_keys: bool) -> rusqlite::Result<()> {
    let (old_key, new_key, key_column, key_changed) = if stable_keys {
        let old = super::summary_words_128::key("old");
        let new = super::summary_words_128::key("new");
        let changed = format!("{old} IS NOT {new}");
        (old, new, ", words_key", changed)
    } else {
        (
            scope("old"),
            scope("new"),
            "",
            "old.harness IS NOT new.harness OR old.session_id IS NOT new.session_id".into(),
        )
    };
    let values = insert_values("new", &new_key);
    let old_values = insert_values("old", &old_key);
    // FTS5 can remove postings securely when given the old tokens. With
    // contentless_delete=1 it would leave those postings on disk until merge.
    let remove = format!(
        "INSERT INTO compartments_fts(compartments_fts, rowid, title, body, chat)
         SELECT 'delete', {old_values}
          WHERE EXISTS (SELECT 1 FROM compartments_fts_docsize WHERE id = old.id);"
    );
    conn.execute_batch(&format!(
        "CREATE TRIGGER compartments_fts_insert AFTER INSERT ON compartments BEGIN
             INSERT INTO compartments_fts(rowid, title, body, chat) VALUES ({values});
         END;
         CREATE TRIGGER compartments_fts_delete AFTER DELETE ON compartments BEGIN
             {remove}
         END;
         CREATE TRIGGER compartments_fts_update
         AFTER UPDATE OF id, title, p1, p2, p3, p4, content, harness, session_id{key_column} ON compartments
         WHEN old.id IS NOT new.id OR old.title IS NOT new.title
           OR {key_changed}
           OR {old_body} IS NOT {new_body}
         BEGIN
             {remove}
             INSERT INTO compartments_fts(rowid, title, body, chat) VALUES ({values});
         END;",
        old_body = body("old"),
        new_body = body("new"),
    ))
}

fn check(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [moved_numbers_122::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 122 is missing".into());
    }
    Ok(())
}

/// Check whether the offline rollback from 123 to 122 can run.
pub fn check_rollback_context_123(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check(&tx)
}

/// Downgrade to 122, dropping the words and vectors derived from summaries.
pub fn rollback_context_123(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check(&tx)?;
    tx.execute_batch(DROP_TRIGGERS)
        .map_err(|error| error.to_string())?;
    tx.execute_batch("DROP TABLE compartments_fts;")
        .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations_meta WHERE key = ?1",
        [CURSOR],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM compartment_chunk_embeddings WHERE window_index = ?1",
        [SUMMARY_WINDOW as i64],
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

/// A separate slot so revising the summary cannot renumber raw windows.
pub const SUMMARY_WINDOW: usize = i32::MAX as usize;
