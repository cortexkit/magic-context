use rusqlite::{params, Connection};

const SINCE: &str = "restore:notice_cutoff_ms";
const UNTIL: &str = "restore:notice_hold_until_ms";

pub(super) fn hold(conn: &Connection, now: i64) -> rusqlite::Result<()> {
    let until: Option<i64> = conn.query_row(
        "SELECT MIN(next_due_at) FROM dream_schedules
           WHERE schedule != '' AND next_due_at > ?1",
        [now],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2), (?3, ?4)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![
            SINCE,
            now.to_string(),
            UNTIL,
            until.map_or_else(String::new, |time| time.to_string())
        ],
    )?;
    Ok(())
}

/// If the hold is still active, the time that separates old notices from new.
/// An empty end time means there was no regular slot to wait for.
pub(crate) fn held_before(conn: &Connection, now: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT (SELECT CAST(value AS INTEGER) FROM context_store_meta WHERE key = ?1
                  AND EXISTS (SELECT 1 FROM context_store_meta WHERE key = ?2
                    AND (value = '' OR CAST(value AS INTEGER) > ?3)))",
        params![SINCE, UNTIL, now],
        |row| row.get(0),
    )
}
