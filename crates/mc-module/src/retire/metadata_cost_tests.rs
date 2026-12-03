use std::time::Instant;

use super::fixture_tests::{everything, seed_messages, store, GONE, HARNESS};

#[test]
#[ignore = "delete with 5,000 messages in a store holding 64,364 metadata records"]
fn measure_retire_metadata_lock_hold() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = store(dir.path());
    seed_messages(&conn, GONE, HARNESS, 5000);
    conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<50000)
         INSERT INTO schema_migrations_meta SELECT 'retrospective_activity:unrelated-' || n, '1760000000000' FROM seq;
         WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<9364)
         INSERT INTO schema_migrations_meta SELECT 'chunk_embed_windows:' || (100000+n), '[{\"source\":\"digest\",\"windows\":\"digest\"}]' FROM seq;",
    ).unwrap();
    conn.execute(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<5000)
         INSERT INTO schema_migrations_meta SELECT 'message_index_skip:' || json_array(?1, 'm' || n),
         json_object('ordinal', n, 'reason','oversized','bytes',96000,'contentHash','fixture-digest','complete',json('true')) FROM seq",
        [GONE],
    ).unwrap();
    let size: i64 = conn.query_row("SELECT (SELECT page_count FROM pragma_page_count) * (SELECT page_size FROM pragma_page_size)", [], |row| row.get(0)).unwrap();
    let records: i64 = conn
        .query_row("SELECT count(*) FROM schema_migrations_meta", [], |row| {
            row.get(0)
        })
        .unwrap();
    let start = Instant::now();
    let deleted =
        crate::retire::delete::delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    eprintln!("delete: 5,000 messages, {records} metadata records, {size} bytes, wall {:?}, longest {:?} ({}), {} transactions, {} rows", start.elapsed(), deleted.longest, deleted.longest_phase, deleted.transactions, deleted.rows);
    assert!(deleted.rows >= 5000);
}
