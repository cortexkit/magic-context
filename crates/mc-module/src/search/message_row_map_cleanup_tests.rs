use crate::context_db::message_index::{cleanup_done, meta, SCANNED};
use crate::search::messages::{row_map, IndexGeneration};
use row_map::cleanup::test_support::{
    batch, before_next_apply, deferred_key, remove_meta, run_round, write_meta, DUPLICATE_NUMBER,
    FIND_MISSING, FTS_OWNER, PAGE,
};
use row_map::cleanup::{run, SCAN};
use rusqlite::{params, Connection};
use serde_json::Value;

#[path = "message_row_map_cleanup_measurement.rs"]
mod measurement;

#[test]
fn coverage_and_writer_discovery_include_deferred_rows_below_the_cursor() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 7, "deferred", 1, "unmatched");
    text(&conn, 8, "paired", 1, "mapped");
    conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('paired',1,8)", []).unwrap();
    crate::retire::rows::name_plan(&conn, &["deferred".into()], "offline-plan").unwrap();
    assert!(batch(&mut conn, &IndexGeneration::default(), PAGE).unwrap());
    assert_eq!(meta(&conn, SCAN).unwrap().as_deref(), Some("8"));
    assert!(meta(&conn, &deferred_key(7)).unwrap().is_some());
    crate::retire::rows::unname_plan(&conn, &["deferred".into()], "offline-plan").unwrap();
    // The row is now ordinary legacy text. Discovery still needs its retry
    // key even if the rest of the walk is finished.
    for exhausted in [false, true] {
        if exhausted {
            assert!(!batch(&mut conn, &IndexGeneration::default(), PAGE).unwrap());
            assert_eq!(meta(&conn, SCAN).unwrap().as_deref(), Some(SCANNED));
        }
        assert_eq!(
            &*crate::search::messages::Coverage::default()
                .unmapped(&conn, &crate::storage_name::StorageId::own("deferred"))
                .unwrap(),
            [7]
        );
        assert_eq!(
            &*row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("deferred"))
                .unwrap()
                .unwrap(),
            [7]
        );
    }
}

#[test]
fn search_and_writer_discovery_start_after_the_settled_prefix() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 8, "chat", 1, "paired");
    conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('chat',1,8)", []).unwrap();
    assert!(batch(&mut conn, &IndexGeneration::default(), PAGE).unwrap());
    text(&conn, 12, "chat", 2, "unmatched");
    let walks = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = walks.clone();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(move |event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(stmt, sql) = event {
                if stmt.sql().contains("message_history_fts_docsize") {
                    recorded
                        .lock()
                        .unwrap()
                        .push(stmt.expanded_sql().unwrap_or_else(|| sql.to_owned()));
                }
            }
        }),
    )
    .unwrap();
    assert_eq!(
        &*crate::search::messages::Coverage::default()
            .unmapped(&conn, &crate::storage_name::StorageId::own("chat"))
            .unwrap(),
        [12]
    );
    assert_eq!(
        &*row_map::session_unmapped(&conn, &crate::storage_name::StorageId::own("chat"))
            .unwrap()
            .unwrap(),
        [12]
    );
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    let walks = walks.lock().unwrap();
    assert_eq!(walks.len(), 2, "{walks:?}");
    assert!(walks[0].contains("WHERE id>=9"), "{walks:?}");
    assert!(walks[1].contains("AND d.id>=9"), "{walks:?}");
}

fn text(conn: &Connection, rowid: i64, session: &str, ordinal: i64, mid: &str) {
    conn.execute(
        "INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
        VALUES (?1,?2,?3,?4,'user',?4)",
        params![rowid, session, ordinal, mid],
    )
    .unwrap();
}

fn fence(conn: &Connection, session: &str, record: &Value) {
    write_meta(
        conn,
        &crate::move_in::fence_key("pi", session),
        &record.to_string(),
    )
    .unwrap();
}

fn drain(conn: &mut Connection) {
    let generation = IndexGeneration::default();
    for _ in 0..10 {
        if !batch(conn, &generation, 2).unwrap() {
            return;
        }
    }
    panic!("cleanup did not yield");
}

