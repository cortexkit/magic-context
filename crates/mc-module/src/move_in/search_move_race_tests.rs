use super::*;
use crate::search::messages::as_pre_fence_indexer;
use cortexkit_role_compaction::{
    part::{Part, PartBody},
    read::{Entry, Role},
};

fn message(ordinal: u64, mid: &str, text: &str) -> Entry {
    Entry::new(
        ordinal,
        mid,
        Role::User,
        3,
        vec![Part::new(
            "p",
            PartBody::Text {
                text: text.to_owned().into(),
            },
        )],
    )
}

fn index(conn: &mut Connection, session: &str, ordinal: u64, mid: &str, text: &str) {
    crate::search::messages::index(conn, "opencode2", session, &[message(ordinal, mid, text)])
        .unwrap();
}

fn watermark(conn: &Connection, ordinal: i64) {
    conn.execute("INSERT INTO message_history_index(session_id,harness,last_indexed_ordinal,updated_at) VALUES (?1,'opencode2',?2,1)
        ON CONFLICT(session_id) DO UPDATE SET last_indexed_ordinal=excluded.last_indexed_ordinal",params![SOURCE,ordinal]).unwrap();
}

fn run_to_start(fixture: &Fixture, req: &MoveRequest) {
    CRASH_PHASE.with_borrow_mut(|phase| *phase = Some("stage/ready"));
    assert!(fixture.run(req).unwrap_err().starts_with(MOVE_INCOMPLETE));
}

#[derive(Clone, Copy, Debug)]
enum IndexWrite {
    Append,
    Reconcile,
    ReplaceNewest,
}

impl IndexWrite {
    fn run(self, conn: &mut Connection) {
        match self {
            Self::Append => index(conn, SOURCE, 7, "not-in-list", "new searchable tail"),
            Self::Reconcile => crate::search::messages::reconcile_for_move_test(
                conn,
                "opencode2",
                SOURCE,
                &[message(3, "not-in-list", "reconciled text")],
            )
            .unwrap(),
            Self::ReplaceNewest => index(conn, SOURCE, 6, "not-in-list", "replacement reply"),
        }
    }
}

fn begin_indexed_move() -> (Fixture, MoveRequest) {
    let fixture = Fixture::new();
    let original = (1..=6)
        .map(|i| message(i, &format!("oc-{i}"), "original searchable words"))
        .collect::<Vec<_>>();
    crate::search::messages::index(&mut fixture.context(), "opencode2", SOURCE, &original).unwrap();
    (fixture, request(FORWARD))
}

#[test]
fn cjk_reindex_between_plan_and_commit_is_not_a_chat_edit() {
    let (fixture, request) = begin_indexed_move();
    // Keep the rowid and metadata from the indexer, but model a row that
    // migration 117 has not reached yet.
    fixture.context().execute(
        "UPDATE message_history_fts SET content='a中文b' WHERE session_id=?1 AND message_ordinal=3",
        [SOURCE],
    ).unwrap();
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            crate::upkeep::cjk_reindex::run(&path).unwrap();
            let body: String = Connection::open(&path).unwrap().query_row(
                "SELECT content FROM message_history_fts WHERE session_id=?1 AND message_ordinal=3",
                [SOURCE], |row| row.get(0),
            ).unwrap();
            assert_eq!(body, "a\u{2063}中\u{2063}文\u{2063}b");
        }));
    });
    let moved = fixture.run(&request).unwrap();
    assert!(!moved.source_advanced);
    let result: String = fixture
        .context()
        .query_row(
            "SELECT content FROM message_history_fts WHERE session_id=?1 AND message_id='cc-c'",
            [&request.session.session],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(result, "a\u{2063}中\u{2063}文\u{2063}b");
}

