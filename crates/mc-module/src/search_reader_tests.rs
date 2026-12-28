//! A search reads on a connection of its own, off the runtime's worker
//! threads, so it holds up neither another session's call to the store nor
//! the runtime's other tasks.

use super::*;
use serde_json::json;
use std::time::{Duration, Instant};

const PROJECT: &str = "dir:search-reader-test";

fn route(session: &str, root: &str) -> Route {
    Route {
        session: SessionRef::new("test", "mock", session),
        project: Some(crate::route::Project {
            id: PROJECT.into(),
            root: root.into(),
        }),
        workdir: None,
        agent_id: None,
        paying_agent: None,
        chat_scope: None,
    }
}

/// A store with one memory, and a session that searches it.
fn store() -> (tempfile::TempDir, Arc<ContextDb>, String, i64) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().to_owned();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    let memory = db.with_connection(|conn| {
        crate::memory_writes::save(
            conn,
            &crate::memory_writes::Writer {
                harness: "mock",
                session: "asking",
                project: PROJECT,
                authority: None,
                line: None,
            },
            "PROJECT_RULES",
            "The store keeps one row per memory.",
        )
        .unwrap()
        .memory_id
        .unwrap()
    });
    (dir, db, root, memory)
}

/// Searches while the test holds its read, until `release` lets it go on.
fn held_search(
    db: &Arc<ContextDb>,
    root: &str,
) -> (
    tokio::task::JoinHandle<Result<String, String>>,
    crate::context_db::SearchPause,
) {
    let pause = db.pause_next_search_read();
    let mut searching = Session::tools_only(&route("searching", root), Some(db.clone()));
    let search = tokio::spawn(async move {
        searching
            .tool(
                &Client::default(),
                &Settings::default(),
                "ctx_search",
                &json!({"query": "how does the store keep memories"}),
            )
            .await
    });
    (search, pause)
}

