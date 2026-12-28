//! What the search behind an automatic memory hint does once its deadline has
//! passed, or once nobody waits for the hint any more: it stops reading.
//!
//! Tokio's clock is paused and only the test moves it. A blocking task (the
//! embedding endpoint's) runs for as long as a fixture lives, so Tokio never
//! advances the clock on its own either. The reader is held on a chosen row
//! in the middle of a statement, and the rows it reads are counted, so no
//! check here depends on how fast the machine is.

use super::*;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::params;

use crate::search::held_rows::{wait_for_readers, HeldRows};

const PROMPT: &str = "Fix zebra parser crash on empty input";
/// How many rows each lane has to read.
const ROWS: u64 = 5_000;
/// SQLite asks whether to stop after every 1,000 steps of its virtual
/// machine, and reading one row takes several.
const ROWS_AFTER_STOP: u64 = 1_000;
/// Marks the pooled connection the test prepared, to recognise it later.
const MARKED_CACHE: i64 = -1_234;
const TOO_LONG: &str = "memory search took too long";

/// An embedding endpoint that answers every request with one vector: 1, and
/// 0 in every other dimension.
struct Endpoint {
    address: std::net::SocketAddr,
    stopped: Arc<AtomicBool>,
}

impl Endpoint {
    fn start(dimensions: usize) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        tokio::task::spawn_blocking(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4_096];
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        head.lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .is_none_or(|length| body.len() >= length.trim().parse().unwrap())
                    });
                    if whole || read == 0 {
                        break;
                    }
                }
                let mut vector = vec![0.0; dimensions];
                vector[0] = 1.0;
                let body = json!({"data": [{"index": 0, "embedding": vector}]}).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { address, stopped }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        // Wake the listener so it sees the flag.
        let _ = std::net::TcpStream::connect(self.address);
    }
}

/// One of the reads a hint makes, and the row of it to hold the reader on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lane {
    HistoryVectors,
    MemoryList,
    MemoryWords,
    MemoryVectors,
    MessageWords,
    CommitWords,
    CommitVectors,
}

const LANES: [Lane; 7] = [
    Lane::HistoryVectors,
    Lane::MemoryList,
    Lane::MemoryWords,
    Lane::MemoryVectors,
    Lane::MessageWords,
    Lane::CommitWords,
    Lane::CommitVectors,
];

impl Lane {
    /// The table whose rows are counted; the memory lanes that read
    /// `memories` count its visibility checks instead.
    fn table(self) -> Option<&'static str> {
        match self {
            Self::HistoryVectors => Some("compartment_chunk_embeddings"),
            Self::MemoryList | Self::MemoryWords => None,
            Self::MemoryVectors => Some("memory_embeddings"),
            Self::MessageWords => Some("message_fts_rowid_map"),
            Self::CommitWords => Some("git_commits"),
            Self::CommitVectors => Some("git_commit_embeddings"),
        }
    }

    fn hold_at(self) -> u64 {
        match self {
            // The memory list is read before the full-text match.
            Self::MemoryWords => ROWS + 10,
            _ => 10,
        }
    }
}

/// How the wait for a hint ends while its reader is held.
#[derive(Clone, Copy, Debug)]
enum End {
    /// The deadline passes and the hook answers at once.
    Deadline,
    /// The deadline passes, but the runtime has not got round to the hook,
    /// so only the reader can notice.
    DeadlineUnseen,
    /// The caller goes away long before the deadline.
    Abandoned,
}

struct Fixture {
    dir: std::path::PathBuf,
    db: Arc<ContextDb>,
    session: Session,
    settings: Settings,
    rows: Arc<HeldRows>,
    _endpoint: Endpoint,
    /// The place that `ctx_search` would use to read message words ahead. A
    /// search that reads on two connections at once could take a second one,
    /// which counts no rows.
    words_ahead: Option<crate::context_db::SpareSearchReader>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Where a fixture's searches read.
#[derive(Clone, Copy, Debug, PartialEq)]
enum On {
    /// A read-only connection of the search pool, as in a normal store.
    Pool,
    /// The connection every other call uses, which searches fall back to
    /// when no read-only connection can be opened.
    Shared,
}

impl Fixture {
    fn new(lane: Lane, on: On) -> Self {
        Self::seeded(lane, on, 4, |db, provider| seed(db, lane, provider))
    }

