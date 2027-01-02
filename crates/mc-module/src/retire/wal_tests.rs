//! After a delete, each store's write-ahead log is emptied without waiting
//! for any lock (`retire::wal`): the log's older versions of the deleted
//! chat's pages go, a reader makes the try return busy, and a writer on
//! another connection can keep writing while resets run.

use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{everything, seed_session, store, GONE, HARNESS, OTHER};
use super::support_tests::{complete, keep_state, opened, Listed, TestHost};
use crate::retire::delete::delete_session;
use crate::retire::wal::{
    checkpoint_test::{self, Checkpoint},
    try_again, try_reset, Reset, APART, ATTEMPTS,
};
use crate::retire::{Retire, REPEAT_AFTER};

const SECRET: &str = "zqwalchattextzq";

fn occurrences(path: &std::path::Path, needle: &str) -> usize {
    std::fs::read(path)
        .map(|bytes| {
            bytes
                .windows(needle.len())
                .filter(|window| *window == needle.as_bytes())
                .count()
        })
        .unwrap_or(0)
}

/// A context store in WAL mode with an empty log, then 40 summaries of the
/// chat written into the log.
fn logged_summaries(dir: &std::path::Path) -> Connection {
    let conn = store(dir);
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    for sequence in 0..40 {
        conn.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, title, content, created_at)
             VALUES (?1, ?2, ?3, 1, 2, 'title', ?4, 1)",
            params![GONE, HARNESS, sequence, format!("{SECRET} summary {sequence} {}", "s ".repeat(200))],
        )
        .unwrap();
    }
    conn
}

/// The log keeps the chat's summaries after the delete; a successful reset
/// leaves no copy in it, and the connection's busy timeout is its own again.
#[test]
fn a_successful_reset_leaves_no_copy_of_the_chat_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let wal = dir.path().join("context.db-wal");
    let mut conn = logged_summaries(dir.path());
    let waits = |conn: &Connection| -> i64 {
        conn.pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap()
    };
    let before = waits(&conn);
    assert!(before > 0);
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert!(occurrences(&wal, SECRET) > 0, "the log kept no copy");
    assert_eq!(try_reset(&conn).unwrap(), Reset::Done);
    assert_eq!(occurrences(&wal, SECRET), 0);
    assert_eq!(waits(&conn), before);
}

/// A reader that is still open at the first try can be gone at a later one.
#[test]
fn the_tries_after_an_erasure_end_with_the_first_that_empties_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let wal = dir.path().join("context.db-wal");
    let _conn = logged_summaries(dir.path());
    let reader = Connection::open(&path).unwrap();
    let read = |reader: &Connection| {
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM compartments", [], |row| row.get(0))
            .unwrap();
    };

    read(&reader);
    let mut waits = 0;
    assert!(!try_again(&path, || waits += 1));
    assert_eq!(waits, ATTEMPTS - 1);
    assert!(occurrences(&wal, SECRET) > 0);

    waits = 0;
    assert!(try_again(&path, || {
        waits += 1;
        if waits == 1 {
            reader.execute_batch("COMMIT").unwrap();
        }
    }));
    assert_eq!(waits, 1);
    assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
}

/// With no other connection, the nonblocking checkpoint copies the whole
/// log before the checkpoint that excludes writers runs.
#[test]
fn passive_checkpoint_copies_all_frames_before_truncate() {
    const FRAMES: i64 = 512;
    let dir = tempfile::tempdir().unwrap();
    let conn = Connection::open(dir.path().join("context.db")).unwrap();
    conn.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE written (id INTEGER PRIMARY KEY);
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    // These small rows fit on one page. Each autocommit insert adds one
    // version of that page to the log, without any automatic checkpoint.
    for id in 1..=FRAMES {
        conn.execute("INSERT INTO written VALUES (?1)", [id])
            .unwrap();
    }

    checkpoint_test::start();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Done);
    let trace = checkpoint_test::take();
    // TRUNCATE returns zero counts after a successful reset even when it
    // copied pages. The preceding PASSIVE reply shows that it left no work.
    assert_eq!(
        trace,
        [
            Checkpoint {
                mode: "PASSIVE",
                busy_timeout: 0,
                counts: Some((0, FRAMES, FRAMES)),
            },
            Checkpoint {
                mode: "TRUNCATE",
                busy_timeout: 0,
                counts: Some((0, 0, 0)),
            },
        ],
        "PASSIVE must copy all {FRAMES} frames before TRUNCATE excludes the writer"
    );
    // Keep SQLite's connection open so closing the last handle cannot empty
    // the log for us. Reading metadata does not open a second SQLite reader.
    let wal = dir.path().join("context.db-wal");
    assert_eq!(std::fs::metadata(wal).unwrap().len(), 0);
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM written", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, FRAMES);
}

