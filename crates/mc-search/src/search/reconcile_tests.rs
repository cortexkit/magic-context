use std::cell::RefCell;
use std::time::{Duration, Instant};

use cortexkit_role_compaction::part::{Part, PartBody, Seal};
use rusqlite::trace::{TraceEvent, TraceEventCodes};

use super::*;

struct Store {
    db: crate::context_db::ContextDb,
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl Store {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
        Self {
            db,
            path,
            _dir: dir,
        }
    }

    fn writer(&self, entries: &[Entry]) -> Connection {
        self.db.with_connection(|conn| {
            conn.execute(
                "UPDATE message_fts_rowid_map_backfill_state SET completed=1 WHERE id=1",
                [],
            )
            .unwrap();
            index(conn, "mock", "s", entries).unwrap();
        });
        self.connect()
    }

    fn connect(&self) -> Connection {
        let conn = crate::metadata_keys::test_guard::open(&self.path).unwrap();
        conn.pragma_update(None, "synchronous", "NORMAL").unwrap();
        conn
    }
}

fn entries(count: u64, form: &str) -> Vec<Entry> {
    (1..=count)
        .map(|i| {
            let text = format!("zirconium {form} word for indexed message number {i}");
            Entry::new(
                i,
                format!("m{i}"),
                Role::User,
                i,
                vec![Part::new("p", PartBody::Text { text: text.into() })],
            )
        })
        .collect()
}

fn single_transaction(conn: &mut Connection, entries: &[Entry]) {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    for entry in entries {
        let ordinal = entry.ordinal as i64;
        tx.execute(
            "DELETE FROM message_history_fts WHERE session_id='s' AND CAST(message_ordinal AS INTEGER)=?1",
            [ordinal],
        )
        .unwrap();
        tx.execute(
            "DELETE FROM message_fts_rowid_map WHERE session_id='s' AND message_ordinal=?1",
            [ordinal],
        )
        .unwrap();
        tx.execute(
            "DELETE FROM message_history_source WHERE session_id='s' AND message_ordinal=?1",
            [ordinal],
        )
        .unwrap();
        insert(
            &tx,
            &StorageName::own("mock", "s"),
            &PreparedEntry::new(entry),
        )
        .unwrap();
    }
    tx.commit().unwrap();
}

pub(super) fn stored_index(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    [
        // The source write's wall-clock timestamp is expected to differ.
        "SELECT session_id, message_id, message_ordinal, source_version, normalized_content_hash, role, harness FROM message_history_source ORDER BY session_id, message_ordinal",
        "SELECT rowid, session_id, message_ordinal, message_id, role, content FROM message_history_fts ORDER BY rowid",
        "SELECT * FROM message_fts_rowid_map ORDER BY session_id, message_ordinal",
        "SELECT session_id, last_indexed_ordinal, dirty_floor_ordinal, harness FROM message_history_index ORDER BY session_id",
    ].into_iter().map(|sql| {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect()).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }).collect()
}

fn legacy_duplicate(conn: &Connection) {
    conn.execute_batch(
        "UPDATE message_fts_rowid_map_backfill_state SET completed=0, watermark_rowid=0 WHERE id=1;
         INSERT INTO message_history_fts (session_id, message_ordinal, message_id, role, content)
         VALUES ('s', 1, 'm1', 'user', 'zirconium legacy duplicate');",
    )
    .unwrap();
}

fn search_hits(conn: &Connection) -> Vec<MessageHit> {
    search(
        conn,
        &StorageName::own("mock", "s"),
        &Query {
            text: "zirconium",
            limit: 251,
            probes: &[],
            dates: Some(DateRange { from: 0, to: 251 }),
            visible: None,
        },
        i64::MAX,
        false,
        &Reach::Mapped,
    )
}

#[test]
fn reconcile_matches_a_single_transaction() {
    let original = entries(215, "original");
    let mut changed = entries(215, "replacement");
    changed[209] = Entry::new(210, "m210", Role::User, 210, vec![]);
    let store = Store::new();
    let reference = Store::new();
    let mut conn = store.writer(&original);
    let mut expected = reference.writer(&original);
    legacy_duplicate(&conn);
    legacy_duplicate(&expected);

    single_transaction(&mut expected, &changed);
    reconcile(
        &mut conn,
        &IndexGeneration::default(),
        "mock",
        "s",
        &changed,
    )
    .unwrap();
    assert_eq!(stored_index(&conn), stored_index(&expected));
    assert_eq!(search_hits(&conn), search_hits(&expected));
}

