//! The notice cutoff held after a context store restore.

use rusqlite::{params, Connection};

pub const SINCE: &str = "restore:notice_cutoff_ms";
pub const UNTIL: &str = "restore:notice_hold_until_ms";

/// When the last restore was first taken over. Repeating a start that was cut
/// off doesn't move it.
pub fn taken_over_at(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT CAST(value AS INTEGER) FROM context_store_meta WHERE key = ?1",
        [SINCE],
        |row| row.get(0),
    )
}

/// If the hold is still active, the time that separates old notices from new.
/// An empty end time means there was no regular slot to wait for.
pub fn held_before(conn: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT (SELECT CAST(value AS INTEGER) FROM context_store_meta WHERE key = ?1
                  AND EXISTS (SELECT 1 FROM context_store_meta WHERE key = ?2
                    AND (value = '' OR CAST(value AS INTEGER) > ?3)))",
        params![SINCE, UNTIL, now],
        |row| row.get(0),
    )
}