    fn seeded(
        lane: Lane,
        on: On,
        dimensions: usize,
        seed: impl FnOnce(&ContextDb, &crate::embedding::Provider),
    ) -> Self {
        let endpoint = Endpoint::start(dimensions);
        let provider = crate::embedding::Provider::for_test(
            &format!("http://{}", endpoint.address),
            "test-model",
        );
        let (dir, db) = database();
        seed(&db, &provider);
        db.with_connection(|conn| {
            if on == On::Shared {
                // Search readers need WAL mode.
                let mode: String = conn
                    .query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(mode, "delete");
            }
            if let Some(table) = lane.table() {
                conn.execute_batch(&format!(
                    "ALTER TABLE {table} RENAME TO counted_rows;
                     CREATE VIEW {table} AS SELECT * FROM counted_rows WHERE count_row();"
                ))
                .unwrap();
            }
        });
        let rows = Arc::new(HeldRows::default());
        // Taken while the pool is empty, so it holds a place and no connection.
        let words_ahead = (on == On::Pool).then(|| db.try_spare_search_reader().unwrap());
        // The pool holds this one connection, so every later search uses it.
        db.with_search_reader(|conn, _| {
            assert_eq!(conn.is_readonly("main").unwrap(), on == On::Pool);
            conn.pragma_update(None, "cache_size", MARKED_CACHE)
                .unwrap();
            rows.count_calls(conn);
            if lane.table().is_none() {
                rows.count_memories(conn);
            }
        });
        let mut session = session("head");
        session.project = Some(Project {
            id: "p".into(),
            root: dir.to_string_lossy().into(),
        });
        session.db = Some(db.clone());
        let settings = Settings {
            git_commits_enabled: true,
            embedding: Some(provider),
            ..Settings::default()
        };
        Self {
            dir,
            db,
            session,
            settings,
            rows,
            _endpoint: endpoint,
            words_ahead,
        }
    }

    async fn hint(&self) -> crate::pre_user::Addition {
        self.session.pre_user(&self.settings, PROMPT, 1_000).await
    }

    /// A hint nobody cuts short, and the rows its search read.
    async fn whole(&self) -> (crate::pre_user::Addition, u64) {
        self.rows.reset();
        let answer = self.hint().await;
        (answer, self.rows.read())
    }

    /// Hold the reader on row `at`, end the wait as `end` says, let the
    /// reader go on, and count the rows it reads until it gives its
    /// connection back.
    async fn cut(&self, at: u64, end: End) -> (Option<crate::pre_user::Addition>, u64) {
        let (reached, release) = self.rows.hold_at(at);
        let mut hint = Box::pin(self.hint());
        tokio::select! {
            biased;
            _ = &mut hint => panic!("the hint answered before its reader was held"),
            held = reached => held.unwrap(),
        }
        let mut answer = None;
        let mut waiting = Some(hint);
        match end {
            End::Deadline => {
                tokio::time::advance(LIMIT).await;
                answer = Some(waiting.take().unwrap().await);
            }
            End::DeadlineUnseen => tokio::time::advance(LIMIT).await,
            End::Abandoned => drop(waiting.take()),
        }
        release.send(()).unwrap();
        self.reader_is_back();
        let read = self.rows.read();
        if let Some(waiting) = waiting {
            answer = Some(waiting.await);
        }
        (answer, read)
    }

