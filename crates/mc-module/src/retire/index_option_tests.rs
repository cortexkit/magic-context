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

/// Seed `dir`'s store with `seed`, then cut a delete of [`GONE`] after each
/// of its commits in turn, until a delete runs to its end, and check each
/// cut as the module docs say. Returns how many cuts ran and how many
/// commits the delete has, and prints where the time went.
fn cut_after_each_commit(seed: impl Fn(&Connection)) -> (usize, usize) {
    // A fixed clock for the write loop: batches grow by the bound alone, so
    // every run makes the same commits whatever the machine's speed.
    let _clock = crate::move_in::tests::writer::fixed_clock(
        crate::move_in::tests::writer::Clock::Continue,
        1,
    );
    let base = tempfile::tempdir().unwrap();
    {
        let conn = store(base.path());
        seed(&conn);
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
    let mut commits = 0;
    let mut spent = CutTimes::default();
    for k in 1..2000 {
        let at = std::time::Instant::now();
        let dir = tempfile::tempdir().unwrap();
        copy(dir.path());
        spent.copy += at.elapsed();
        let at = std::time::Instant::now();
        let mut conn = open(dir.path());
        spent.open += at.elapsed();
        let at = std::time::Instant::now();
        interrupt::after(k);
        let cut = delete_session(&mut conn, everything(HARNESS, GONE));
        interrupt::clear();
        spent.cut += at.elapsed();
        if cut.is_ok() {
            commits = k;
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
        // The restart: every file handle of the cut process is closed, and
        // the delete runs again on a fresh connection.
        let at = std::time::Instant::now();
        drop(conn);
        let mut again = open(dir.path());
        spent.open += at.elapsed();
        let at = std::time::Instant::now();
        delete_session(&mut again, everything(HARNESS, GONE)).unwrap();
        spent.resume += at.elapsed();
        let at = std::time::Instant::now();
        let option_after = index_option(&again);
        let same = comparable(&again) == reference;
        spent.compare += at.elapsed();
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
    assert!(problems.is_empty(), "{problems:#?}");
    spent.print("index_option_tests", cuts);
    (cuts, commits)
}

/// Where a cut-at-every-commit test spends its time, summed over its cuts.
#[derive(Default)]
pub(crate) struct CutTimes {
    /// Copying the seeded store for the cut.
    pub(crate) copy: Duration,
    /// Opening it, and opening it again after the cut (the restart).
    pub(crate) open: Duration,
    /// The delete that is cut.
    pub(crate) cut: Duration,
    /// The delete run again to its end.
    pub(crate) resume: Duration,
    /// Reading the store's rows to compare them with the reference.
    pub(crate) compare: Duration,
}

impl CutTimes {
    pub(crate) fn print(&self, test: &str, cuts: usize) {
        eprintln!(
            "{test}: {cuts} cuts; copy {:?}, open {:?}, cut delete {:?}, resumed delete {:?}, compare {:?}",
            self.copy, self.open, self.cut, self.resume, self.compare
        );
    }
}
/// A small chat (two summaries, a few tags, three messages) cut after every
/// one of its commits: each cut ends with the cut connection closed and the
/// delete run again on a new one, which is where Windows, with its own file
/// handles and locks, could differ.
#[test]
fn every_cut_of_a_small_chat_resumes_on_a_fresh_connection() {
    let (cuts, commits) = cut_after_each_commit(|conn| {
        assert!(seed_session(conn, GONE, HARNESS, 1).is_empty());
        assert!(seed_session(conn, OTHER, HARNESS, 1).is_empty());
        seed_messages(conn, GONE, "pi2", 3);
    });
    assert!(cuts > 10, "{cuts}");
    assert_eq!(cuts + 1, commits, "every cut ran");
}

/// A larger chat (thirty messages under a second harness besides its other
/// rows) cut after each of its commits.
#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end() {
    let (cuts, commits) = cut_after_each_commit(|conn| {
        assert!(seed_session(conn, GONE, HARNESS, 2).is_empty());
        assert!(seed_session(conn, OTHER, HARNESS, 2).is_empty());
        seed_messages(conn, GONE, "pi2", 30);
    });
    assert!(cuts > 10, "{cuts}");
    assert_eq!(cuts + 1, commits, "every cut ran");
}
