use mc_db::restored_notices::{SINCE, UNTIL};
use rusqlite::{params, Connection};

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