    /// The fixture, its session and the place it keeps hold the store too.
    fn reader_is_back(&self) {
        wait_for_readers(&self.db, 2 + usize::from(self.words_ahead.is_some()));
    }
}

const LIMIT: Duration = Duration::from_millis(crate::pre_user::AUTO_SEARCH_TIMEOUT_MS);

/// Fill the tables `lane` reads with [`ROWS`] rows that match [`PROMPT`].
fn seed(db: &ContextDb, lane: Lane, provider: &crate::embedding::Provider) {
    let vector = crate::embedding::encode(&[1.0, 0.0, 0.0, 0.0]);
    let rows = ROWS as i64;
    db.with_connection(|conn| {
        if lane == Lane::MessageWords {
            let entries: Vec<Entry> = (1..=ROWS)
                .map(|number| text(number, Role::User, &format!("{PROMPT} {number}")))
                .collect();
            crate::search::messages::index(conn, "mock", "surface", &entries).unwrap();
            return;
        }
        let tx = conn.transaction().unwrap();
        match lane {
            Lane::HistoryVectors => {
                tx.execute(
                    "INSERT INTO compartments (id, session_id, harness, sequence, start_message,
                        end_message, title, content, created_at)
                     VALUES (1, 'surface', 'mock', 1, 1, 2, ?1, 'text', 1)",
                    [PROMPT],
                )
                .unwrap();
                for window in 0..rows {
                    tx.prepare_cached(
                        "INSERT INTO compartment_chunk_embeddings (compartment_id, session_id,
                            project_path, harness, window_index, start_ordinal, end_ordinal,
                            chunk_hash, model_id, dims, vector, created_at)
                         VALUES (1, 'surface', 'p', 'mock', ?1, 1, 2, 'hash', ?2, 4, ?3, 1)",
                    )
                    .unwrap()
                    .execute(params![window, provider.chunk_model_id(), vector])
                    .unwrap();
                }
            }
            Lane::MemoryList | Lane::MemoryWords | Lane::MemoryVectors => {
                for id in 1..=rows {
                    tx.prepare_cached(
                        "INSERT INTO memories (id, level, owner_id, category, origin_category,
                            content, normalized_hash, first_seen_at, created_at, updated_at,
                            last_seen_at)
                         VALUES (?1, 'project', 'p', 'swe:project-rules', 'WORKFLOW_RULES', ?2,
                            ?1, 0, 0, 0, 0)",
                    )
                    .unwrap()
                    .execute(params![id, format!("{PROMPT} {id}")])
                    .unwrap();
                    tx.prepare_cached(
                        "INSERT INTO memory_embeddings (memory_id, embedding, model_id)
                         VALUES (?1, ?2, ?3)",
                    )
                    .unwrap()
                    .execute(params![id, vector, provider.model_id()])
                    .unwrap();
                }
            }
            Lane::CommitWords | Lane::CommitVectors => {
                for number in 1..=rows {
                    let sha = format!("{number:040x}");
                    tx.prepare_cached(
                        "INSERT INTO git_commits (sha, project_path, short_sha, message, author,
                            committed_at, indexed_at)
                         VALUES (?1, 'p', ?2, ?3, 'a', ?4, 1)",
                    )
                    .unwrap()
                    .execute(params![
                        sha,
                        &sha[33..],
                        format!("{PROMPT} {number}"),
                        number
                    ])
                    .unwrap();
                    tx.prepare_cached(
                        "INSERT INTO git_commit_embeddings (project_path, sha, embedding,
                            model_id, created_at)
                         VALUES ('p', ?1, ?2, ?3, 1)",
                    )
                    .unwrap()
                    .execute(params![sha, vector, provider.model_id()])
                    .unwrap();
                }
            }
            Lane::MessageWords => unreachable!("indexed above"),
        }
        tx.commit().unwrap();
    });
}

/// Each read of a hint's search ends soon after the wait for it has ended,
/// however it ended. The hint is left out, a passed deadline is logged as
/// one, and the connection serves the next search as if nothing happened.
#[tokio::test(start_paused = true)]
async fn hint_reads_stop_when_the_wait_for_them_ends() {
    for lane in LANES {
        let fixture = Fixture::new(lane, On::Pool);
        // The first search also proves which messages the index covers, and
        // its connection keeps that proof for the next ones.
        fixture.whole().await;
        let (whole, total) = fixture.whole().await;
        assert!(whole.append.is_some(), "{lane:?}: {whole:?}");
        let at = lane.hold_at();
        assert!(total > at + 2 * ROWS_AFTER_STOP, "{lane:?}: {total}");
        for end in [End::Deadline, End::DeadlineUnseen, End::Abandoned] {
            let ((answer, read), log) = crate::test_log::logged_async(fixture.cut(at, end)).await;
            eprintln!("{lane:?} {end:?}: held at row {at}, read {read} of {total}");
            assert!(
                read < at + ROWS_AFTER_STOP,
                "{lane:?} {end:?}: held at row {at}, the reader went on to row {read} of {total}"
            );
            assert_eq!(answer.and_then(|answer| answer.append), None);
            let too_late = !matches!(end, End::Abandoned);
            assert_eq!(log.contains(TOO_LONG), too_late, "{lane:?} {end:?}: {log}");

            let ((again, read), log) = crate::test_log::logged_async(fixture.whole()).await;
            assert_eq!((again, read), (whole.clone(), total), "{lane:?} {end:?}");
            assert!(!log.contains(TOO_LONG), "{log}");
        }
        let cache = fixture
            .db
            .with_search_reader(|conn, _| conn.pragma_query_one::<i64>(None, "cache_size"));
        assert_eq!(cache, Ok(MARKED_CACHE), "{lane:?}: another connection");
    }
}

