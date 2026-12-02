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

/// A reader in a read transaction: the try returns at once as busy, waiting
/// for nothing, and the connection's busy timeout is its own again.
#[test]
fn a_reader_makes_the_try_return_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let conn = logged_summaries(dir.path());
    let reader = Connection::open(dir.path().join("context.db")).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM compartments", [], |row| row.get(0))
        .unwrap();
    let started = Instant::now();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Busy);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    let waits: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert_eq!(waits, 5_000);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(try_reset(&conn).unwrap(), Reset::Done);
}

/// A writer on another connection writing every 2 ms while the log is reset
/// again and again: no write fails, and its longest wait for the lock stays
/// short (the reset copies what is left of the log, little after the copy
/// that needs no lock).
#[test]
fn a_writer_on_another_connection_is_not_held_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = logged_summaries(dir.path());
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (path, stop) = (path.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            let other = Connection::open(&path).unwrap();
            other.busy_timeout(Duration::from_secs(5)).unwrap();
            let (mut longest, mut writes, mut failed) = (Duration::ZERO, 0u64, 0u64);
            while !stop.load(Ordering::SeqCst) {
                let started = Instant::now();
                let wrote = other.execute(
                    "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
                     VALUES ('ses_busy', 'pi', ?1, 'message', ?2, 1)",
                    params![format!("m{writes}"), writes as i64],
                );
                longest = longest.max(started.elapsed());
                if wrote.is_err() {
                    failed += 1;
                }
                writes += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
            (longest, writes, failed)
        })
    };
    let (mut done, mut busy, mut slowest) = (0, 0, Duration::ZERO);
    for _ in 0..100 {
        let started = Instant::now();
        match try_reset(&conn).unwrap() {
            Reset::Done => done += 1,
            Reset::Busy => busy += 1,
            Reset::NoLog => panic!("the store keeps a log"),
        }
        slowest = slowest.max(started.elapsed());
        std::thread::sleep(Duration::from_millis(3));
    }
    stop.store(true, Ordering::SeqCst);
    let (longest, writes, failed) = writer.join().unwrap();
    eprintln!(
        "log resets: {done} done, {busy} busy, slowest {slowest:?}; the other writer: {writes} writes, {failed} failed, longest wait {longest:?}"
    );
    assert_eq!(failed, 0);
    assert!(writes > 20, "{writes}");
    assert!(longest < Duration::from_millis(250), "{longest:?}");
    assert!(slowest < Duration::from_millis(250), "{slowest:?}");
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
    // Three tries ten seconds apart on the test clock; real time is short.
    assert!(clock.elapsed() >= REPEAT_AFTER + Duration::from_secs(20));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    reader.execute_batch("COMMIT").unwrap();
}