#[test]
fn move_can_carry_two_grown_rows_after_a_pre_activation_rewind() {
    let (fixture, _) = begin_indexed_move();
    fixture.context().execute(
        "INSERT INTO session_meta(harness,session_id,last_response_time) VALUES ('opencode2',?1,3)",
        [SOURCE],
    ).unwrap();
    let req = same_id();
    let source = SessionRef::new(RUNNER, "opencode2", SOURCE);
    let path = fixture.path("context.db");
    let penultimate = "updated penultimate words ".repeat(5_600);
    let newest = "updated newest words ".repeat(7_000);
    assert!(penultimate.len() < 262_144 && newest.len() < 262_144);
    assert!(penultimate.len() + newest.len() > 262_144);
    let entries = vec![
        message(5, "oc-5", &penultimate),
        message(6, "oc-6", &newest),
    ];
    let identities = |conn: &Connection| {
        rows(conn, "SELECT rowid,message_id,message_ordinal FROM message_history_fts WHERE session_id=?1 AND message_ordinal >= 5 ORDER BY rowid", &[&SOURCE])
    };
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let mut conn = Connection::open(path).unwrap();
            let before = identities(&conn);
            assert_eq!(before.len(), 2);
            crate::search::background::replace_move_test_suffix(&mut conn, &source, entries);
            assert_eq!(
                identities(&conn),
                before,
                "the rewind and catch-up reused both FTS identities"
            );
        }));
    });
    let recorder = crate::search_write_timing::record();
    let moved = fixture.run(&req).unwrap();
    assert!(!moved.source_advanced);
    let conn = fixture.context();
    let actual = conn.prepare("SELECT content FROM message_history_fts WHERE session_id=?1 AND message_ordinal >= 5 ORDER BY message_ordinal").unwrap()
        .query_map([&req.session.session], |row| row.get::<_, String>(0)).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(actual, [penultimate.trim_end(), newest.trim_end()]);
    let replay = recorder
        .take()
        .into_iter()
        .filter(|sample| sample.phase == crate::move_batches::FTS_PHASE)
        .map(|sample| (sample.rows, sample.text_bytes))
        .collect::<Vec<_>>();
    assert_eq!(
        replay,
        [(
            6,
            actual[0].len() + actual[1].len() + 4 * "original searchable words".len()
        )]
    );
    eprintln!(
        "carried indexed bodies after the rewind: {} + {} bytes",
        actual[0].len(),
        actual[1].len()
    );
}

fn old_index(conn: &Connection) -> [Vec<String>; 4] {
    [
        "message_history_fts",
        "message_fts_rowid_map",
        "message_history_source",
        "message_history_index",
    ]
    .map(|table| {
        rows(
            conn,
            &format!("SELECT rowid, * FROM {table} WHERE session_id=?1 ORDER BY rowid"),
            &[&SOURCE],
        )
    })
}

#[test]
fn local_move_serializes_append_reconcile_and_newest_replacement() {
    for action in [
        IndexWrite::Append,
        IndexWrite::Reconcile,
        IndexWrite::ReplaceNewest,
    ] {
        let (fixture, req) = begin_indexed_move();
        let path = fixture.path("context.db");
        crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move || {
                let mut conn = Connection::open(path).unwrap();
                action.run(&mut conn);
                assert_eq!(conn.query_row("SELECT count(*) FROM message_history_fts WHERE session_id=?1 AND message_id='not-in-list'", [SOURCE], |row| row.get::<_, i64>(0)).unwrap(), 1, "{action:?} must commit before activation");
            }));
        });
        let reply = fixture.run(&req).unwrap();
        assert!(
            reply.source_advanced,
            "{action:?} was written after the plan read"
        );
        assert!(old_index(&fixture.context()).iter().all(Vec::is_empty));

        let (fixture, req) = begin_indexed_move();
        run_to_start(&fixture, &req);
        let mut conn = fixture.context();
        let before = old_index(&conn);
        action.run(&mut conn);
        assert_eq!(
            old_index(&conn),
            before,
            "{action:?} started after activation"
        );
        let reply = fixture.run(&req).unwrap();
        assert!(
            !reply.source_advanced,
            "refused {action:?} changed a source row"
        );
    }
}

struct OpenIndexTransaction {
    release: std::sync::mpsc::Sender<()>,
    committed: std::sync::mpsc::Receiver<bool>,
}

thread_local! {
    static OPEN_INDEX_TRANSACTION: RefCell<Option<OpenIndexTransaction>> = const { RefCell::new(None) };
}

fn wait_for_index_commit(_: i32) -> bool {
    OPEN_INDEX_TRANSACTION
        .with_borrow_mut(Option::take)
        .is_some_and(|open| {
            // SQLite only retries the mover's BEGIN after the indexer has committed.
            open.release.send(()).is_ok() && open.committed.recv() == Ok(true)
        })
}

