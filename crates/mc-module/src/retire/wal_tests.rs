//! After a delete, each store's write-ahead log is emptied without waiting
//! for any lock (`retire::wal`): the log's older versions of the deleted
//! chat's pages go, a reader makes the try return at once, and a writer on
//! another connection is not held up by it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::read::SessionRef;
use rusqlite::{params, Connection};

use super::fixture_tests::{everything, seed_session, store, GONE, HARNESS, OTHER};
use super::support_tests::{complete, keep_state, opened, Listed, TestHost};
use crate::retire::delete::delete_session;
use crate::retire::wal::{try_reset, Reset};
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
    delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
    assert!(occurrences(&wal, SECRET) > 0, "the log kept no copy");
    assert_eq!(try_reset(&conn).unwrap(), Reset::Done);
    assert_eq!(occurrences(&wal, SECRET), 0);
    let waits: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert_eq!(waits, 5_000);
}

/// A reader in a read transaction: the try returns as busy without waiting
/// for the reader, and the connection's busy timeout is its own again. The
/// connection's own timeout is set to a minute, so a try that waited would
/// take that minute: the check is against half of it, not against a wall
/// time that depends on the machine.
#[test]
fn a_reader_makes_the_try_return_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let conn = logged_summaries(dir.path());
    let own = Duration::from_secs(60);
    conn.busy_timeout(own).unwrap();
    let reader = Connection::open(dir.path().join("context.db")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM compartments", [], |row| row.get(0))
        .unwrap();
    let started = Instant::now();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Busy);
    assert!(started.elapsed() < own / 2, "{:?}", started.elapsed());
    let waits: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert_eq!(waits, 60_000);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Done);
}

/// How many writes the other writer makes in [`a_writer_on_another_connection_is_not_held_up`].
const WRITES: u64 = 50;

/// Make [`WRITES`] one-row writes on a connection of its own to the store at
/// `path`, a millisecond apart, numbered from `first`: how long they took
/// in all, and how many failed.
fn writes(path: &std::path::Path, first: u64) -> (Duration, u64) {
    let other = Connection::open(path).unwrap();
    other.busy_timeout(Duration::from_secs(5)).unwrap();
    let started = Instant::now();
    let mut failed = 0;
    for n in first..first + WRITES {
        let wrote = other.execute(
            "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             VALUES ('ses_busy', 'pi', ?1, 'message', ?2, 1)",
            params![format!("m{n}"), n as i64],
        );
        if wrote.is_err() {
            failed += 1;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    (started.elapsed(), failed)
}

/// A writer on another connection makes a fixed number of writes while the
/// log is reset again and again until the writer is done. No write fails,
/// and at least one reset empties the log while the writes go on (else the
/// test would prove nothing). Whether the writer is held up is judged
/// against itself: the same writes with no reset running give a control
/// time, and the writes during the resets may take at most ten times as
/// long. A ratio and not a wall time, because CI machines differ in speed
/// by far more than that, while a reset that kept writers out across its
/// copy of the log would hold up every write it overlaps.
// The test compares real write durations because SQLite does not signal when
// the active checkpoint overlaps a write on the independent connection.
#[test]
fn a_writer_on_another_connection_is_not_held_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = logged_summaries(dir.path());
    let (control, failed) = writes(&path, 0);
    assert_eq!(failed, 0);
    let finished = Arc::new(AtomicBool::new(false));
    let writer = {
        let (path, finished) = (path.clone(), Arc::clone(&finished));
        std::thread::spawn(move || {
            let result = writes(&path, WRITES);
            finished.store(true, Ordering::SeqCst);
            result
        })
    };
    let (mut done_during, mut busy, mut resets) = (0u64, 0u64, 0u64);
    while !finished.load(Ordering::SeqCst) {
        resets += 1;
        assert!(
            resets < 100_000,
            "the writer did not finish its {WRITES} writes within 100,000 resets"
        );
        match try_reset(&conn).unwrap() {
            Reset::Done if !finished.load(Ordering::SeqCst) => done_during += 1,
            Reset::Done => {}
            Reset::Busy => busy += 1,
            Reset::NoLog => panic!("the store keeps a log"),
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let (during, failed) = writer.join().unwrap();
    eprintln!(
        "log resets: {resets} tried, {done_during} done while writing, {busy} busy; {WRITES} writes took {during:?} during the resets and {control:?} without"
    );
    assert_eq!(failed, 0);
    assert!(
        done_during > 0,
        "no reset emptied the log while the writes went on ({busy} busy of {resets})"
    );
    assert!(
        during <= control * 10,
        "the writes took {during:?} during the resets, {control:?} without"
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
    let started = Instant::now();
    let clock = tokio::time::Instant::now();
    retire.check().await;
    tokio::time::advance(REPEAT_AFTER).await;
    retire.check().await;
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
    // Three tries ten seconds apart on the test clock. A round that waited
    // for the reader in real time would take the 20 s between the tries;
    // that, not a machine-dependent wall time, is the bound.
    let between = crate::retire::wal::APART * (crate::retire::wal::ATTEMPTS as u32 - 1);
    assert!(clock.elapsed() >= REPEAT_AFTER + between);
    assert!(started.elapsed() < between, "{:?}", started.elapsed());
    reader.execute_batch("COMMIT").unwrap();
}
