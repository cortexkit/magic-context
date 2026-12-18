//! How the delete's batches bound one write transaction. Each batch stops
//! adding rows once the mover's window (about 18 ms) has passed, after at
//! least one row, and the next batch's row count is set from the last
//! one's measured hold: scaled to aim at 20 ms, so a transaction that ran
//! long makes the next one much smaller, and at most doubled after a short
//! one ([`crate::move_batches::Writer::grouped`]).

use std::time::Duration;

use rusqlite::Connection;

use crate::move_batches::Writer;

// The test holds a real transaction open to drive the next batch size because
// the writer does not accept a controlled timing sample at its feedback boundary.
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

/// A table without rowids (here the chunks of a chat's metadata, whose
/// bodies can be large) is deleted under the same adaptive bound: its first
/// transaction deletes one row, not a whole chunk of them, and the longest
/// transaction is reported with its step, its rows and whether it was its
/// step's first.
#[test]
fn a_table_without_rowids_starts_at_one_row_and_its_longest_transaction_is_named() {
    use crate::move_in::tests::writer::{fixed_clock, Clock};
    use crate::retire::delete::delete_session;
    use crate::retire::tests::fixture_tests::{everything, store, GONE, HARNESS};

    let run = |chunks: i64| {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO session_meta_chunks (session_id, column_name, chunk, body)
             SELECT ?1, 'notes', printf('%04d', i), zeroblob(64) FROM n WHERE ?2 > 0",
            rusqlite::params![GONE, chunks],
        )
        .unwrap();
        let _clock = fixed_clock(Clock::Continue, 1);
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap()
    };
    let base = run(0);
    let removed = run(100);
    // The chunks in 7 transactions (1, 2, 4, 8, 16, 32, then the last 37),
    // and the revision row their trigger wrote, in one; without chunks the
    // step still makes its one transaction that finds none.
    assert_eq!(removed.rows - base.rows, 101);
    assert_eq!(
        removed.transactions - base.transactions,
        7,
        "{} transactions, {} without the chunks",
        removed.transactions,
        base.transactions
    );
    assert!(!removed.longest_phase.is_empty());
    // Which transaction is longest is real time, so on a loaded machine it can
    // be a step that found no rows. Its rows never exceed the largest batch
    // (37); the_longest_transaction_is_recorded_with_its_step_rows_and_batch
    // checks the record itself with fixed durations.
    assert!(removed.longest_rows <= 37, "{}", removed.longest_rows);
}

/// The longest transaction is recorded with its step, its rows and whether
/// it was its step's first; a shorter one later does not replace it.
#[test]
fn the_longest_transaction_is_recorded_with_its_step_rows_and_batch() {
    let mut removed = crate::retire::delete::Removed::default();
    removed.held("retire/tags", Duration::from_millis(10), 5, true);
    removed.held(
        "retire/session_meta_chunks",
        Duration::from_millis(30),
        1,
        true,
    );
    removed.held(
        "retire/session_meta_chunks",
        Duration::from_millis(20),
        2,
        false,
    );
    assert_eq!(removed.transactions, 3);
    assert_eq!(removed.longest, Duration::from_millis(30));
    assert_eq!(removed.longest_phase, "retire/session_meta_chunks");
    assert_eq!(removed.longest_rows, 1);
    assert!(removed.longest_first);
}