#[test]
fn local_move_activation_waits_for_an_open_index_append() {
    use std::{rc::Rc, sync::mpsc::channel};

    let (fixture, req) = begin_indexed_move();
    let path = fixture.path("context.db");
    let db = ContextDb::open_for_move(&path).unwrap();
    db.with_connection(|conn| conn.busy_handler(Some(wait_for_index_commit)))
        .unwrap();
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let writer = Rc::new(RefCell::new(None));
    let writer_slot = Rc::clone(&writer);
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            let (opened, begin_ready) = channel();
            let (release, can_commit) = channel();
            let (committed, wait_commit) = channel();
            *writer_slot.borrow_mut() = Some(std::thread::spawn(move || {
                let mut conn = Connection::open(path).unwrap();
                conn.commit_hook(Some(move || {
                    opened.send(()).is_err() || can_commit.recv().is_err()
                }))
                .unwrap();
                let result = crate::search::messages::index(
                    &mut conn,
                    "opencode2",
                    SOURCE,
                    &[message(
                        7,
                        "open-at-activation",
                        "late text held in an open transaction",
                    )],
                );
                let _ = committed.send(result.is_ok());
                result
            }));
            begin_ready
                .recv()
                .expect("index writer reached its commit hook");
            OPEN_INDEX_TRANSACTION.with_borrow_mut(|open| {
                assert!(open
                    .replace(OpenIndexTransaction {
                        release,
                        committed: wait_commit
                    })
                    .is_none());
            });
        }));
    });
    let result = move_in(db, &store, &crate::pass::Settings::default().into(), &req);
    let sqlite_waited = OPEN_INDEX_TRANSACTION.with_borrow_mut(|open| open.take().is_none());
    let indexed = writer
        .borrow_mut()
        .take()
        .expect("the mover reached activation")
        .join()
        .unwrap();
    assert!(
        sqlite_waited,
        "activation did not encounter the already-open index write"
    );
    indexed.unwrap();
    let moved = result.unwrap();
    assert!(
        moved.source_advanced,
        "the committed late row was not seen at finalization"
    );
    assert!(old_index(&fixture.context()).iter().all(Vec::is_empty));
}

#[test]
fn parked_local_move_blocks_late_search_rows() {
    let (fixture, req) = begin_indexed_move();
    run_to_start(&fixture, &req);
    let mut conn = fixture.context();
    let orig = old_index(&conn);
    let late = (7..=10)
        .map(|i| {
            message(
                i,
                &format!("unlisted-{i}"),
                "searchable background catch-up",
            )
        })
        .collect::<Vec<_>>();
    crate::search::messages::index(&mut conn, "opencode2", SOURCE, &late).unwrap();
    let late_rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_history_fts WHERE session_id=?1 AND message_ordinal>6",
            [SOURCE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(late_rows, 0, "the parked move accumulated FTS rows");
    assert_eq!(old_index(&conn), orig);
    assert!(!fixture.run(&req).unwrap().source_advanced);
}

#[tokio::test]
async fn local_move_drops_a_mid_batch_mark_and_logs_one_stop() {
    let (fixture, req) = begin_indexed_move();
    let orig = old_index(&fixture.context());
    let key = SessionRef::new(RUNNER, "opencode2", SOURCE);
    let entries = (1..=10)
        .map(|i| message(i, &format!("oc-{i}"), "searchable background catch-up"))
        .collect::<Vec<_>>();
    crate::search::background::exercise_move_marks(
        &fixture.path("context.db"),
        &key,
        entries,
        || run_to_start(&fixture, &req),
        || {
            assert_eq!(old_index(&fixture.context()), orig);
            let reply = fixture.run(&req).unwrap();
            assert!(!reply.source_advanced && reply.late_source_rows.is_empty());
        },
    )
    .await;
    assert!(old_index(&fixture.context()).iter().all(Vec::is_empty));
}

#[test]
fn review3_rowid_reuse_reaches_another_chat() {
    assert_reused_row_is_not_written(5, "oc-5", false);
}

#[test]
fn survivor_rowid_reuse_cannot_overwrite_another_chat_or_attach_its_map() {
    assert_reused_row_is_not_written(6, "oc-6", true);
}

fn assert_reused_row_is_not_written(ordinal: u64, mid: &str, survivor: bool) {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let mut conn = fixture.context();
    watermark(&conn, 5);
    if survivor {
        index(&mut conn, SOURCE, 6, mid, "newest reply");
    }
    let freed: i64 = conn
        .query_row(
            "SELECT rowid FROM message_history_fts WHERE session_id=?1 AND message_id=?2",
            params![SOURCE, mid],
            |row| row.get(0),
        )
        .unwrap();
    let req = request(FORWARD);
    run_to_start(&fixture, &req);
    as_pre_fence_indexer(|| index(&mut conn, SOURCE, ordinal, mid, ""));
    // The vanished row was the highest FTS rowid, so the first entry of
    // the other chat takes that rowid and the second advances past it.
    index(&mut conn, "another-chat", 1, "z-1", "zebra one");
    index(&mut conn, "another-chat", 2, "z-2", "zebra two");
    let reused:i64=conn.query_row("SELECT rowid FROM message_history_fts WHERE session_id='another-chat' AND message_id='z-1'",[], |row| row.get(0)).unwrap();
    assert_eq!(reused, freed);
    let image = |conn: &Connection| {
        [
            "message_history_fts",
            "message_fts_rowid_map",
            "message_history_source",
        ]
        .map(|table| {
            rows(
                conn,
                &format!("SELECT rowid,* FROM {table} WHERE session_id='another-chat'"),
                &[],
            )
        })
    };
    let before = image(&conn);
    fixture.run(&req).unwrap();
    assert_eq!(image(&conn), before);
    let dangling: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_fts_rowid_map m
        LEFT JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id
        WHERE m.session_id='cc-synthetic' AND f.rowid IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        dangling, 0,
        "a destination map must not point at another chat's FTS row"
    );
}