#[test]
fn reconcile_resumes_from_source_versions_after_a_later_batch_fails() {
    let original = entries(251, "original");
    let changed = entries(251, "replacement");
    let store = Store::new();
    let reference = Store::new();
    let mut conn = store.writer(&original);
    let mut expected = reference.writer(&original);
    conn.execute_batch(
        "CREATE TEMP TRIGGER fail_later BEFORE INSERT ON message_history_source
         WHEN new.message_ordinal = 151 BEGIN SELECT RAISE(ABORT, 'later batch'); END;",
    )
    .unwrap();
    let error = reconcile(
        &mut conn,
        &IndexGeneration::default(),
        "mock",
        "s",
        &changed,
    )
    .unwrap_err();
    assert!(error.to_string().contains("later batch"));

    // Drop the connection (and the temporary fault) as if the process had
    // stopped after committing only a prefix. Confirm one committed prefix
    // and an untouched suffix, including the row which failed mid-rewrite.
    drop(conn);
    let mut conn = store.connect();
    let digest = |ordinal| {
        conn.query_row(
        "SELECT source_version FROM message_history_source WHERE session_id='s' AND message_ordinal=?1",
        [ordinal], |r| r.get::<_, String>(0),
    ).unwrap()
    };
    let first_old = (1..=251)
        .find(|&n| digest(n) != changed[n as usize - 1].digest)
        .unwrap();
    assert!(first_old > 1, "the failure rolled back every rewrite");
    assert!(first_old <= 151);
    let first_old = first_old as usize - 1;
    single_transaction(&mut expected, &changed[..first_old]);
    assert_eq!(stored_index(&conn), stored_index(&expected));

    // Setup can supply the same range again. The committed source versions
    // are the cursor: the prefix is skipped rather than written a second time.
    let batches = sampled(&mut conn, |conn| {
        reconcile(conn, &IndexGeneration::default(), "mock", "s", &changed).unwrap();
    });
    assert_eq!(
        batches.iter().map(|b| b.rows).sum::<usize>(),
        changed.len() - first_old
    );
    // Bring a fresh copy from the original rows to the same final state.
    let from_start = Store::new();
    single_transaction(&mut from_start.writer(&original), &changed);
    assert_eq!(stored_index(&conn), stored_index(&from_start.connect()));
}

#[test]
fn reconcile_leaves_an_unchanged_window_read_only() {
    let original = entries(251, "original");
    let store = Store::new();
    let mut conn = store.writer(&original);
    let changes = conn.total_changes();
    let batches = sampled(&mut conn, |conn| {
        reconcile(conn, &IndexGeneration::default(), "mock", "s", &original).unwrap();
    });
    assert!(batches.is_empty());
    assert_eq!(conn.total_changes(), changes);
}

#[test]
fn named_reconcile_leaves_replaced_and_absent_rows_untouched() {
    let mut transcript = entries(4, "current");
    transcript[1].mid = "replacement-at-two".into();
    let store = Store::new();
    let mut conn = store.writer(&transcript);
    // Both ordinals are below the watermark, but ordinal 2 now belongs to
    // another message and ordinal 3 has no search row at all.
    conn.execute_batch(
        "DELETE FROM message_history_fts WHERE session_id='s' AND CAST(message_ordinal AS INTEGER)=3;
         DELETE FROM message_fts_rowid_map WHERE session_id='s' AND message_ordinal=3;
         DELETE FROM message_history_source WHERE session_id='s' AND message_ordinal=3;",
    ).unwrap();
    let old = entries(3, "late named result");
    let before = stored_index(&conn);
    let changes = conn.total_changes();
    for (entry, why) in [(&old[1], "replacement"), (&old[2], "missing row")] {
        let result = reconcile_named(
            &mut conn,
            &IndexGeneration::default(),
            "mock",
            "s",
            std::slice::from_ref(entry),
        )
        .unwrap();
        assert!(matches!(result, WriteOutcome::Written));
        assert_eq!(conn.total_changes(), changes, "{why}");
        assert_eq!(stored_index(&conn), before, "{why}");
    }
}

