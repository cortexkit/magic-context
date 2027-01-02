//! Keep the summary word postings when a chat changes its name, and remove the
//! words of a deleted memory from the index at once.

use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, shared_memories_127, summary_search_123};

pub(crate) const VERSION: i64 = 128;

/// Finds the earlier word keys of a chat. Without it a search reads all of the
/// chat's summaries for them, which is slower but finds the same.
///
/// Creating it reads every summary in the store while all writers wait. That
/// took 55 seconds in a store of 16 GB, and the daemon ends a module that hasn't
/// registered after 120. So [`upgrade`] creates it only in a store with few
/// summaries, and `upkeep::summary_fts` does it in the background in others.
pub const KEY_INDEX: &str =
    "CREATE INDEX IF NOT EXISTS compartments_fts_words_keys ON compartments(session_id, harness, words_key)
          WHERE words_key IS NOT NULL";
const INDEXED_AT_ONCE: i64 = 2_000;

/// The chat token actually filed for this summary.
pub fn key(row: &str) -> String {
    format!(
        "COALESCE({row}.words_key, {})",
        summary_search_123::scope(row)
    )
}

pub fn insert_values(row: &str) -> String {
    summary_search_123::insert_values(row, &key(row))
}

/// Include this assignment in the same statement that changes the chat name.
pub fn keep_key_on_rename() -> String {
    format!(
        "words_key=CASE WHEN EXISTS (SELECT 1 FROM compartments_fts_docsize AS fts
         WHERE fts.id=compartments.id) THEN {} END",
        key("compartments")
    )
}

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // A non-null words_key describes an existing FTS entry, not a future
    // backfill. Older backfill code uses the present name for a missing entry.
    tx.execute_batch("ALTER TABLE compartments ADD COLUMN words_key TEXT")?;
    // The highest id is an upper bound that costs one page to read.
    let last: i64 = tx.query_row("SELECT coalesce(max(id), 0) FROM compartments", [], |row| {
        row.get(0)
    })?;
    if last <= INDEXED_AT_ONCE {
        tx.execute_batch(KEY_INDEX)?;
    }
    tx.execute_batch(summary_search_123::DROP_TRIGGERS)?;
    summary_search_123::install_triggers(tx, true)?;
    // Without it, FTS5 only notes a delete, and the words stay in the file
    // until their part of the index is merged. Older versions read such an
    // index as well, so a downgrade leaves the option on.
    tx.execute_batch(
        "INSERT INTO memories_fts(memories_fts, rank) VALUES ('secure-delete', 1);
         INSERT INTO primers_fts(primers_fts, rank) VALUES ('secure-delete', 1);",
    )
}

fn check(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let (parent, unfinished): (bool, bool) = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version=?1),
                    EXISTS(SELECT 1 FROM schema_migrations_meta AS m, json_each(m.value, '$.writes') AS w
                            WHERE m.key GLOB ?2 AND instr(json_extract(w.value, '$.sql'), 'words_key=') > 0)",
            params![shared_memories_127::VERSION, format!("{}*", crate::metadata_keys::move_batches::BATCH_PREFIX)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 127 is missing".into());
    }
    if unfinished {
        return Err(
            "Finish the chat switch before downgrading: its saved writes use words_key.".into(),
        );
    }
    Ok(())
}

/// Verify that the offline downgrade to 127 will not strand a saved write.
pub fn check_rollback_context_128(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check(&tx)
}

/// File the summaries under their present chat again. Stop every writer first.
pub fn rollback_context_128(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check(&tx)?;
    // Rewrite only the derived postings. Updating the summary rows here
    // would also announce a new history revision to its readers.
    let present = summary_search_123::scope("c");
    let moved = format!("c.words_key IS NOT NULL AND c.words_key IS NOT {present}");
    tx.execute_batch(&format!(
        "INSERT INTO compartments_fts(compartments_fts,rowid,title,body,chat)
         SELECT 'delete', {} FROM compartments AS c WHERE {moved};
         INSERT INTO compartments_fts(rowid,title,body,chat)
         SELECT {} FROM compartments AS c WHERE {moved};",
        insert_values("c"),
        summary_search_123::insert_values("c", &present),
    ))
    .map_err(|error| error.to_string())?;
    tx.execute_batch(summary_search_123::DROP_TRIGGERS)
        .map_err(|error| error.to_string())?;
    tx.execute_batch(
        "DROP INDEX IF EXISTS compartments_fts_words_keys;
         ALTER TABLE compartments DROP COLUMN words_key;",
    )
    .map_err(|error| error.to_string())?;
    summary_search_123::install_triggers(&tx, false).map_err(|error| error.to_string())?;
    tx.execute("DELETE FROM schema_migrations WHERE version=?1", [VERSION])
        .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "context_migrations_128_tests.rs"]
mod tests;
