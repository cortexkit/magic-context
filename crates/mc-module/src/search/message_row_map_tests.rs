use super::*;
use cortexkit_role_compaction::part::Part;
use cortexkit_role_compaction::read::Cursor;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

#[derive(Clone)]
pub(super) struct CommitNoise(mpsc::Sender<mpsc::SyncSender<()>>);

impl CommitNoise {
    // Let a statement probe arrange an exact interleaving without relying
    // on where the periodic writer happened to wake.
    pub(super) fn commit_now(&self) {
        let (ack, done) = mpsc::sync_channel(0);
        self.0.send(ack).unwrap();
        done.recv().unwrap();
    }
}

pub(super) fn with_commit_noise(path: &Path, work: impl FnOnce(CommitNoise)) {
    let stop = AtomicBool::new(false);
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel::<mpsc::SyncSender<()>>();
        let finished = &stop;
        scope.spawn(move || {
            let conn = crate::sqlite_checkpoint::open_context(path, Default::default()).unwrap();
            conn.execute_batch(
                "CREATE TABLE fixture_noise (n INTEGER); INSERT INTO fixture_noise VALUES (0);",
            )
            .unwrap();
            while !finished.load(Ordering::Relaxed) {
                let ack = match receive.recv_timeout(Duration::from_millis(20)) {
                    Ok(ack) => Some(ack),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                conn.execute("UPDATE fixture_noise SET n=n+1", []).unwrap();
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        });
        let _stop = Stop(&stop);
        let noise = CommitNoise(send);
        noise.commit_now();
        work(noise);
    });
}

fn entry(number: u64, id: &str, body: &str) -> Entry {
    Entry::new(
        number,
        id,
        Role::User,
        number,
        vec![Part::new("p", PartBody::Text { text: body.into() })],
    )
}

/// Explain the same SQL the entry point executed, with the same bind slots.
/// The store's FTS5 plan uses '=' for a rowid equality (also for IN), and
/// '>'/'<' for the cursor of a deliberately paged legacy walk.
pub(crate) fn assert_fts_seeks<T>(
    conn: &mut Connection,
    check_reads: bool,
    run: impl FnOnce(&mut Connection) -> T,
) -> T {
    use std::sync::{Arc, Mutex};
    let captured = Arc::new(Mutex::new(BTreeSet::new()));
    let statements = Arc::clone(&captured);
    let mut writing = false;
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(move |event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(stmt, expanded) = event {
                if expanded.starts_with("--") {
                    return;
                }
                let sql = stmt.sql();
                let sql = sql.trim();
                match sql {
                    "BEGIN IMMEDIATE" | "BEGIN EXCLUSIVE" => writing = true,
                    "COMMIT" | "ROLLBACK" => writing = false,
                    _ if sql
                        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .any(|word| word == "message_history_fts")
                        && (check_reads
                            || writing
                            || sql.starts_with("DELETE")
                            || sql.starts_with("UPDATE")) =>
                    {
                        statements.lock().unwrap().insert(sql.to_owned());
                    }
                    _ => (),
                }
            }
        }),
    )
    .unwrap();
    let result = run(conn);
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    let mut plans = 0;
    for sql in captured.lock().unwrap().iter() {
        let mut explain = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let slots = explain.parameter_count();
        let rows = explain
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(rusqlite::types::Null, slots)),
                |r| r.get::<_, String>(3),
            )
            .unwrap();
        for detail in rows {
            let detail = detail.unwrap();
            if let Some((_, access)) = detail.split_once("VIRTUAL TABLE INDEX") {
                // json_each can have its own virtual index in these plans.
                if detail.contains("json_each") {
                    continue;
                }
                assert!(
                    access.contains('=') || access.contains('>') || access.contains('<'),
                    "full index read: {sql}\n{detail}"
                );
                plans += 1;
            }
        }
    }
    assert!(plans > 0, "probe did not see any FTS plans");
    result
}

#[test]
fn a_growing_mapped_reply_deletes_by_rowid_without_coverage_or_an_fts_scan() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    index(&mut conn, "mock", "chat", &[entry(1, "mid", "old text")]).unwrap();
    // A mapped boundary must not even consult the coverage state.
    conn.execute_batch("DROP TABLE message_fts_rowid_map_backfill_state")
        .unwrap();
    assert_fts_seeks(&mut conn, true, |conn| {
        index(conn, "mock", "chat", &[entry(1, "mid", "new text")]).unwrap()
    });
    assert_model(&conn, "chat", &[("mid".into(), "new text".into())]);
}

#[test]
fn a_growing_legacy_reply_is_replaced_without_scanning_under_lock() {
    for completed in [true, false] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        index(&mut conn, "mock", "chat", &[entry(1, "mid", "old text")]).unwrap();
        conn.execute(
            "DELETE FROM message_fts_rowid_map WHERE session_id='chat'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=?1",
            [completed],
        )
        .unwrap();
        assert_fts_seeks(&mut conn, completed, |conn| {
            index(conn, "mock", "chat", &[entry(1, "mid", "new text")]).unwrap();
        });
        assert_model(&conn, "chat", &[("mid".into(), "new text".into())]);
    }
}