#[test]
fn cleanup_restarts_at_its_cursor_then_stops_without_reading_or_writing_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| {
        text(conn, 10, "chat", 1, "current");
        text(conn, 20, "chat", 1, "old number");
        text(conn, 30, "chat", 4, "current");
        text(conn, 40, "chat", 2, "unmapped but unique");
        conn.execute(
            "INSERT INTO message_fts_rowid_map VALUES('chat',1,10,123)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
            VALUES ('chat','current',1,'','','user',0)", []).unwrap();
        assert!(batch(conn, &IndexGeneration::default(), 1).unwrap());
        assert_eq!(meta(conn, SCAN).unwrap().as_deref(), Some("20"));
        assert!(!cleanup_done(conn).unwrap());
    });
    drop(db);
    assert!(run(&path, &IndexGeneration::default()).unwrap());
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    let pairs = conn
        .prepare(
            "SELECT f.rowid,m.message_time_ms FROM message_history_fts f
        LEFT JOIN message_fts_rowid_map m ON m.fts_rowid=f.rowid AND m.session_id=f.session_id
         AND m.message_ordinal=f.message_ordinal WHERE m.fts_rowid IS NOT NULL ORDER BY f.rowid",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(pairs, [(10, Some(123)), (40, None)]);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM message_history_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        2
    );
    // Removing the table after verifying the result makes any accidental
    // second coverage scan fail even if it would otherwise be a no-op.
    conn.execute_batch("DROP TABLE message_history_fts")
        .unwrap();
    let changes = conn.total_changes();
    drain(&mut conn);
    assert_eq!(conn.total_changes(), changes);
}

#[test]
fn cleanup_finishes_an_incomplete_backfill_before_marking_done() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    assert!(row_map::backfill_complete(&conn).unwrap());
    conn.execute(
        "UPDATE message_fts_rowid_map_backfill_state SET completed=0",
        [],
    )
    .unwrap();
    text(&conn, 5, "chat", 1, "unmapped");
    assert!(batch(&mut conn, &IndexGeneration::default(), 1).unwrap());
    assert!(!row_map::backfill_complete(&conn).unwrap());
    drain(&mut conn);
    assert!(row_map::backfill_complete(&conn).unwrap());
    assert!(cleanup_done(&conn).unwrap());
    assert_eq!(conn.query_row("SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='chat' AND message_ordinal=1", [], |r| r.get::<_, i64>(0)).unwrap(), 5);
}

#[test]
fn cleanup_waits_for_held_names_without_rescanning_earlier_rowids() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 4, "moving", 1, "move text");
    text(&conn, 5, "copy", 1, "import text");
    text(&conn, 6, "unclear", 1, "ambiguous text");
    // An import holds the name that it reads from as well as its new one.
    text(&conn, 7, "old", 1, "the import's source");
    fence(&conn, "moving", &serde_json::json!({"state":"moving"}));
    fence(&conn, "unclear", &serde_json::json!({"state":"moved"}));
    conn.execute("INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
        VALUES('pi','old','mock','copy','in_progress')", []).unwrap();
    drain(&mut conn);
    assert_eq!(meta(&conn, SCAN).unwrap().as_deref(), Some(SCANNED));
    assert!(!cleanup_done(&conn).unwrap());
    let maps = |conn: &Connection| {
        conn.query_row("SELECT count(*) FROM message_fts_rowid_map", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(maps(&conn), 1);
    text(&conn, 3, "out of band", 1, "old rowid");
    conn.execute("DELETE FROM mc_import_records", []).unwrap();
    remove_meta(&conn, &crate::move_in::fence_key("pi", "moving")).unwrap();
    drain(&mut conn);
    assert_eq!(maps(&conn), 4);
    assert!(cleanup_done(&conn).unwrap());
    assert!(meta(&conn, &deferred_key(6)).unwrap().is_none());
    assert!(meta(&conn, &deferred_key(3)).unwrap().is_none());
}

#[test]
fn cleanup_finishes_with_real_numbers_and_rows_that_have_no_chat_or_number() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content) VALUES
        (4,'chat',94.0,'real','user','real number text'),(5,NULL,95,'ownerless','user','ownerless text'),
        (6,'chat',NULL,'numberless','user','numberless text'),(7,'chat',0,'zero','user','zero number text');").unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT typeof(message_ordinal) FROM message_history_fts WHERE rowid=4",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "real"
    );
    drain(&mut conn);
    assert!(cleanup_done(&conn).unwrap());
    let remaining = conn
        .prepare(
            "SELECT f.rowid,m.message_ordinal FROM message_history_fts f
        LEFT JOIN message_fts_rowid_map m ON m.fts_rowid=f.rowid ORDER BY f.rowid",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(remaining, [(4, Some(94)), (5, None)]);
}

