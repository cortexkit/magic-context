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