#[test]
fn named_reconcile_rechecks_the_message_id_after_a_competing_write() {
    let store = Store::new();
    let mut conn = store.writer(&entries(2, "current"));
    let mut other = Some(store.connect());
    other
        .as_ref()
        .unwrap()
        .busy_timeout(Duration::ZERO)
        .unwrap();
    let mut replacement = entries(1, "replacement");
    replacement[0].mid = "other-at-one".into();
    let after_replacement = Arc::new(std::sync::Mutex::new(None));
    let observed = after_replacement.clone();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(move |event: TraceEvent<'_>| {
            if matches!(event, TraceEvent::Stmt(stmt, _) if stmt.sql() == "BEGIN IMMEDIATE") {
                if let Some(mut other) = other.take() {
                    // The initial lookup saw m1; the write lock is not yet
                    // taken, so another writer can replace it before admission.
                    single_transaction(&mut other, &replacement);
                    *observed.lock().unwrap() = Some(stored_index(&other));
                }
            }
        }),
    )
    .unwrap();

    let changes = conn.total_changes();
    let result = reconcile_named(
        &mut conn,
        &IndexGeneration::default(),
        "mock",
        "s",
        &entries(1, "late named result"),
    )
    .unwrap();
    assert!(matches!(result, WriteOutcome::Written));
    let expected = after_replacement
        .lock()
        .unwrap()
        .take()
        .expect("competing writer committed before BEGIN IMMEDIATE");
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(stored_index(&conn), expected);
}

#[test]
fn reconcile_exposes_whole_search_rows_and_a_writer_slot_between_batches() {
    let original = entries(251, "original");
    let changed = entries(251, "replacement");
    let store = Store::new();
    let mut conn = store.writer(&original);
    let mut other = store.connect();
    let read = store.connect();
    other.busy_timeout(Duration::ZERO).unwrap();
    conn.execute("CREATE TABLE competing_writer (value INT)", [])
        .unwrap();
    let observed = Arc::new(std::sync::Mutex::new(None));
    let results = observed.clone();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: TraceEvent<'_>| {
            let TraceEvent::Profile(stmt, _) = event else {
                return;
            };
            if stmt.sql() != "COMMIT" {
                return;
            }
            let mut results = results.lock().unwrap();
            if results.is_some() {
                return;
            }
            // The first COMMIT just released the write lock; the reconcile has
            // not opened its next transaction. No timeout or retries help this write.
            let written = (|| {
                let tx = other.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute("INSERT INTO competing_writer VALUES (1)", [])?;
                tx.commit()
            })();
            let hits = search_hits(&read);
            *results = Some((written, hits));
        }),
    )
    .unwrap();

    reconcile(
        &mut conn,
        &IndexGeneration::default(),
        "mock",
        "s",
        &changed,
    )
    .unwrap();
    let (written, hits) = observed
        .lock()
        .unwrap()
        .take()
        .expect("observed first commit");
    written.expect("other writer takes an immediate transaction with busy timeout disabled");
    assert_eq!(hits.len(), 251);
    let ids: BTreeSet<_> = hits.iter().map(|hit| &hit.message_id).collect();
    assert_eq!(ids.len(), hits.len());
    let mut forms = BTreeSet::new();
    for hit in hits {
        let number = hit
            .message_id
            .strip_prefix('m')
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let old = content_of(&original[number - 1]);
        let new = content_of(&changed[number - 1]);
        assert!(
            hit.content == old || hit.content == new,
            "unexpected hit: {hit:?}"
        );
        forms.insert(hit.content == new);
    }
    assert_eq!(
        forms,
        BTreeSet::from([false, true]),
        "search must run between, not after, reconcile batches"
    );
}

#[test]
fn reconcile_failed_commit_does_not_invalidate_coverage_generation() {
    let original = entries(1, "original");
    let changed = entries(1, "replacement");
    let store = Store::new();
    let mut conn = store.writer(&original);
    let generation = IndexGeneration::default();
    let before = stored_index(&conn);
    conn.commit_hook(Some(|| true)).unwrap();

    let result = reconcile(&mut conn, &generation, "mock", "s", &changed);
    assert!(
        matches!(result, Err(rusqlite::Error::SqliteFailure(error, _)) if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_COMMITHOOK)
    );
    assert_eq!(generation.snapshot(|| stored_index(&conn)), (0, before));
    assert!(conn.is_autocommit());
}

