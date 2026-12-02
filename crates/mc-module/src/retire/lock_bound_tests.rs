//! How the delete's batches bound one write transaction. Each batch stops
//! adding rows once the mover's window (about 18 ms) has passed, after at
//! least one row, and the next batch's row count is set from the last
//! one's measured hold: scaled to aim at 20 ms, so a transaction that ran
//! long makes the next one much smaller, and at most doubled after a short
//! one ([`crate::move_batches::Writer::grouped`]).

use std::time::Duration;

use rusqlite::Connection;

use crate::move_batches::Writer;

#[test]
fn a_long_write_transaction_shrinks_the_next_batch_and_short_ones_grow_it() {
    let mut conn = Connection::open_in_memory().unwrap();
    let mut writer = Writer::new(&mut conn).unwrap();
    assert_eq!(writer.limit("retire/probe"), 1);
    // Short transactions: the bound grows, at most doubling each time.
    for _ in 0..4 {
        let rows = writer.limit("retire/probe");
        writer.grouped("retire/probe", |_| Ok(rows)).unwrap();
        assert_eq!(writer.limit("retire/probe"), rows * 2);
    }
    assert_eq!(writer.limit("retire/probe"), 16);
    // One transaction holding the lock 120 ms for its 16 rows: the next
    // batch is cut to what fits 20 ms at that rate (16 x 20 / 120, so 2),
    // well under half.
    writer
        .grouped("retire/probe", |_| {
            std::thread::sleep(Duration::from_millis(120));
            Ok(16)
        })
        .unwrap();
    let after = writer.limit("retire/probe");
    assert!((1..=3).contains(&after), "{after}");
    writer.finish().unwrap();
}

/// Through the delete itself: with the time limit on one write transaction
/// (the mover's window, about 18 ms) held open by a fixed test clock, only
/// the adaptive bound limits a batch, which starts at one
/// row and at most doubles: 100 rows of one table take 7 transactions
/// (1, 2, 4, 8, 16, 32 and the last 37), not one.
#[test]
fn the_delete_batches_obey_the_adaptive_row_bound() {
    use crate::move_in::tests::writer::{fixed_clock, Clock};
    use crate::retire::delete::delete_session;
    use crate::retire::tests::fixture_tests::{everything, store, GONE, HARNESS};

    let transactions = |tags: i64| {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?3)
             INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             SELECT ?1, ?2, 'msg-' || i, 'message', i, 10 FROM n WHERE ?3 > 0",
            rusqlite::params![GONE, HARNESS, tags],
        )
        .unwrap();
        let _clock = fixed_clock(Clock::Continue, 1);
        let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        (removed.rows, removed.transactions)
    };
    let (none, base) = transactions(0);
    assert_eq!(none, 0);
    let (rows, with_tags) = transactions(100);
    // The tags, and the chat's `session_meta` row their trigger keeps.
    assert_eq!(rows, 101);
    assert_eq!(
        with_tags - base,
        8,
        "{with_tags} transactions, {base} without the tags: 7 for the tags, 1 for session_meta"
    );
}
