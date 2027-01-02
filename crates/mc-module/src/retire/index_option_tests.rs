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

/// Seed a store with `seed`, then cut a delete of [`GONE`] after each of
/// the commits in `cuts_to_run` (one shard of the delete's `pinned` cuts)
/// and check each cut as the module docs say. The delete must have exactly
/// `pinned` cuts. Returns how many cuts ran, and prints where the time went.
fn cut_after_each_commit(
    seed: impl Fn(&Connection),
    test: &str,
    pinned: usize,
    cuts_to_run: std::ops::Range<usize>,
) -> usize {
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
        conn.busy_timeout(Duration::from_secs(120)).unwrap();
        conn
    };
    // The index's stored settings differ by whether the option was ever
    // set, which says nothing about the chat's rows.
    let comparable = |conn: &Connection| {
        let mut dump = dump_without_retire(conn);
        dump.remove("message_history_fts_config");
        dump
    };
    let (reference, transactions) = {
        let dir = tempfile::tempdir().unwrap();
        copy(dir.path());
        let mut conn = open(dir.path());
        let removed = delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        assert_ne!(index_option(&conn), Some(1));
        (comparable(&conn), removed.transactions)
    };
    assert_cut_count(test, transactions, pinned);
    assert!(
        cuts_to_run.end <= transactions + 1,
        "{cuts_to_run:?} of {transactions}"
    );
    // The last shard also runs the delete cut after one commit more than it
    // has cuts: that one must run to its end, which proves the pinned count
    // is every cut there is.
    let last_shard = cuts_to_run.end == pinned + 1;
    let mut cuts = 0;
    let mut problems = Vec::new();
    let mut spent = CutTimes::default();
    let last = if last_shard {
        cuts_to_run.end
    } else {
        cuts_to_run.end - 1
    };
    let ks = cuts_to_run.start..=last;
    for k in ks {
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
            if !(last_shard && k == pinned + 1) {
                problems.push(format!("cut {k}: the delete ran to its end"));
            }
            break;
        }
        if last_shard && k == pinned + 1 {
            problems.push(format!(
                "cut {k}: the delete has more cuts than the {pinned} pinned"
            ));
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
    spent.print(test, cuts);
    cuts
}

/// The number of shards a cut-at-every-commit test is split into, so that
/// each shard runs well within the per-test time limit of the slowest CI
/// runner.
pub(crate) const SHARDS: usize = 10;

/// The cuts of shard `shard` (1-based) of [`SHARDS`], for a test whose cuts
/// are numbered `1..=cuts`: consecutive ranges of nearly equal size that
/// together are every cut once.
pub(crate) fn shard_cuts(cuts: usize, shard: usize) -> std::ops::Range<usize> {
    shard_cuts_of(cuts, SHARDS, shard)
}

/// [`shard_cuts`] for a test split into `shards` shards.
pub(crate) fn shard_cuts_of(cuts: usize, shards: usize, shard: usize) -> std::ops::Range<usize> {
    assert!((1..=shards).contains(&shard), "shard {shard} of {shards}");
    let start = (shard - 1) * cuts / shards + 1;
    let end = shard * cuts / shards + 1;
    start..end
}

/// A sharded test's cut count is pinned: a commit added to the delete or
/// taken from it changes the count, and every shard fails until the pinned
/// count is updated, so no commit point goes untested and no shard runs
/// cuts past the end.
pub(crate) fn assert_cut_count(test: &str, found: usize, pinned: usize) {
    assert_eq!(
        found, pinned,
        "{test}: the delete now has {found} cuts, the shards are sized for {pinned}; update the pinned count"
    );
}

#[test]
fn the_shards_cover_every_cut_once() {
    for shards in [SHARDS, SMALL_CHAT_SHARDS] {
        for cuts in [1, 2, 3, 72, 104, 107, 110] {
            let all: Vec<usize> = (1..=shards)
                .flat_map(|shard| shard_cuts_of(cuts, shards, shard))
                .collect();
            assert_eq!(all, (1..=cuts).collect::<Vec<_>>(), "{cuts} in {shards}");
        }
    }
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

/// The cuts of the small chat's delete below, pinned ([`assert_cut_count`]),
/// and the shards it is split into.
const SMALL_CHAT_CUTS: usize = 72;
const SMALL_CHAT_SHARDS: usize = 5;

/// A small chat (two summaries, a few tags, three messages) cut after every
/// one of its commits: each cut ends with the cut connection closed and the
/// delete run again on a new one, which is where Windows, with its own file
/// handles and locks, could differ. The cuts of one shard.
fn small_chat_shard(shard: usize) {
    let range = shard_cuts_of(SMALL_CHAT_CUTS, SMALL_CHAT_SHARDS, shard);
    let cuts = cut_after_each_commit(
        |conn| {
            assert!(seed_session(conn, GONE, HARNESS, 1).is_empty());
            assert!(seed_session(conn, OTHER, HARNESS, 1).is_empty());
            seed_messages(conn, GONE, "pi2", 3);
        },
        "every_cut_of_a_small_chat_resumes_on_a_fresh_connection",
        SMALL_CHAT_CUTS,
        range.clone(),
    );
    assert_eq!(cuts, range.len(), "every cut of the shard ran");
}

#[test]
fn every_cut_of_a_small_chat_resumes_on_a_fresh_connection_1() {
    small_chat_shard(1);
}

#[test]
fn every_cut_of_a_small_chat_resumes_on_a_fresh_connection_2() {
    small_chat_shard(2);
}

#[test]
fn every_cut_of_a_small_chat_resumes_on_a_fresh_connection_3() {
    small_chat_shard(3);
}

#[test]
fn every_cut_of_a_small_chat_resumes_on_a_fresh_connection_4() {
    small_chat_shard(4);
}

#[test]
fn every_cut_of_a_small_chat_resumes_on_a_fresh_connection_5() {
    small_chat_shard(5);
}

/// The cuts of the larger chat's delete below, pinned ([`assert_cut_count`]).
const LARGE_CHAT_CUTS: usize = 104;

/// A larger chat (thirty messages under a second harness besides its other
/// rows) cut after each of its commits: the cuts of one shard.
fn large_chat_shard(shard: usize) {
    let range = shard_cuts(LARGE_CHAT_CUTS, shard);
    let cuts = cut_after_each_commit(
        |conn| {
            assert!(seed_session(conn, GONE, HARNESS, 2).is_empty());
            assert!(seed_session(conn, OTHER, HARNESS, 2).is_empty());
            seed_messages(conn, GONE, "pi2", 30);
        },
        "a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end",
        LARGE_CHAT_CUTS,
        range.clone(),
    );
    assert_eq!(cuts, range.len(), "every cut of the shard ran");
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_1() {
    large_chat_shard(1);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_2() {
    large_chat_shard(2);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_3() {
    large_chat_shard(3);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_4() {
    large_chat_shard(4);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_5() {
    large_chat_shard(5);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_6() {
    large_chat_shard(6);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_7() {
    large_chat_shard(7);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_8() {
    large_chat_shard(8);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_9() {
    large_chat_shard(9);
}

#[test]
fn a_delete_cut_after_each_commit_restores_both_settings_and_resumes_to_the_same_end_10() {
    large_chat_shard(10);
}
