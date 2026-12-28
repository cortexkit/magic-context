//! Erasure and SQLite secure-delete settings for the message index.

use rusqlite::{Connection, OptionalExtension};

use crate::storage_name::StorageId;

pub(crate) fn set_message_secure_delete(conn: &Connection, on: bool) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO message_history_fts(message_history_fts, rank) VALUES ('secure-delete', ?1)",
        [i64::from(on)],
    )
    .map(|_| ())
}

pub(crate) fn message_secure_delete(conn: &Connection) -> rusqlite::Result<bool> {
    let on = conn
        .query_row(
            "SELECT CAST(v AS INTEGER) FROM message_history_fts_config WHERE k = 'secure-delete'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(on.unwrap_or(0) != 0)
}

/// Upkeep can find a row left in the message index after the retire releases
/// its writer.
/// Apply the same erasure to its content and terms without changing another
/// retire's current FTS setting. The caller owns an immediate transaction.
pub(super) fn delete_retired_text(
    conn: &Connection,
    rowid: i64,
    id: &StorageId,
) -> rusqlite::Result<()> {
    let before = conn.pragma_query_value(None, "secure_delete", |row| row.get::<_, i64>(0))?;
    conn.pragma_update(None, "secure_delete", 1)?;
    let deleted = (|| {
        let restore_fts_option = !message_secure_delete(conn)?;
        if restore_fts_option {
            set_message_secure_delete(conn, true)?;
        }
        conn.prepare_cached("DELETE FROM message_history_fts WHERE rowid=?1 AND session_id=?2")?
            .execute(rusqlite::params![rowid, id])?;
        if restore_fts_option {
            set_message_secure_delete(conn, false)?;
        }
        Ok::<(), rusqlite::Error>(())
    })();
    let restored = conn.pragma_update(None, "secure_delete", before);
    deleted?;
    restored
}
