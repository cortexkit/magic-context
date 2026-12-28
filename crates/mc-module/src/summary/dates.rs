//! Times from the transcript and the message search index used to date summaries.

use rusqlite::{params, Connection, OptionalExtension};

#[allow(unused_imports)]
pub(crate) use mc_db::summary_dates::TimedMessages;
pub(crate) use mc_db::summary_dates::{
    search_time_near, search_times, summary_times, utc_day, Near, StoredTimes,
};

/// The timed message `near` asks for among the times a session saved for the
/// messages its transcript index let go (`app_read_message_index` in
/// `sessions.db`), as its number and time, in one indexed query.
pub(crate) fn saved_time_near(
    conn: &Connection,
    (runner, harness, session): (&str, &str, &str),
    near: Near,
) -> Option<(i64, u64)> {
    let sql = if near.newest {
        "SELECT ordinal, at_ms FROM app_read_message_index
          WHERE runner = ?1 AND harness = ?2 AND session = ?3
            AND ordinal BETWEEN ?4 AND ?5 AND at_ms > 0
          ORDER BY ordinal DESC LIMIT 1"
    } else {
        "SELECT ordinal, at_ms FROM app_read_message_index
          WHERE runner = ?1 AND harness = ?2 AND session = ?3
            AND ordinal BETWEEN ?4 AND ?5 AND at_ms > 0
          ORDER BY ordinal ASC LIMIT 1"
    };
    conn.prepare_cached(sql)
        .and_then(|mut statement| {
            statement
                .query_row(
                    params![runner, harness, session, near.low, near.high],
                    |row| Ok((row.get(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
        })
        .ok()
        .flatten()
        .and_then(|(number, at)| Some((number, u64::try_from(at).ok()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_saved_time_is_read_for_the_session_only() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE app_read_message_index (
                runner TEXT NOT NULL, harness TEXT NOT NULL, session TEXT NOT NULL,
                message_id TEXT NOT NULL, ordinal INTEGER NOT NULL, at_ms INTEGER NOT NULL,
                PRIMARY KEY (runner, harness, session, message_id));
             INSERT INTO app_read_message_index VALUES
                ('r', 'h', 's', 'm1', 1, 100), ('r', 'h', 's', 'm3', 3, 0),
                ('r', 'h', 's', 'm4', 4, 400), ('r', 'h', 'other', 'm2', 2, 200),
                ('other', 'h', 's', 'x2', 2, 222);",
        )
        .unwrap();
        let near = |near: Near| saved_time_near(&conn, ("r", "h", "s"), near);
        assert_eq!(near(Near::first_in(2, 4)), Some((4, 400)));
        assert_eq!(near(Near::last_in(1, 3)), Some((1, 100)));
        assert_eq!(near(Near::last_before(4)), Some((1, 100)));
        assert_eq!(near(Near::first_after(1)), Some((4, 400)));
        assert_eq!(near(Near::first_after(4)), None);
    }
}