#[test]
fn cleanup_maps_text_when_the_move_record_cannot_prove_ownership() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for (rowid, chat, record) in [
        (4, "bad-json", "not JSON"),
        (5, "new-state", "{\"state\":\"unknown\"}"),
        (
            6,
            "new-version",
            r#"{"state":"moved","version":99,"source_runner_entries":true,"source_session":"new-version","source_harness":"pi","session":"elsewhere","harness":"mock","runner":"runner"}"#,
        ),
    ] {
        text(&conn, rowid, chat, 1, "unmatched text");
        write_meta(&conn, &crate::move_in::fence_key("pi", chat), record).unwrap();
    }
    write_meta(
        &conn,
        &crate::move_in::fence_key("mock", "bad-json"),
        &serde_json::json!({
            "version":3, "state":"moved", "source_runner_entries":true, "source_session":"bad-json",
            "source_harness":"mock", "session":"elsewhere", "harness":"opencode2", "runner":"runner"
        })
        .to_string(),
    )
    .unwrap();
    drain(&mut conn);
    assert!(cleanup_done(&conn).unwrap());
    assert_eq!(
        conn.query_row("SELECT count(*) FROM message_fts_rowid_map", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        3
    );
}

#[test]
fn cleanup_zeros_retired_text_in_freed_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    // The full phrase occurs only in the stored body, not in the FTS term
    // dictionary. The term-erasure test checks the index separately.
    let marker = "retiredtextzq    cleanupzq contentzq";
    let body = format!("{} {marker} {}", "one ".repeat(4_000), "two ".repeat(4_000));
    text(&conn, 7, "retired", 1, &body);
    conn.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('retired','agent','deleting',0)", []).unwrap();
    crate::retire::rows::finish_delete(&conn, "retired", 1).unwrap();
    conn.pragma_update(None, "secure_delete", 0).unwrap();
    let count = |conn: &Connection| {
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        bytes
            .windows(marker.len())
            .filter(|window| *window == marker.as_bytes())
            .count()
    };
    assert!(count(&conn) > 0);
    drain(&mut conn);
    assert_eq!(
        conn.pragma_query_value(None, "secure_delete", |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(count(&conn), 0);
    drop(db);
}

#[test]
fn cleanup_honors_project_removal_and_unfinished_plan_holds() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    for (rowid, chat) in [(7, "removing"), (8, "plan-owned")] {
        text(&conn, rowid, chat, 1, "unmatched");
    }
    conn.execute("INSERT INTO project_removal_chats(removal_id,computer,session,state) VALUES ('removal','local','removing','started')", []).unwrap();
    crate::retire::rows::name_plan(&conn, &["plan-owned".into()], "test-plan").unwrap();
    drain(&mut conn);
    assert!(meta(&conn, &deferred_key(7)).unwrap().is_some());
    assert!(meta(&conn, &deferred_key(8)).unwrap().is_some());
    assert!(!cleanup_done(&conn).unwrap());
}