#[test]
fn cached_rowids_never_delete_a_row_that_acquired_a_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    conn.execute(
        "INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
        VALUES (12,'chat','m12',1,'user','retained text')",
        [],
    )
    .unwrap();
    let legacy = db
        .message_index
        .legacy_rows(&conn, &crate::storage_name::StorageId::own("chat"))
        .unwrap();
    db.with_connection(|writer| {
        writer
            .execute(
                "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
        VALUES ('chat',1,12)",
                [],
            )
            .unwrap()
    });
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(
        legacy
            .delete(
                &tx,
                &crate::storage_name::StorageId::own("chat"),
                1,
                1,
                usize::MAX
            )
            .unwrap(),
        (false, false)
    );
    tx.commit().unwrap();
    assert_model(&conn, "chat", &[("m12".into(), "retained text".into())]);
}

#[test]
fn three_reconcile_batches_and_forget_share_one_walk_under_concurrent_commits() {
    use std::sync::atomic::AtomicUsize;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let original = [
        entry(1, "m1", "old one"),
        entry(2, "m2", "old two"),
        entry(3, "m3", "old three"),
    ];
    index(&mut conn, "mock", "chat", &original).unwrap();
    conn.execute_batch("INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content) VALUES
        ('chat','legacy',3,'user','superseded text'),('reverted','legacy',1,'user','forgotten text');").unwrap();

    let stats = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
    with_commit_noise(&path, |noise| {
        let observed = Arc::clone(&stats);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |event: TraceEvent<'_>| {
                if let TraceEvent::Stmt(stmt, expanded) = event {
                    if expanded.starts_with("--") {
                        return;
                    }
                    if stmt.sql().contains("FROM message_history_fts_docsize") {
                        observed.0.fetch_add(1, Ordering::Relaxed);
                    }
                    if stmt.sql() == "BEGIN IMMEDIATE" {
                        noise.commit_now();
                        observed.1.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }),
        )
        .unwrap();
        let next = [
            entry(1, "m1", "new one"),
            entry(2, "m2", "new two"),
            entry(3, "m3", "new three"),
        ];
        reconcile_batches(&mut conn, &db.message_index, "mock", "chat", &next, 1).unwrap();
        forget_with_generation(&mut conn, &db.message_index, "mock", "reverted", 1).unwrap();
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
    });
    assert_eq!(
        stats.0.load(Ordering::Relaxed),
        1,
        "one legacy walk across both operations"
    );
    assert_eq!(
        stats.1.load(Ordering::Relaxed),
        4,
        "three reconcile batches and one forget"
    );
    assert_model(
        &conn,
        "chat",
        &[
            ("m1".into(), "new one".into()),
            ("m2".into(), "new two".into()),
            ("m3".into(), "new three".into()),
        ],
    );
    assert_model(&conn, "reverted", &[]);
}

#[test]
fn revert_removes_mapped_and_unmapped_rows_without_scanning_under_lock() {
    for completed in [true, false] {
        let mut conn = crate::context_db::ContextDb::fresh_in_memory();
        index(
            &mut conn,
            "mock",
            "chat",
            &[entry(1, "m1", "keep"), entry(2, "m2", "mapped revert")],
        )
        .unwrap();
        conn.execute(
            "UPDATE message_fts_rowid_map_backfill_state SET completed=?1",
            [completed],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
            VALUES ('chat','old',2,'user','legacy revert')",
            [],
        )
        .unwrap();
        assert_fts_seeks(&mut conn, completed, |conn| {
            forget_from(conn, "mock", "chat", 2).unwrap()
        });
        assert_model(&conn, "chat", &[("m1".into(), "keep".into())]);
    }
}

#[test]
fn reconcile_removes_mapped_and_unmapped_rows_without_scanning_under_lock() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    index(&mut conn, "mock", "chat", &[entry(1, "mid", "old text")]).unwrap();
    conn.execute_batch(
        "UPDATE message_fts_rowid_map_backfill_state SET completed=0;
          INSERT INTO message_history_fts(session_id,message_id,message_ordinal,role,content)
          VALUES ('chat','old',1,'user','legacy text');",
    )
    .unwrap();
    assert_fts_seeks(&mut conn, false, |conn| {
        reconcile(
            conn,
            &Default::default(),
            "mock",
            "chat",
            &[entry(1, "mid", "new text")],
        )
        .unwrap();
    });
    assert_model(&conn, "chat", &[("mid".into(), "new text".into())]);
}

