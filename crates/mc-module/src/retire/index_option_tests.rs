//! A delete cut off after each of its commits in turn: the connection's
//! `secure_delete` is back to its earlier value after the error, the
//! search index's stored `secure-delete` option is off after the error and
//! after the delete run again (also when the run again finds the index
//! step already done while a crash had left the option on), a full-text row
//! and its map row never come apart, and the delete run again on a fresh
//! connection (a restart) reaches the same end as one never cut off.

use std::time::Duration;

use rusqlite::Connection;

use super::fixture_tests::{
    dump_without_retire, everything, seed_messages, seed_session, store, GONE, HARNESS, OTHER,
};
use crate::retire::delete::{delete_session, interrupt};

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// The search index's stored `secure-delete` option: `None` when never set.
fn index_option(conn: &Connection) -> Option<i64> {
    conn.query_row(
        "SELECT CAST(v AS INTEGER) FROM message_history_fts_config WHERE k = 'secure-delete'",
        [],
        |row| row.get(0),
    )
    .ok()
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end() {
    let base = tempfile::tempdir().unwrap();
    {
        let conn = store(base.path());
        assert!(seed_session(&conn, GONE, HARNESS, 2).is_empty());
        assert!(seed_session(&conn, OTHER, HARNESS, 2).is_empty());
        seed_messages(&conn, GONE, "pi2", 30);
        conn.execute(
            "INSERT OR REPLACE INTO message_fts_rowid_map_backfill_state (id, watermark_rowid, completed, updated_at) VALUES (1, 0, 1, 0)",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    let copy = |into: &std::path::Path| {
        for name in ["context.db", "context.db-wal", "context.db-shm"] {
            let from = base.path().join(name);
            if from.exists() {
                std::fs::copy(&from, into.join(name)).unwrap();
            }
        }
    };
    let open = |dir: &std::path::Path| {
        let conn = Connection::open(dir.join("context.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn
    };
    // The index's stored settings differ by whether the option was ever
    // set, which says nothing about the chat's rows.
    let comparable = |conn: &Connection| {
        let mut dump = dump_without_retire(conn);
        dump.remove("message_history_fts_config");
        dump
    };
    let reference = {
        let dir = tempfile::tempdir().unwrap();
        copy(dir.path());
        let mut conn = open(dir.path());
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        assert_ne!(index_option(&conn), Some(1));
        comparable(&conn)
    };
    let mut cuts = 0;
    let mut problems = Vec::new();
    for k in 1..2000 {
        let dir = tempfile::tempdir().unwrap();
        copy(dir.path());
        let mut conn = open(dir.path());
        interrupt::after(k);
        let cut = delete_session(&mut conn, everything(HARNESS, GONE));
        interrupt::clear();
        if cut.is_ok() {
            break;
        }
        cuts += 1;
        let pragma: i64 = conn
            .pragma_query_value(None, "secure_delete", |row| row.get(0))
            .unwrap();
        let option_at_cut = index_option(&conn);
        let unpaired = count(
            &conn,
            &format!(
                "SELECT (SELECT count(*) FROM message_fts_rowid_map m WHERE m.session_id = '{GONE}'
                           AND NOT EXISTS (SELECT 1 FROM message_history_fts f WHERE f.rowid = m.fts_rowid))
                      + (SELECT count(*) FROM message_history_fts f WHERE f.session_id = '{GONE}'
                           AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map m WHERE m.fts_rowid = f.rowid))"
            ),
        );
        // A process killed here instead of failing would leave the option
        // as the index step had it, on: set it so, and the delete run again
        // must still turn it off, also when no index row is left.
        conn.execute(
            "INSERT INTO message_history_fts(message_history_fts, rank) VALUES ('secure-delete', 1)",
            [],
        )
        .unwrap();
        drop(conn);
        let mut again = open(dir.path());
        delete_session(&mut again, everything(HARNESS, GONE)).unwrap();
        let option_after = index_option(&again);
        let same = comparable(&again) == reference;
        if pragma != 0
            || option_at_cut == Some(1)
            || option_after == Some(1)
            || unpaired != 0
            || !same
        {
            problems.push(format!(
                "cut {k}: secure_delete={pragma} index option at the cut {option_at_cut:?} after {option_after:?} unpaired={unpaired} same_end={same}"
            ));
        }
    }
    assert!(cuts > 10, "{cuts}");
    assert!(problems.is_empty(), "{problems:#?}");
}
