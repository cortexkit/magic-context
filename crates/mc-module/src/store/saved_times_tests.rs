use super::*;
use mc_db::summary_dates::Near;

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