/// The first search on a connection scans the message index to prove what it
/// covers. A scan cut short proves nothing: the next search scans again.
#[tokio::test(start_paused = true)]
async fn hint_cut_short_in_the_index_scan_leaves_no_proof_behind() {
    let fixture = Fixture::new(Lane::MessageWords, On::Pool);
    let (answer, read) = fixture.cut(10, End::Deadline).await;
    assert_eq!(answer.unwrap().append, None);
    assert!(read < 10 + ROWS_AFTER_STOP, "{read}");
    // One row to see that the chat has messages, all rows for the proof, and
    // all of the chat's rows for the full-text match.
    let (first, read) = fixture.whole().await;
    assert_eq!(read, 1 + 2 * ROWS);
    assert_eq!(fixture.whole().await, (first, 1 + ROWS));
}

/// Without a read-only connection the hint reads on the shared one, which
/// every other call waits for. It is free again soon after the deadline,
/// and no stop check stays on it.
#[tokio::test(start_paused = true)]
async fn hint_that_reads_on_the_shared_connection_gives_it_back() {
    let fixture = Fixture::new(Lane::HistoryVectors, On::Shared);
    let (whole, total) = fixture.whole().await;
    for end in [End::Deadline, End::DeadlineUnseen, End::Abandoned] {
        let (answer, read) = fixture.cut(10, end).await;
        assert!(read < 10 + ROWS_AFTER_STOP, "{end:?}: {read} of {total}");
        assert_eq!(answer.and_then(|answer| answer.append), None);
        let rows = fixture.db.with_connection(|conn| {
            assert!(conn.is_autocommit(), "a read transaction stayed open");
            conn.query_row("SELECT count(count_row()) FROM counted_rows", [], |row| {
                row.get::<_, i64>(0)
            })
        });
        assert_eq!(rows, Ok(ROWS as i64), "{end:?}");
        assert_eq!(fixture.whole().await, (whole.clone(), total), "{end:?}");
    }
}

/// The reader can finish in time and the hook still learn of it too late.
#[tokio::test(start_paused = true)]
async fn hint_found_in_time_but_answered_late_is_left_out_as_too_late() {
    let fixture = Fixture::new(Lane::HistoryVectors, On::Pool);
    let (reached, release) = fixture.rows.hold_at(10);
    let mut hint = Box::pin(fixture.hint());
    tokio::select! {
        biased;
        _ = &mut hint => panic!("the hint answered before its reader was held"),
        held = reached => held.unwrap(),
    }
    release.send(()).unwrap();
    fixture.reader_is_back();
    assert_eq!(fixture.rows.read(), ROWS, "the search ended whole");
    tokio::time::advance(LIMIT).await;
    let (answer, log) = crate::test_log::logged_async(hint).await;
    assert_eq!(answer.append, None);
    assert!(log.contains(TOO_LONG), "{log}");
}

/// A search that finds nothing in time is not logged as one that was cut
/// short.
#[tokio::test(start_paused = true)]
async fn hint_that_finds_nothing_is_not_logged_as_too_late() {
    let fixture = Fixture::new(Lane::MemoryList, On::Pool);
    let mut settings = fixture.settings.clone();
    settings.embedding = None;
    let (answer, log) = crate::test_log::logged_async(fixture.session.pre_user(
        &settings,
        "Where does the quarterly invoice template live?",
        1_000,
    ))
    .await;
    assert_eq!(answer.append, None);
    assert!(!log.contains(TOO_LONG), "{log}");
}

/// The hint's deadline does not apply to a search the model starts, on the
/// same connection that a cut-short hint read before.
#[tokio::test(start_paused = true)]
async fn ctx_search_reads_to_its_end_past_the_hint_deadline() {
    let mut fixture = Fixture::new(Lane::HistoryVectors, On::Pool);
    fixture.cut(10, End::Deadline).await;
    let client = Client::default();
    let input = json!({"query": PROMPT});
    let settings = fixture.settings.clone();
    let expected = fixture
        .session
        .tool(&client, &settings, "ctx_search", &input)
        .await
        .unwrap();
    assert!(expected.contains("compartment_id=1"), "{expected}");
    let (reached, release) = fixture.rows.hold_at(10);
    let rows = Arc::clone(&fixture.rows);
    let search = fixture
        .session
        .tool(&client, &settings, "ctx_search", &input);
    tokio::pin!(search);
    tokio::select! {
        biased;
        _ = &mut search => panic!("the search answered before its reader was held"),
        held = reached => held.unwrap(),
    }
    tokio::time::advance(10 * LIMIT).await;
    release.send(()).unwrap();
    assert_eq!(search.await.unwrap(), expected);
    assert_eq!(rows.read(), ROWS);
}

#[cfg(target_os = "linux")]
#[path = "hint_reads_measurement.rs"]
mod measurement;