#[test]
fn reconcile_reader_pairs_new_rows_with_the_new_coverage_generation() {
    let store = Store::new();
    let mut conn = store.writer(&entries(1, "original"));
    let read = store.connect();
    let changed = entries(1, "replacement");
    let generation = Arc::new(IndexGeneration::default());
    let reader_generation = generation.clone();
    let (release, committed) = std::sync::mpsc::channel();
    let (sampled, attempted) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        committed.recv_timeout(Duration::from_secs(120)).unwrap();
        // SQLite already exposes this committed row, but a coverage reader
        // must wait because the generation has not advanced yet.
        let held = reader_generation.write_in_progress();
        let visible = search_hits(&read);
        sampled.send((held, visible)).unwrap();
        reader_generation.snapshot(|| search_hits(&read))
    });
    let at_commit = Arc::new(std::sync::Mutex::new(None));
    let observed = at_commit.clone();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: TraceEvent<'_>| {
            if matches!(event, TraceEvent::Profile(stmt, _) if stmt.sql() == "COMMIT") {
                release.send(()).unwrap();
                *observed.lock().unwrap() = attempted.recv_timeout(Duration::from_secs(120)).ok();
            }
        }),
    )
    .unwrap();

    reconcile(&mut conn, &generation, "mock", "s", &changed).unwrap();
    let (held, visible) = at_commit.lock().unwrap().take().expect("observed COMMIT");
    assert!(
        held,
        "coverage readers could sample between COMMIT and generation advance"
    );
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].content, content_of(&changed[0]));
    assert_eq!(reader.join().unwrap(), (1, visible));
}

#[derive(Default)]
struct Sample {
    start: Option<Instant>,
    begin: Duration,
    write: Duration,
    rows: usize,
    batches: Vec<Batch>,
}

struct Batch {
    wall: Duration,
    held: Duration,
    commit: Duration,
    after_release: Duration,
    wrapper_overhead: Duration,
    rows: usize,
}

thread_local! {
    static SAMPLE: RefCell<Sample> = RefCell::default();
}

fn trace(event: TraceEvent<'_>) {
    SAMPLE.with_borrow_mut(|sample| match event {
        TraceEvent::Stmt(_, "BEGIN IMMEDIATE") => {
            sample.start = Some(Instant::now());
            sample.begin = Duration::ZERO;
            sample.write = Duration::ZERO;
            sample.rows = 0;
        }
        TraceEvent::Stmt(_, sql) if sql.starts_with("DELETE FROM message_history_source ") => {
            sample.rows += 1;
        }
        TraceEvent::Profile(stmt, _) if stmt.sql() == "COMMIT" => {
            sample.batches.push(Batch {
                wall: Duration::ZERO,
                held: Duration::ZERO,
                commit: Duration::ZERO,
                after_release: Duration::ZERO,
                wrapper_overhead: Duration::ZERO,
                rows: sample.rows,
            });
        }
        _ => {}
    });
}

pub(super) fn wrote(started: Instant) {
    let ended = Instant::now();
    SAMPLE.with_borrow_mut(|sample| {
        if let Some(begin) = sample.start.take() {
            sample.begin = started - begin;
            sample.write = ended - started;
        }
    });
}

pub(super) fn timing(held: Duration, commit: Duration, wrapper: Duration) {
    SAMPLE.with_borrow_mut(|sample| {
        if let Some(batch) = sample.batches.last_mut() {
            // SQLite's profile event fires before the WAL callback, so it
            // counts commits but cannot measure the end of the commit call.
            batch.wall = sample.begin + sample.write + commit;
            batch.held = held;
            batch.commit = commit;
            batch.after_release = commit.saturating_sub(held.saturating_sub(sample.write));
            batch.wrapper_overhead = wrapper.saturating_sub(sample.write + commit);
        }
    });
}

fn sampled(conn: &mut Connection, work: impl FnOnce(&mut Connection)) -> Vec<Batch> {
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT | TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(trace),
    )
    .unwrap();
    work(conn);
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    SAMPLE.with_borrow_mut(|sample| std::mem::take(&mut sample.batches))
}

#[test]
fn reconcile_caps_changed_rows_per_transaction() {
    let store = Store::new();
    let mut conn = store.writer(&entries(251, "original"));
    let batches = sampled(&mut conn, |conn| {
        reconcile(
            conn,
            &IndexGeneration::default(),
            "mock",
            "s",
            &entries(251, "replacement"),
        )
        .unwrap();
    });
    assert_eq!(batches.iter().map(|b| b.rows).sum::<usize>(), 251);
    assert!(
        batches.iter().all(|b| b.rows <= 100),
        "largest batch: {:?}",
        batches.iter().map(|b| b.rows).max()
    );
}

