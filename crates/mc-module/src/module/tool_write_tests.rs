use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::json;
use tokio::sync::oneshot;

use super::memory_context_recording::{Fixture, Reply};
use super::{ModuleError, SessionRef};
use crate::context_db::WriteBegin;
use crate::embedding::circuit_tests::without_auto_advance;
use crate::tool_write::{Error, Wait, AT_PAUSE, TEST_BUDGET};

/// A separate SQLite connection keeps the lock until the test releases it.
struct HeldLock(Option<mpsc::Sender<()>>, Option<thread::JoinHandle<()>>);

impl HeldLock {
    fn new(path: &Path, lock: &'static str) -> Self {
        let path = path.to_owned();
        let (ready, locked) = mpsc::channel();
        let (release, held) = mpsc::channel();
        let thread = thread::spawn(move || {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(lock).unwrap();
            ready.send(()).unwrap();
            let _ = held.recv();
            conn.execute_batch("ROLLBACK").unwrap();
        });
        locked.recv_timeout(Duration::from_secs(60)).unwrap();
        Self(Some(release), Some(thread))
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        drop(self.0.take());
        if let Some(thread) = self.1.take() {
            let joined = thread.join();
            if !std::thread::panicking() {
                joined.unwrap();
            }
        }
    }
}

thread_local! {
    static WAITED_IN_SQLITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn first_pause() -> oneshot::Receiver<()> {
    let (at_pause, paused) = oneshot::channel();
    assert!(AT_PAUSE.replace(Some(at_pause)).is_none());
    paused
}

#[tokio::test(start_paused = true)]
async fn memory_write_that_met_a_lock_is_saved_once_when_it_is_released() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    let db = module.context_store().unwrap();
    let lock = HeldLock::new(&fixture.dir.path().join("context.db"), "BEGIN IMMEDIATE");
    without_auto_advance("memory write and its retry", async {
        let paused = first_pause();
        let write = fixture.write(&module);
        tokio::pin!(write);
        tokio::select! {
            answer = &mut write => panic!("write finished before the lock was released: {answer:?}"),
            pause = paused => pause.unwrap(),
        }
        drop(lock);
        assert!(write.await.unwrap().starts_with("Saved memory"));
    })
    .await;

    let (rows, seen) = db.with_connection(|conn| {
        conn.query_row(
            "SELECT count(*), coalesce(sum(seen_count), 0) FROM memories WHERE content = 'Use the test runner for checks.'",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap()
    });
    assert_eq!((rows, seen), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn note_write_reports_the_busy_store_at_its_deadline() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let db = module.context_store().unwrap();
    let _lock = HeldLock::new(&fixture.dir.path().join("context.db"), "BEGIN IMMEDIATE");
    let budget = Duration::from_millis(200);
    TEST_BUDGET.set(budget);
    let start = std::time::Instant::now();
    assert_eq!(
        module
            .tool(&fixture.route, "ctx_note", json!({"content": "Still waiting."}))
            .await,
        Err(ModuleError::Tool("The context store is busy right now; nothing was saved. You can try the same call again shortly.".into()))
    );
    assert!(start.elapsed() >= budget); // timing-ok: a slow machine only makes this wait longer
    assert_eq!(
        db.with_connection(|conn| conn
            .query_row("SELECT count(*) FROM notes", [], |row| row.get::<_, i64>(0))
            .unwrap()),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn another_chat_can_read_during_a_write_pause() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let db = module.context_store().unwrap();
    let mut other = fixture.route.clone();
    other.session = SessionRef::new("runner", "mock", "other-reader");
    module
        .tool(
            &other,
            "ctx_note",
            json!({"content": "The other chat's note."}),
        )
        .await
        .unwrap();
    let lock = HeldLock::new(&fixture.dir.path().join("context.db"), "BEGIN IMMEDIATE");
    without_auto_advance("a read during the write's pause", async {
        let paused = first_pause();
        let write = module.tool(
            &fixture.route,
            "ctx_note",
            json!({"content": "Contended note."}),
        );
        tokio::pin!(write);
        tokio::select! {
            answer = &mut write => panic!("write finished before the read: {answer:?}"),
            pause = paused => pause.unwrap(),
        }
        // Check before taking the mutex so a regression reports an assertion,
        // rather than blocking the only executor thread on the read.
        assert!(db.connection_available_for_tests());
        let read = module
            .tool(&other, "ctx_note", json!({"action":"read"}))
            .await
            .unwrap();
        assert!(read.contains("The other chat's note."), "{read}");
        drop(lock);
        assert!(write.await.unwrap().starts_with("Saved session note"));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_busy_commit_is_not_retried() {
    // A rollback-journal reader lets BEGIN IMMEDIATE and the INSERT succeed
    // but prevents COMMIT from getting the exclusive lock it needs.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rollback.db");
    let mut conn = Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE items (id INTEGER)")
        .unwrap();
    conn.busy_timeout(Duration::ZERO).unwrap();
    let _reader = HeldLock::new(&path, "BEGIN; SELECT id FROM items");

    let mut tries = 0;
    let answer = Wait::default()
        .transaction(|| {
            tries += 1;
            let tx = WriteBegin::Wait.immediate(&mut conn)?;
            tx.execute("INSERT INTO items VALUES (1)", []).unwrap();
            let error = tx.commit().unwrap_err();
            assert_eq!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            Err::<(), _>(Error::from(error))
        })
        .await;
    assert_eq!(tries, 1);
    assert_eq!(answer, Err("database is locked".into()));
    assert_eq!(
        conn.query_row("SELECT count(*) FROM items", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn a_second_transaction_retries_without_repeating_the_first() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    let db = module.context_store().unwrap();
    db.with_connection(|conn| {
        conn.execute_batch("CREATE TABLE write_steps (step INTEGER)")
            .unwrap()
    });
    let insert = |step| {
        db.with_connection(|conn| {
            let tx = WriteBegin::Try.immediate(conn)?;
            tx.execute("INSERT INTO write_steps VALUES (?1)", [step])?;
            tx.commit()?;
            Ok(())
        })
    };

    without_auto_advance("second transaction retries independently", async {
        let paused = first_pause();
        let (ready, committed) = oneshot::channel();
        let (again, proceed) = oneshot::channel();
        let tool = async {
            let mut wait = Wait::default();
            wait.transaction(|| insert(1)).await.unwrap();
            ready.send(()).unwrap();
            proceed.await.unwrap();
            wait.transaction(|| insert(2)).await
        };
        let lock_second = async {
            committed.await.unwrap();
            let lock = HeldLock::new(&fixture.dir.path().join("context.db"), "BEGIN IMMEDIATE");
            again.send(()).unwrap();
            paused.await.unwrap();
            drop(lock);
        };
        let (result, ()) = tokio::join!(tool, lock_second);
        result.unwrap();
    })
    .await;
    db.with_connection(|conn| {
        let mut query = conn
            .prepare("SELECT step FROM write_steps ORDER BY rowid")
            .unwrap();
        let steps = query
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(steps, [1, 2]);
    });
}

/// A write that is missing from the tools' own lists of writes would fail
/// after SQLite's short wait instead of trying again.
#[tokio::test(start_paused = true)]
async fn every_write_of_the_two_tools_waits_outside_the_store() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    let db = module.context_store().unwrap();
    let mut at_once = Vec::new();
    for (tool, input) in [
        (
            "ctx_memory",
            json!({"action": "write", "category": "PROJECT_RULES", "content": "Run the checks."}),
        ),
        (
            "ctx_memory",
            json!({"action": "write", "level": "global", "category": "PREFERENCES",
                   "content": "Likes short answers."}),
        ),
        (
            "ctx_memory",
            json!({"action": "update", "ids": [1], "category": "PROJECT_RULES",
                   "content": "Run all the checks."}),
        ),
        ("ctx_memory", json!({"action": "archive", "ids": [1]})),
        ("ctx_memory", json!({"action": "restore", "ids": [1]})),
        (
            "ctx_memory",
            json!({"action": "merge", "ids": [1, 2], "category": "PROJECT_RULES",
                   "content": "Run every check."}),
        ),
        (
            "ctx_memory",
            json!({"action": "accept", "ids": [1, 1], "content": ""}),
        ),
        ("ctx_memory", json!({"action": "keep", "ids": [1]})),
        (
            "ctx_note",
            json!({"action": "write", "content": "Look again."}),
        ),
        (
            "ctx_note",
            json!({"action": "update", "note_ids": [1], "content": "Look twice."}),
        ),
        ("ctx_note", json!({"action": "dismiss", "note_ids": [1]})),
    ] {
        // SQLite asks this handler only when it would wait itself, with the
        // connection taken from every other chat.
        db.with_connection(|conn| {
            conn.busy_handler(Some(|_| {
                WAITED_IN_SQLITE.set(true);
                false
            }))
            .unwrap()
        });
        let lock = HeldLock::new(&fixture.dir.path().join("context.db"), "BEGIN IMMEDIATE");
        without_auto_advance("one write of the two tools", async {
            let paused = first_pause();
            let write = module.tool(&fixture.route, tool, input.clone());
            tokio::pin!(write);
            tokio::select! {
                answer = &mut write => {
                    AT_PAUSE.take();
                    at_once.push(format!("{input}: {answer:?}"));
                    return;
                }
                pause = paused => pause.unwrap(),
            }
            // Everything else on this connection still has SQLite's own wait.
            let wait: i64 = db.with_connection(|conn| {
                conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))
                    .unwrap()
            });
            assert_eq!(wait, 250, "{input}");
            assert!(!WAITED_IN_SQLITE.take(), "{input} waited in SQLite");
            drop(lock);
            let answer = write.await;
            assert!(
                !format!("{answer:?}").contains("busy"),
                "{input}: {answer:?}"
            );
        })
        .await;
    }
    assert!(at_once.is_empty(), "{at_once:#?}");
}

/// The store's other writer works in real time. On a paused clock, as most
/// tests have it, a wait on a timer would be over before that writer is.
#[tokio::test(start_paused = true)]
async fn a_paused_clock_does_not_use_up_the_tries() {
    let fixture = Fixture::new(Reply::NoPin);
    let module = fixture.start();
    fixture.setup(&module).await;
    let lock = HeldLock::new(&fixture.dir.path().join("context.db"), "BEGIN IMMEDIATE");
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        drop(lock);
    });
    assert!(fixture
        .write(&module)
        .await
        .unwrap()
        .starts_with("Saved memory"));
    release.join().unwrap();
}

/// Every pause lasts at least as long as it asks for, so a slow machine tries
/// less often, never more: 5, 10, 25, 50, 50, 50 and the last 10 of 200 ms.
#[tokio::test]
async fn a_write_stops_trying_when_its_time_is_up() {
    TEST_BUDGET.set(Duration::from_millis(200));
    let mut tries = 0;
    let answer = Wait::default()
        .transaction(|| {
            tries += 1;
            Err::<(), _>(Error::BeginBusy(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            )))
        })
        .await;
    assert!(answer.unwrap_err().contains("busy right now"));
    assert!((2..=7).contains(&tries), "{tries} tries");
}