#[test]
fn finalization_cleans_a_late_indexed_message_but_leaves_unmapped_text() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    run_to_start(&fixture, &req);
    let mut conn = fixture.context();
    watermark(&conn, 6);
    as_pre_fence_indexer(|| index(&mut conn, SOURCE, 7, "unlisted", "late indexed message"));
    conn.execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES (?1,'orphan',8,'user','unmapped words')",[SOURCE]).unwrap();
    let reply = fixture.run(&req).unwrap();
    assert!(reply.source_advanced);
    assert!(reply.late_source_rows.is_empty());
    let remaining = conn
        .prepare("SELECT content FROM message_history_fts WHERE session_id=?1")
        .unwrap()
        .query_map([SOURCE], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(remaining, ["unmapped words"]);
    assert!(rows(
        &conn,
        "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id=?1",
        &[&SOURCE]
    )
    .is_empty());
}

#[test]
fn unmapped_late_text_is_not_an_advancement_or_a_count() {
    let fixture = Fixture::new();
    let req = request(FORWARD);
    run_to_start(&fixture, &req);
    fixture.context().execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES (?1,'orphan',7,'user','unmapped words')",[SOURCE]).unwrap();
    let reply = fixture.run(&req).unwrap();
    assert!(!reply.source_advanced);
    assert!(reply.late_source_rows.is_empty());
}

#[test]
fn cleanup_deletes_late_unmapped_text_under_a_vacated_source() {
    for reverse_first in [false, true] {
        let fixture = Fixture::new();
        let forward = request(FORWARD);
        let reverse = request(REVERSE);
        run_to_start(&fixture, &forward);
        fixture.context().execute("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
            VALUES (?1,'late-orphan',99,'user','late unmapped words')", [SOURCE]).unwrap();
        fixture.run(&forward).unwrap();
        if reverse_first {
            fixture.run(&reverse).unwrap();
        }
        let conn = fixture.context();
        assert!(crate::move_batches::message_rows_exist(
            &conn,
            &crate::storage_name::StorageId::own(SOURCE)
        )
        .unwrap());
        assert!(crate::search::messages::row_map::cleanup::run(
            &fixture.path("context.db"),
            &Default::default()
        )
        .unwrap());
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM message_history_fts WHERE session_id=?1",
                [SOURCE],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM message_fts_rowid_map WHERE session_id=?1",
                [SOURCE],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        if !reverse_first {
            fixture.run(&reverse).unwrap();
        }
    }
}

#[test]
fn move_check_and_run_refuse_an_unmapped_destination_on_both_backfills() {
    for complete in [true, false] {
        let fixture = Fixture::new();
        let req = request(FORWARD);
        let conn = fixture.context();
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=?1",
            [complete],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
            VALUES (?1,'destination-orphan',1,'user','destination owns this')",
            [&req.session.session],
        )
        .unwrap();
        assert!(fixture.inspect(&req).counts.contains_key("target_exists"));
        fixture.refuses_unchanged(&req, "target_exists: message_history_fts");
    }
}