#[test]
fn cleanup_rechecks_holds_inside_its_writer() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 7, "chat", 1, "unmatched");
    // A same-connection change makes the hold check independently testable:
    // SQLite's data_version does not track the connection's own commits.
    before_next_apply(Box::new(|conn| {
        crate::retire::rows::name_plan(conn, &["chat".into()], "test-plan").unwrap();
    }));
    assert!(batch(&mut conn, &IndexGeneration::default(), PAGE).unwrap());
    assert!(meta(&conn, &deferred_key(7)).unwrap().is_some());
}

#[test]
fn cleanup_rechecks_the_cursor_before_publishing_a_page() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 7, "chat", 1, "unmatched");
    before_next_apply(Box::new(|conn| {
        write_meta(conn, SCAN, "42").unwrap();
    }));
    assert!(!batch(&mut conn, &IndexGeneration::default(), PAGE).unwrap());
    assert_eq!(meta(&conn, SCAN).unwrap().as_deref(), Some("42"));
}

#[test]
fn cleanup_discards_an_invalidated_duplicate_decision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    text(&conn, 7, "chat", 1, "mapped");
    conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('chat',1,7)", []).unwrap();
    text(&conn, 8, "chat", 1, "must now stay");
    before_next_apply(Box::new(move |_| {
        db.with_connection(|conn| {
            conn.execute_batch(
                "BEGIN IMMEDIATE;
        DELETE FROM message_history_fts WHERE rowid=7;
        DELETE FROM message_fts_rowid_map WHERE session_id='chat' AND message_ordinal=1;
        COMMIT;",
            )
            .unwrap()
        });
    }));
    drain(&mut conn);
    assert_eq!(conn.query_row("SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='chat' AND message_ordinal=1", [], |r| r.get::<_, i64>(0)).unwrap(), 8);
}

#[test]
fn cleanup_checks_two_unmatched_rows_at_the_same_number_in_one_page() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 7, "chat", 1, "first");
    text(&conn, 8, "chat", 1, "second");
    drain(&mut conn);
    assert_eq!(
        conn.query_row("SELECT rowid FROM message_history_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        7
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM message_history_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn cleanup_securely_deletes_leftover_text_when_retire_finishes() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    // The FTS tokenizer stems words; use a marker with no stem suffix.
    let marker = "zqsecuremarkerzq";
    text(&conn, 4, "retired", 1, marker);
    conn.execute("INSERT INTO retire_chats(session,agent_id,state,state_at) VALUES ('retired','agent','deleting',0)", []).unwrap();
    drain(&mut conn);
    assert!(meta(&conn, &deferred_key(4)).unwrap().is_some());
    assert!(!cleanup_done(&conn).unwrap());
    crate::retire::rows::finish_delete(&conn, "retired", 1).unwrap();
    let blocks_with_terms =
        |db: &Connection| {
            db.query_row(
        "SELECT count(*) FROM message_history_fts_data WHERE instr(CAST(block AS TEXT),?1)>0",
        [marker], |r| r.get::<_, i64>(0),
    ).unwrap()
        };
    assert!(blocks_with_terms(&conn) > 0);
    drain(&mut conn);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM message_history_fts WHERE rowid=4",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        blocks_with_terms(&conn),
        0,
        "retired terms must not persist in FTS segments"
    );
    assert!(!crate::retire::delete::message_secure_delete(&conn).unwrap());
    assert_eq!(
        conn.query_row(
            "SELECT v FROM message_history_fts_config WHERE k='version'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        5
    );
    assert!(cleanup_done(&conn).unwrap());
}

#[test]
fn cleanup_bounds_the_walk_and_retries_only_the_short_snapshot_under_concurrent_commits() {
    use crate::search::messages::row_map_tests::with_commit_noise;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    conn.execute_batch(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<20001)
        INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
            SELECT n,'covered',n,'mapped','user','chat text' FROM seq;
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid)
            SELECT 'covered',id,id FROM message_history_fts_docsize;",
    )
    .unwrap();
    text(&conn, 20_002, "legacy", 1, "unmapped text");
    with_commit_noise(&path, |noise| {
        let mut interrupt_validation = true;
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(move |event: TraceEvent<'_>| {
                let TraceEvent::Profile(stmt, _) = event else {
                    return;
                };
                if stmt.sql().ends_with(FIND_MISSING) {
                    noise.commit_now();
                }
                if stmt.sql() == FTS_OWNER && interrupt_validation {
                    interrupt_validation = false;
                    noise.commit_now();
                }
            }),
        )
        .unwrap();
        assert!(batch(&mut conn, &db.message_index, PAGE).unwrap());
        assert_eq!(meta(&conn, SCAN).unwrap().as_deref(), Some("20000"));
        assert!(batch(&mut conn, &db.message_index, PAGE).unwrap());
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
    });
    drain(&mut conn);
    assert!(cleanup_done(&conn).unwrap());
    assert_eq!(
        conn.query_row(
            "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='legacy'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        20_002
    );
}