/// A reader in a read transaction makes the reset return busy. The
/// checkpoints use a zero busy timeout, then the original timeout is restored.
#[test]
fn a_reader_makes_the_try_return_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let conn = logged_summaries(dir.path());
    conn.busy_timeout(Duration::from_secs(60)).unwrap();
    let reader = Connection::open(dir.path().join("context.db")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM compartments", [], |row| row.get(0))
        .unwrap();
    checkpoint_test::start();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Busy);
    let trace = checkpoint_test::take();
    assert_eq!(
        trace
            .iter()
            .map(|checkpoint| (checkpoint.mode, checkpoint.busy_timeout))
            .collect::<Vec<_>>(),
        [("PASSIVE", 0), ("TRUNCATE", 0)]
    );
    let waits: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert_eq!(waits, 60_000);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Done);
}

/// Writes and resets on separate connections both succeed. Disk and scheduler
/// speed can change the duration without changing that outcome; the test
/// [`passive_checkpoint_copies_all_frames_before_truncate`] checks how much
/// copying is left when the reset excludes writers.
#[test]
fn writes_succeed_and_resets_complete_on_separate_connections() {
    const WRITES: i64 = 50;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = logged_summaries(dir.path());
    let (progress, ready) = mpsc::sync_channel(0);
    let (resume, last_write) = mpsc::sync_channel(0);
    let writer = std::thread::spawn(move || {
        let other = Connection::open(path).unwrap();
        other.busy_timeout(Duration::from_secs(5)).unwrap();
        let started = Instant::now();
        let mut failed = 0;
        for n in 1..=WRITES {
            let wrote = other.execute(
                "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
                 VALUES ('ses_busy', 'pi', ?1, 'message', ?2, 1)",
                params![format!("m{n}"), n],
            );
            if wrote.is_err() {
                failed += 1;
            }
            if n < WRITES {
                progress.send(n).unwrap();
            }
            if n == WRITES - 1 {
                // Give one reset a gap between writes even if every reset
                // that raced a write found the log busy.
                last_write.recv().unwrap();
            }
        }
        (started.elapsed(), failed)
    });
    let (mut done_during, mut busy, mut resets) = (0u64, 0u64, 0u64);
    // Pace the attempts by writer progress instead of spinning for a lock.
    // The writer can start its next write while a reset runs, except for the
    // last write, which keeps all the resets inside the writing run.
    for n in ready {
        resets += 1;
        match try_reset(&conn).unwrap() {
            Reset::Done => done_during += 1,
            Reset::Busy => busy += 1,
            Reset::NoLog => panic!("the store keeps a log"),
        }
        if n == WRITES - 1 {
            resume.send(()).unwrap();
        }
    }
    let (during, failed) = writer.join().unwrap();
    eprintln!(
        "log resets: {resets} tried, {done_during} done while writing, {busy} busy; {WRITES} writes took {during:?} during the resets"
    );
    assert_eq!(failed, 0);
    assert!(
        done_during > 0,
        "no reset emptied the log while the writes went on ({busy} busy of {resets})"
    );
}

/// A round deletes the chat while a reader holds a read transaction on the
/// context store: the chat is still reported deleted, the reset is tried
/// three times without waiting for the reader, and the giving up is logged
/// with its reason.
#[tokio::test(start_paused = true)]
async fn a_reader_during_the_round_does_not_hold_up_the_delete() {
    let dir = tempfile::tempdir().unwrap();
    let conn = logged_summaries(dir.path());
    assert!(seed_session(&conn, OTHER, HARNESS, 1).is_empty());
    let host = Arc::new(TestHost::new(conn, dir.path()));
    keep_state(&host.store, &SessionRef::new("thalamus", HARNESS, GONE));
    let reader = Connection::open(dir.path().join("context.db")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM compartments", [], |row| row.get(0))
        .unwrap();
    let listed = Listed::with([complete(
        vec![opened("agent-retired", "agent-retired", HARNESS, GONE)],
        true,
    )]);
    let retire = Retire::new(listed, Arc::clone(&host));
    let log = crate::test_log::capture();
    checkpoint_test::start();
    let clock = tokio::time::Instant::now();
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
    let trace = checkpoint_test::take();
    assert!(trace.iter().all(|checkpoint| checkpoint.busy_timeout == 0));
    assert_eq!(
        trace
            .iter()
            .filter(|checkpoint| {
                checkpoint.mode == "TRUNCATE"
                    && checkpoint.counts.is_none_or(|(busy, _, _)| busy != 0)
            })
            .count(),
        ATTEMPTS,
        "expected three blocked resets: {trace:?}"
    );
    let state: String = host
        .conn
        .lock()
        .unwrap()
        .query_row(
            "SELECT state FROM retire_chats WHERE session = ?1",
            [GONE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "deleted");
    let text = log.text();
    assert!(
        text.contains("could not be emptied after a delete")
            && text.contains("store=context")
            && text.contains("a reader or writer was using the log"),
        "{text}"
    );
    assert!(text.contains("deleted a retired agent's chat data for one chat"));
    // The retries must give the runtime time to do other work. Paused
    // Tokio time advances for async timers, not for blocking sleeps.
    let between = APART * (ATTEMPTS as u32 - 1);
    assert!(clock.elapsed() >= REPEAT_AFTER + between);
    reader.execute_batch("COMMIT").unwrap();
}
