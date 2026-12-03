use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{params, Connection};

use super::fixture_tests::{everything, seed_messages, store, AGENT, GONE, HARNESS};
use crate::retire::{
    deciding::{mark, ToMark},
    delete::delete_session,
    Done,
};

fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    statement
        .query_map([], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn retire_uses_indexed_metadata_and_fts_probes_except_for_the_bounded_legacy_walk() {
    for backfilled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        seed_messages(&conn, GONE, HARNESS, 3);
        if !backfilled {
            conn.execute_batch("DELETE FROM message_fts_rowid_map_backfill_state")
                .unwrap();
        }
        let key = format!(
            "{}{}",
            crate::move_batches::SEARCH_SKIP_PREFIX,
            serde_json::json!([GONE, "m4"])
        );
        conn.execute("INSERT INTO compartments(id,session_id,harness,sequence,start_message,end_message,title,content,created_at)
                      VALUES (19,?1,?2,1,1,1,'Summary','Details',1)", params![GONE, HARNESS]).unwrap();
        let progress = crate::move_in::rekey_progress_key(GONE);
        let batch = format!("{}{progress}:00000000", crate::move_batches::BATCH_PREFIX);
        let stage = crate::move_in::runner_progress_key(HARNESS, GONE);
        let stage_batch = format!("{}{stage}:00000000", crate::move_batches::BATCH_PREFIX);
        for (key, value) in [
            (key, "{}"),
            (format!("retrospective_activity:{GONE}"), "1"),
            (
                format!("tag_revision_owner:{}:{HARNESS}", serde_json::json!(GONE)),
                HARNESS,
            ),
            ("chunk_embed_windows:19".to_owned(), "[]"),
            (
                progress,
                r#"{"state":"done","from":"opencode","to":"opencode2"}"#,
            ),
            (batch, "[]"),
            (stage, r#"{"state":"staging"}"#),
            (stage_batch, "[]"),
        ] {
            conn.execute(
                "INSERT INTO schema_migrations_meta VALUES (?1, ?2)",
                params![key, value],
            )
            .unwrap();
        }

        let traced = Arc::new(Mutex::new(BTreeSet::new()));
        let captured = Arc::clone(&traced);
        let writing = AtomicBool::new(false);
        conn.trace_v2(
            TraceEventCodes::SQLITE_TRACE_STMT,
            Some(move |event: TraceEvent<'_>| {
                let TraceEvent::Stmt(statement, sql) = event else {
                    return;
                };
                let sql = sql.trim();
                // SQLite emits commented trace records for virtual table and
                // trigger internals. Capture only the module's own statements.
                if sql.starts_with("--") {
                    return;
                }
                match sql {
                    "BEGIN IMMEDIATE" => writing.store(true, Ordering::Relaxed),
                    "COMMIT" | "ROLLBACK" => writing.store(false, Ordering::Relaxed),
                    _ if sql.contains("schema_migrations_meta")
                        || sql.contains("message_history_fts") =>
                    {
                        captured.lock().unwrap().insert((
                            writing.load(Ordering::Relaxed),
                            statement.expanded_sql().expect("expanded SQL"),
                        ));
                    }
                    _ => {}
                }
            }),
        )
        .unwrap();
        let decided = mark(
            &mut conn,
            vec![ToMark {
                session: GONE.to_owned(),
                agent: AGENT.to_owned(),
                named: [AGENT.to_owned()].into_iter().collect(),
                holders: vec![("runner".to_owned(), HARNESS.to_owned())],
            }],
            &[],
            None,
            1,
        )
        .unwrap();
        assert_eq!(decided, [(GONE.to_owned(), Done::Deleted)]);
        delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .unwrap();

        let mut metadata_writes_with_seek = 0;
        let mut fts_deletes = 0;
        let mut search_discovery = 0;
        let mut looked_up_index_name = false;
        let mut looked_up_source_progress = false;
        for (writing, sql) in &*traced.lock().unwrap() {
            if sql.contains("schema_migrations_meta") {
                looked_up_index_name |= *writing
                    && sql.contains(&format!("'{}{GONE}'", crate::retire::rows::PLAN_PREFIX));
                looked_up_source_progress |= *writing
                    && sql.contains("'$.state'")
                    && sql.contains(&crate::move_in::runner_progress_key(HARNESS, GONE));
                for step in plan(&conn, sql)
                    .into_iter()
                    .filter(|step| step.contains("schema_migrations_meta"))
                {
                    assert!(
                        step.starts_with("SEARCH ")
                            && step.contains("INDEX")
                            && (step.contains("key=")
                                || step.contains("key>")
                                || step.contains("key<")),
                        "{sql}: {step}"
                    );
                    if *writing {
                        metadata_writes_with_seek += 1;
                    }
                }
            }
            if !sql
                .split_whitespace()
                .any(|word| word == "message_history_fts")
            {
                continue;
            }
            let plan = plan(&conn, sql);
            let virtual_table: Vec<_> = plan
                .iter()
                .filter(|step| step.contains("VIRTUAL TABLE INDEX"))
                .collect();
            if sql
                .trim_start()
                .starts_with("INSERT INTO message_history_fts(")
            {
                // FTS control commands use VALUES, not discovery queries.
                assert!(virtual_table.is_empty(), "{sql}: {plan:?}");
            } else if *writing || backfilled {
                // FTS5 describes even a point probe as SCAN. The equality
                // constraint in the virtual-table index means rowid lookup.
                assert!(
                    !virtual_table.is_empty()
                        && virtual_table.iter().all(|step| step.contains(":=")),
                    "{sql}: {plan:?}"
                );
                if *writing {
                    fts_deletes += 1;
                } else {
                    assert!(
                        plan.iter().any(|step| step.starts_with("SEARCH m USING")
                            && step.contains("session_id=")),
                        "{sql}: {plan:?}"
                    );
                    search_discovery += 1;
                }
            } else {
                let normalized = sql.split_whitespace().collect::<Vec<_>>().join(" ");
                let limit: usize = normalized
                    .rsplit_once(" LIMIT ")
                    .unwrap_or_else(|| panic!("unbounded legacy walk: {sql}"))
                    .1
                    .parse()
                    .unwrap();
                assert!(
                    (1..=512).contains(&limit)
                        && normalized.contains("WHERE rowid >")
                        && normalized.contains("ORDER BY rowid"),
                    "{sql}"
                );
                assert!(
                    !virtual_table.is_empty()
                        && virtual_table.iter().all(|step| step.contains(">")),
                    "{sql}: {plan:?}"
                );
                search_discovery += 1;
            }
        }
        assert!(metadata_writes_with_seek > 0 && fts_deletes > 0 && search_discovery > 0);
        assert!(
            looked_up_index_name && looked_up_source_progress,
            "the decision must check both move holds in its transaction"
        );
    }
}