#[test]
fn cleanup_reduces_the_validation_page_until_it_can_commit_one_row() {
    use crate::search::messages::row_map_tests::with_commit_noise;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    let mut conn = crate::sqlite_checkpoint::open_context(&path, Default::default()).unwrap();
    for rowid in 1..=4 {
        text(&conn, rowid, "chat", rowid, "unmatched");
    }
    with_commit_noise(&path, |noise| {
        let mut probes = 0;
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_PROFILE,
            Some(move |event: TraceEvent<'_>| {
                let TraceEvent::Profile(stmt, _) = event else {
                    return;
                };
                if stmt.sql().starts_with("BEGIN") {
                    probes = 0;
                }
                if stmt.sql() == DUPLICATE_NUMBER {
                    probes += 1;
                    // A competing commit hits every snapshot that checks more
                    // than one candidate. A single-candidate window gets through.
                    if probes == 2 {
                        noise.commit_now();
                    }
                }
            }),
        )
        .unwrap();
        assert!(batch(&mut conn, &db.message_index, PAGE).unwrap());
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();
    });
    assert_eq!(meta(&conn, SCAN).unwrap().as_deref(), Some("1"));
    drain(&mut conn);
    assert!(cleanup_done(&conn).unwrap());
}

#[test]
fn cleanup_uses_normal_rules_when_a_vacated_id_is_served_again() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 4, "chat", 1, "unmapped under the current owner");
    let moved = serde_json::json!({"version":3,"state":"moved","source_runner_entries":true,
        "source_session":"chat","source_harness":"pi","session":"other","harness":"mock","runner":"runner"});
    fence(&conn, "chat", &moved);
    conn.execute(
        "INSERT INTO session_meta(harness,session_id) VALUES('opencode2','chat')",
        [],
    )
    .unwrap();
    drain(&mut conn);
    assert_eq!(
        conn.query_row(
            "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='chat'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        4
    );
}

#[test]
fn cleanup_follows_the_latest_owner_after_a_move_kept_the_chat_id() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 4, "chat", 1, "late under the original id");
    fence(
        &conn,
        "chat",
        &serde_json::json!({"version":3,"state":"moved","source_runner_entries":true,
        "source_session":"chat","source_harness":"pi","session":"chat","harness":"mock","runner":"runner"}),
    );
    write_meta(&conn, &crate::move_in::fence_key("mock", "chat"), &serde_json::json!({"version":3,"state":"moved","source_runner_entries":true,
        "source_session":"chat","source_harness":"mock","session":"different-id","harness":"opencode2","runner":"runner"}).to_string()).unwrap();
    drain(&mut conn);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM message_history_fts WHERE rowid=4",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert!(cleanup_done(&conn).unwrap());
}

#[test]
fn a_late_erase_keeps_the_erasure_of_a_running_retire_switched_on() {
    use crate::search::retired_text::{
        delete_retired_text, message_secure_delete, set_message_secure_delete,
    };
    let conn = crate::context_db::ContextDb::fresh_in_memory();
    text(&conn, 4, "retired", 1, "left over");
    for running in [true, false] {
        set_message_secure_delete(&conn, running).unwrap();
        delete_retired_text(&conn, 4, &crate::storage_name::StorageId::own("retired")).unwrap();
        assert_eq!(message_secure_delete(&conn).unwrap(), running);
    }
}