#[test]
fn runner_move_refuses_an_import_or_plan_that_claims_the_destination_at_activation() {
    for (importing, same_harness) in [(true, true), (false, true), (true, false), (false, false)] {
        let fixture = Fixture::new();
        let req = request(FORWARD);
        let target = req.session.session.clone();
        let harness = if same_harness {
            req.session.harness.clone()
        } else {
            "mock".to_owned()
        };
        let path = fixture.path("context.db");
        crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move || {
                let conn = Connection::open(path).unwrap();
                if importing {
                    conn.execute("INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
                        VALUES ('pi','old',?1,?2,'in_progress')", params![harness, target]).unwrap();
                } else {
                    let key = crate::move_in::runner_progress_key("pi", "competing-source");
                    conn.execute("INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)", params![key,
                        serde_json::json!({"state":"applying", "target":{"harness":harness,"session":target}}).to_string()]).unwrap();
                    crate::retire::rows::name_plan(&conn, &[target], &key).unwrap();
                }
            }));
        });
        if same_harness {
            let error = fixture
                .run(&req)
                .expect_err("destination reservation at activation must refuse");
            assert!(
                error.contains("target_exists: message_history_fts"),
                "{error}"
            );
        } else {
            fixture
                .run(&req)
                .expect("a claim under another harness is not this destination");
        }
    }
}

#[derive(Default)]
struct FtsWrites {
    active: bool,
    include_reads: bool,
    statements: std::collections::BTreeSet<String>,
}

thread_local! {
    static FTS_WRITES: std::cell::RefCell<FtsWrites> = std::cell::RefCell::new(FtsWrites::default());
}

fn trace_fts_writes(event: rusqlite::trace::TraceEvent<'_>) {
    let rusqlite::trace::TraceEvent::Stmt(stmt, sql) = event else {
        return;
    };
    if sql.starts_with("--") {
        return;
    }
    let sql = stmt.sql();
    FTS_WRITES.with_borrow_mut(|state| match sql.trim() {
        "BEGIN IMMEDIATE" => state.active = true,
        "COMMIT" | "ROLLBACK" => state.active = false,
        _ if (state.active || state.include_reads)
            && sql
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|word| word == "message_history_fts") =>
        {
            state.statements.insert(sql.to_string());
        }
        _ => {}
    });
}

#[test]
fn runner_move_destination_check_and_plan_do_not_scan_full_text() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=1",
            [],
        )
        .unwrap();
        conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(trace_fts_writes),
        )
        .unwrap();
    });
    FTS_WRITES.with_borrow_mut(|state| {
        *state = FtsWrites {
            include_reads: true,
            ..FtsWrites::default()
        }
    });
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    let req = request(FORWARD);
    let report = crate::move_in::inspect_runner_list(&db, &store, &req).unwrap();
    assert!(!report.counts.contains_key("target_exists"));
    assert_captured_fts_seeks(&fixture.context());
    move_in(db, &store, &crate::pass::Settings::default().into(), &req).unwrap();
    assert_captured_fts_seeks(&fixture.context());
}

#[test]
fn guarded_runner_move_fts_statements_seek_by_rowid_under_the_write_lock() {
    let fixture = Fixture::new();
    fixture.carry_rows();
    let db = ContextDb::open_for_move(&fixture.path("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(trace_fts_writes),
        )
        .unwrap()
    });
    FTS_WRITES.with_borrow_mut(|state| *state = FtsWrites::default());
    let path = fixture.path("context.db");
    crate::move_batches::BEFORE_MOVE_START.with_borrow_mut(|hook| *hook=Some(Box::new(move || {
        Connection::open(path).unwrap().execute("INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES ('another-chat','opencode2','Another writer',1,1)",[]).unwrap();
    })));
    let store = Store::open_for_move(&fixture.path("sessions.db")).unwrap();
    move_in(
        db,
        &store,
        &crate::pass::Settings::default().into(),
        &request(FORWARD),
    )
    .unwrap();
    assert_captured_fts_seeks(&fixture.context());
}

fn assert_captured_fts_seeks(conn: &Connection) {
    let statements = FTS_WRITES.with_borrow_mut(|state| std::mem::take(&mut state.statements));
    assert!(
        !statements.is_empty(),
        "the probe must see the actual FTS write statements"
    );
    let mut virtual_queries = 0;
    for sql in statements {
        assert!(
            !sql.starts_with("SELECT rowid,* FROM \"message_history_fts\""),
            "the mover must not compare raw search content under the write lock: {sql}"
        );
        let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let count = explain.parameter_count();
        let plan = explain
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(rusqlite::types::Null, count)),
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let scans: Vec<_> = plan
            .iter()
            .filter(|line| line.contains("VIRTUAL TABLE INDEX") && !line.contains("json_each"))
            .collect();
        assert!(
            scans.iter().all(|line| line.contains(":=")),
            "FTS must be reached by rowid, not scanned: {sql}; {plan:?}"
        );
        virtual_queries += scans.len();
    }
    assert!(
        virtual_queries > 0,
        "the probe must see actual FTS row lookups"
    );
}