// The first row sleeps to exhaust the batch budget because the update hook
// cannot advance the reconciler's private clock before the next row.
#[test]
fn reconcile_rechecks_the_time_budget_between_rows() {
    let store = Store::new();
    let mut conn = store.writer(&entries(5, "original"));
    let mut first = true;
    conn.update_hook(Some(
        move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
            if table == "message_history_source" && std::mem::take(&mut first) {
                std::thread::sleep(RECONCILE_TARGET);
            }
        },
    ))
    .unwrap();
    let batches = sampled(&mut conn, |conn| {
        reconcile(
            conn,
            &IndexGeneration::default(),
            "mock",
            "s",
            &entries(5, "replacement"),
        )
        .unwrap();
    });
    assert_eq!(
        batches[0].rows, 1,
        "commit after the first row exceeds the write window"
    );
    assert_eq!(batches.iter().map(|b| b.rows).sum::<usize>(), 5);
}

/// An answer with a tool call: with no words, with `words`, and with the
/// call's result once it came.
fn answer(ordinal: u64, words: &str, output: Option<&str>) -> Entry {
    use cortexkit_role_compaction::part::{ToolPart, ToolStatus};
    let status = if output.is_some() {
        ToolStatus::Completed
    } else {
        ToolStatus::Running
    };
    let mut call = ToolPart::new("call", "read", serde_json::json!({"path": "a.rs"}), status);
    call.output = output.map(Into::into);
    call.output_bytes = output.map(|output| output.len() as u64);
    let mut parts = vec![Part::new("tool", PartBody::Tool(call))];
    if !words.is_empty() {
        parts.insert(
            0,
            Part::new(
                "p",
                PartBody::Text {
                    text: words.to_owned().into(),
                },
            ),
        );
    }
    Entry::new(
        ordinal,
        format!("m{ordinal}"),
        Role::Assistant,
        ordinal,
        parts,
    )
}