async fn while_search_is_held<T>(
    db: &Arc<ContextDb>,
    root: &str,
    work: impl std::future::Future<Output = T>,
) -> T {
    let (search, crate::context_db::SearchPause { reached, release }) = held_search(db, root);
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (finished, completion) = std::sync::mpsc::channel();
    // A runtime thread might itself get stuck in the search. An independent
    // watchdog then drops `release` to unblock it, but the test still fails.
    let watchdog = std::thread::spawn(move || {
        reached
            .recv_timeout(Duration::from_secs(60))
            .expect("search must reach its held SQLite read");
        entered.send(()).unwrap();
        completion
            .recv_timeout(Duration::from_secs(60))
            .expect("foreground work must complete while the search read is held");
        release.send(()).unwrap();
    });
    waiting.await.expect("search never entered its held read");
    let result = work.await;
    let _ = finished.send(());
    watchdog.join().unwrap();
    assert!(search.await.unwrap().is_ok());
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_sessions_memory_read_answers_while_a_search_reads() {
    let (_dir, db, root, memory) = store();
    let mut asking = Session::tools_only(&route("asking", &root), Some(db.clone()));
    let answer = while_search_is_held(&db, &root, async {
        asking
            .tool(
                &Client::default(),
                &Settings::default(),
                "ctx_memory",
                &json!({"action": "get", "ids": [memory]}),
            )
            .await
            .unwrap()
    })
    .await;
    assert!(answer.contains("one row per memory"), "{answer}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_search_waiting_for_the_store_leaves_the_runtime_free() {
    let (_dir, db, root, _) = store();
    // The test and a separately scheduled task must both get the only
    // runtime thread before the search is released.
    while_search_is_held(&db, &root, async {
        tokio::spawn(async {}).await.unwrap();
    })
    .await;
}

#[test]
fn keeper_saturation_leaves_two_readers_for_live_searches() {
    let (_dir, db, _, _) = store();
    let wait = Duration::from_secs(2);
    std::thread::scope(|scope| {
        let hold_read = |keeper| {
            let (reached, entered) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let db = &db;
            scope.spawn(move || {
                let read = |conn: &rusqlite::Connection| {
                    assert!(conn.is_readonly("main").unwrap());
                    let value = conn.query_row("SELECT 7", [], |row| row.get::<_, i64>(0));
                    reached.send(value.unwrap()).unwrap();
                    let _ = released.recv();
                };
                if keeper {
                    db.with_keeper_search_reader_until(Instant::now() + wait, |conn, _| read(conn))
                        .expect("a keeper reader should be available");
                } else {
                    db.with_search_reader(|conn, _| read(conn));
                }
            });
            assert_eq!(
                entered.recv_timeout(wait).expect("reader did not answer"),
                7
            );
            release
        };

        let keeper = [hold_read(true), hold_read(true)];
        let excess = db.with_keeper_search_reader_until(
            Instant::now() + Duration::from_millis(100),
            |_, _| (),
        );
        // Both live reads must answer before any of the four leases are released.
        let live = [hold_read(false), hold_read(false)];
        assert!(
            excess.is_none(),
            "a third keeper read used a reserved reader"
        );
        drop(live);
        drop(keeper);
    });
}

/// Hints whose callers leave while every reader is taken. Each gives up its
/// place at once: it reads nothing, and it doesn't turn to the connection
/// every other call uses.
#[test]
fn a_search_nobody_waits_for_gives_up_its_place_in_the_queue() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    const HINTS: usize = 3;
    // Only ends a test that fails.
    let too_long = Duration::from_secs(30);
    let (_dir, db, _, _) = store();
    let (left, asked, read) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicUsize::new(0)),
        AtomicUsize::new(0),
    );
    std::thread::scope(|scope| {
        // Dropping the senders lets the readers go, also when an assertion
        // below fails.
        let (held, holding) = channel();
        let releases: Vec<_> = (0..4)
            .map(|_| {
                let (release, released) = channel::<()>();
                let (db, held) = (&db, held.clone());
                scope.spawn(move || {
                    db.with_search_reader(|conn, _| {
                        assert!(conn.is_readonly("main").unwrap());
                        held.send(()).unwrap();
                        let _ = released.recv();
                    });
                });
                release
            })
            .collect();
        for _ in &releases {
            holding.recv_timeout(too_long).expect("four live readers");
        }
        let (answer, answers) = channel();
        for _ in 0..HINTS {
            let (db, read, answer) = (&db, &read, answer.clone());
            let (left, asked) = (Arc::clone(&left), Arc::clone(&asked));
            scope.spawn(move || {
                let stop = move || {
                    asked.fetch_add(1, Ordering::SeqCst);
                    left.load(Ordering::SeqCst)
                };
                let found = db.with_search_reader_until(stop, |_, _| {
                    read.fetch_add(1, Ordering::SeqCst);
                });
                let _ = answer.send(found);
            });
        }
        let started = Instant::now();
        while asked.load(Ordering::SeqCst) < HINTS {
            let hangs = started.elapsed() > too_long;
            assert!(!hangs, "a waiting search never asked if it is wanted"); // timing-ok: ends a hang; the count above is what is tested
            std::thread::yield_now();
        }
        assert!(answers.try_recv().is_err(), "a fifth live reader");
        db.with_connection(|_| {
            left.store(true, Ordering::SeqCst);
            for _ in 0..HINTS {
                let found = answers
                    .recv_timeout(too_long)
                    .expect("the search still waits for a connection");
                assert_eq!(found, None);
            }
        });
        assert_eq!(read.load(Ordering::SeqCst), 0);
        drop(releases);
    });
    // The readers they waited for serve the next search.
    assert_eq!(db.with_search_reader_until(|| false, |_, _| 7), Some(7));
}

/// A search in words waits for a reader once. Looking memories up by id is a
/// read of its own, and only a query of ids makes it.
#[tokio::test]
async fn a_search_in_words_takes_one_reader() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::atomic::{AtomicUsize, Ordering};
    static BEGUN: AtomicUsize = AtomicUsize::new(0);

    let (_dir, db, root, memory) = store();
    // The pool keeps this connection, and the searches below read on it.
    db.with_keeper_search_reader_until(Instant::now() + Duration::from_secs(60), |conn, _| {
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(|event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(statement, _) = event {
                    if statement.sql().starts_with("BEGIN") {
                        BEGUN.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }),
        )
        .unwrap();
    })
    .expect("a reader");
    let mut session = Session::tools_only(&route("searching", &root), Some(db.clone()));
    for (query, reads, found) in [
        (
            "how does the store keep memories".to_owned(),
            1,
            "row per memory",
        ),
        (memory.to_string(), 1, "row per memory"),
        // No memory has this id, so it is searched for as a word.
        ("987654".to_owned(), 2, "results found for \"987654\""),
    ] {
        BEGUN.store(0, Ordering::SeqCst);
        let answer = session
            .tool(
                &Client::default(),
                &Settings::default(),
                "ctx_search",
                &json!({"query": query}),
            )
            .await
            .unwrap();
        assert!(answer.contains(found), "{query}: {answer}");
        assert_eq!(BEGUN.load(Ordering::SeqCst), reads, "{query}");
    }
    let refused = session
        .tool(
            &Client::default(),
            &Settings::default(),
            "ctx_search",
            &json!({"query": "  "}),
        )
        .await;
    assert_eq!(refused, Err("Error: 'query' is required.".into()));
}