pub(crate) fn assert_model(conn: &Connection, session: &str, model: &[(String, String)]) {
    let rows = conn.prepare("SELECT CAST(f.message_ordinal AS INTEGER), f.message_id, f.content, m.fts_rowid
        FROM message_history_fts f LEFT JOIN message_fts_rowid_map m
         ON m.session_id=f.session_id AND m.message_ordinal=f.message_ordinal AND m.fts_rowid=f.rowid
        WHERE f.session_id=?1 ORDER BY CAST(f.message_ordinal AS INTEGER)").unwrap()
        .query_map([session], |r| {
            let ordinal: usize = crate::store::read_unsigned(r, 0)?;
            let mid: String = r.get(1)?;
            let content: String = r.get(2)?;
            let rowid: Option<i64> = r.get(3)?;
            assert!(rowid.is_some(), "{session}/{ordinal}/{mid} has no map entry");
            Ok((ordinal, mid, crate::cjk::original(&content).into_owned()))
        }).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(
        rows,
        model
            .iter()
            .enumerate()
            .map(|(i, (mid, content))| (i + 1, mid.clone(), content.clone()))
            .collect::<Vec<_>>()
    );
    let dangling: i64 = conn
        .query_row(
            "SELECT count(*) FROM message_fts_rowid_map m
        LEFT JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id
            AND f.message_ordinal=m.message_ordinal WHERE f.rowid IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dangling, 0, "a map entry has no matching index row");
}

#[test]
fn randomly_interleaved_message_index_operations_match_a_plain_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let mut model = Vec::<(String, String)>::new();
    let mut seed = 0x791b_b672_14cd_u64;
    let mut session = "chat".to_owned();
    let mut tried = BTreeSet::new();
    for step in 0..96 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let operation = if model.is_empty() {
            0
        } else {
            (seed >> 32) % 7
        };
        tried.insert(operation);
        let body = format!("text 中文 for turn {step}");
        match operation {
            0 | 1 | 2 | 4 => {
                let i = match operation {
                    0 => model.len(),
                    2 => (seed as usize) % model.len(),
                    _ => model.len() - 1,
                };
                let mid = format!("m{step}");
                let updated = entry(i as u64 + 1, &mid, &body);
                if operation == 2 {
                    reconcile(&mut conn, &db.message_index, "mock", &session, &[updated]).unwrap();
                } else {
                    if operation == 4 {
                        // Old/imported progress can lag a row already indexed.
                        // The append collides with the existing rowid map entry.
                        conn.execute("UPDATE message_history_index SET last_indexed_ordinal=?2 WHERE session_id=?1", params![session,i as i64]).unwrap();
                    }
                    index(&mut conn, "mock", &session, &[updated]).unwrap();
                }
                if i == model.len() {
                    model.push((mid, body));
                } else {
                    model[i] = (mid, body);
                }
            }
            3 => {
                let start = (seed as usize) % model.len();
                forget_from(&mut conn, "mock", &session, start as u64 + 1).unwrap();
                model.truncate(start);
            }
            5 => {
                conn.execute("UPDATE message_history_fts SET content=mc_cjk_original(content)
                    WHERE rowid IN (SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id=?1)", [&session]).unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,'0')",
                    [crate::context_migrations::cjk_117::CURSOR],
                )
                .unwrap();
                crate::upkeep::cjk_reindex::run(&path).unwrap();
            }
            6 => {
                let target = format!("moved-{step}");
                conn.execute("DELETE FROM compartments WHERE session_id=?1", [&session])
                    .unwrap();
                conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                    VALUES (?1,'mock',1,1,?2,'fixture summary','fixture summary',0)", params![session,model.len() as i64]).unwrap();
                let transcript: Vec<crate::move_renumber::HostMessage> = model.iter().enumerate().map(|(i, (mid, _))| {
                    serde_json::from_value(serde_json::json!({"entry":i+1,"source_entry":i+1,"mid":mid,"source_mid":mid})).unwrap()
                }).collect();
                let newest = Cursor::new(model.len() as u64, &model.last().unwrap().0, "digest");
                let numbering =
                    crate::move_renumber::Numbering::runner_for_move(&transcript, &newest, true)
                        .unwrap();
                let plan = crate::move_batches::Plan::default();
                plan.guard(&[&session, &target]);
                let record = crate::move_renumber::plan_renumber(
                    &conn,
                    "mock",
                    &session,
                    &numbering,
                    &plan,
                    Some(("mock", &target)),
                )
                .unwrap();
                plan.stage(
                    &mut conn,
                    &format!("{}mock:{session}", crate::move_in::RUNNER_PROGRESS_PREFIX),
                    record,
                )
                .unwrap();
                assert_model(&conn, &session, &[]);
                // Runner finalization installs its watermark separately from
                // this saved index plan.
                set_watermark(&conn, "mock", &target, model.len() as i64).unwrap();
                session = target;
            }
            _ => unreachable!(),
        }
        assert_model(&conn, &session, &model);
    }
    assert_eq!(tried.len(), 7);
}