fn text_rows(conn: &Connection) -> Vec<(i64, i64)> {
    conn.prepare("SELECT message_ordinal, fts_rowid FROM message_fts_rowid_map ORDER BY 1")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn source_versions(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT source_version FROM message_history_source ORDER BY message_ordinal")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn reconcile_takes_a_tools_result_over_without_rewriting_the_answers_text() {
    let running = [
        answer(1, "zirconium one", None),
        answer(2, "", None),
        answer(3, "zirconium three", None),
    ];
    let done = [
        answer(1, "zirconium one", Some("the file")),
        answer(2, "", Some("the file")),
        answer(3, "zirconium three", Some("the file")),
    ];
    let store = Store::new();
    let mut conn = store.writer(&running);
    let rows = text_rows(&conn);
    assert_eq!(rows.len(), 2, "the answer without words has no text row");
    let changes = conn.total_changes();
    let generation = IndexGeneration::default();
    reconcile(&mut conn, &generation, "mock", "s", &done).unwrap();

    assert_eq!(
        source_versions(&conn),
        done.iter()
            .map(|entry| entry.digest.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(text_rows(&conn), rows);
    assert_eq!(
        conn.total_changes() - changes,
        3,
        "one written row for each message"
    );
    assert_eq!(generation.snapshot(|| ()).0, 0);

    // Once taken over, the next look writes nothing.
    let changes = conn.total_changes();
    reconcile(&mut conn, &generation, "mock", "s", &done).unwrap();
    assert_eq!(conn.total_changes(), changes);
}

/// A dated search leaves out a message whose map entry has no time.
#[test]
fn reconcile_fills_in_a_missing_time_when_it_takes_a_tools_result_over() {
    let store = Store::new();
    let mut conn = store.writer(&[answer(1, "zirconium one", None)]);
    conn.execute("UPDATE message_fts_rowid_map SET message_time_ms=NULL", [])
        .unwrap();
    assert!(search_hits(&conn).is_empty());
    let rows = text_rows(&conn);
    reconcile(
        &mut conn,
        &IndexGeneration::default(),
        "mock",
        "s",
        &[answer(1, "zirconium one", Some("the file"))],
    )
    .unwrap();

    let time: Option<i64> = conn
        .query_row(
            "SELECT message_time_ms FROM message_fts_rowid_map",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(time, Some(1));
    assert_eq!(text_rows(&conn), rows, "the text row stays as it is");
    assert_eq!(search_hits(&conn).len(), 1);
}

/// The digest alone must not be taken over where the stored text is missing or
/// may be another one: nothing would look at the message again.
#[test]
fn reconcile_writes_the_text_again_when_the_stored_one_is_not_certain() {
    let running = [answer(1, "zirconium one", None), answer(2, "later", None)];
    let done = [
        answer(1, "zirconium one", Some("the file")),
        answer(2, "later", Some("the file")),
    ];
    for (case, damage) in [
        (
            "no map entry",
            "DELETE FROM message_history_fts WHERE rowid IN
                 (SELECT fts_rowid FROM message_fts_rowid_map WHERE message_ordinal=1);
             DELETE FROM message_fts_rowid_map WHERE message_ordinal=1;",
        ),
        (
            "a map entry without its text",
            "DELETE FROM message_history_fts WHERE rowid IN
                 (SELECT fts_rowid FROM message_fts_rowid_map WHERE message_ordinal=1);",
        ),
        (
            "a text a mover joined",
            "UPDATE message_history_source SET source_version='' WHERE message_ordinal=1;",
        ),
    ] {
        let store = Store::new();
        let mut conn = store.writer(&running);
        conn.execute_batch(damage).unwrap();
        let before = text_rows(&conn);
        reconcile(&mut conn, &IndexGeneration::default(), "mock", "s", &done).unwrap();
        let after = text_rows(&conn);
        assert_eq!(after.len(), 2, "{case}");
        assert_ne!(after[0], *before.first().unwrap(), "{case}");
        assert_eq!(
            app_page(&conn, &StorageId::own("s"), "zirconium", 0, 10).len(),
            1,
            "{case}"
        );
    }
}

#[test]
fn reconcile_batch_size_adapts_to_the_measured_lock_hold() {
    assert_eq!(reconcile_batch_size(100, Duration::from_millis(50)), 50);
    assert_eq!(reconcile_batch_size(50, Duration::from_millis(10)), 100);
    assert_eq!(reconcile_batch_size(100, Duration::from_millis(10)), 100);
    assert_eq!(reconcile_batch_size(1, Duration::from_millis(50)), 1);
}

// The texts differ too: a message whose digest alone changed is not written
// again, and this probe times whole rewrites.
#[test]
#[ignore = "manual timing on a 30,000-entry disk-backed WAL store"]
fn reconcile_cost_probe() {
    let store = Store::new();
    let make = |seal: Seal, word: &str| {
        (1..=30_000)
            .map(|i| {
                Entry::new(
                    i,
                    format!("m{i}"),
                    Role::Assistant,
                    i,
                    vec![
                        Part::new(
                            "r",
                            PartBody::Reasoning {
                                text: None,
                                text_bytes: Some(200),
                            },
                        )
                        .with_seal(seal.clone()),
                        Part::new(
                            "p",
                            PartBody::Text {
                                text: format!("zirconium {word} for indexed message number {i}")
                                    .into(),
                            },
                        ),
                    ],
                )
            })
            .collect::<Vec<_>>()
    };
    let old = make(Seal::Signed, "answer");
    let changed = make(Seal::Encrypted, "result");
    assert!(old
        .iter()
        .zip(&changed)
        .all(|(old, new)| old.digest != new.digest && content_of(old) != content_of(new)));
    let mut conn = store.writer(&old);
    let begin = Instant::now();
    let batches = sampled(&mut conn, |conn| {
        reconcile(conn, &IndexGeneration::default(), "mock", "s", &changed).unwrap();
    });
    let ms = |d: Duration| d.as_secs_f64() * 1_000.0;
    assert_eq!(batches.iter().map(|b| b.rows).sum::<usize>(), changed.len());
    for (i, batch) in batches.iter().enumerate() {
        eprintln!(
            "search-batch index={} rows={} held_ms={:.3} commit_ms={:.3} after_release_ms={:.3}",
            i + 1,
            batch.rows,
            ms(batch.held),
            ms(batch.commit),
            ms(batch.after_release)
        );
    }
    eprintln!(
        "search-reconcile rows={} transactions={} total_ms={:.3} longest_begin_through_commit_ms={:.3} longest_lock_hold_ms={:.3} commit_max_ms={:.3} after_release_total_ms={:.3} after_release_max_ms={:.3} mean_wrapper_overhead_ms={:.3}",
        changed.len(),
        batches.len(),
        ms(begin.elapsed()),
        ms(batches.iter().map(|b| b.wall).max().unwrap()),
        ms(batches.iter().map(|b| b.held).max().unwrap()),
        ms(batches.iter().map(|b| b.commit).max().unwrap()),
        ms(batches.iter().map(|b| b.after_release).sum()),
        ms(batches.iter().map(|b| b.after_release).max().unwrap()),
        ms(batches.iter().map(|b| b.wrapper_overhead).sum()) / batches.len() as f64,
    );
}
