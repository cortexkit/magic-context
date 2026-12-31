use super::*;

use crate::summary::stretch::{fingerprint, writer_input};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[test]
fn runner_name_change_with_same_ids_matches_base_except_the_reply_receipt() {
    let _clock = writer::fixed_clock(writer::Clock::Stop, 1);
    let temp = tempfile::tempdir().unwrap();
    let context = temp.path().join("context.db");
    let state = temp.path().join("sessions.db");
    let db = ContextDb::create_for_tests(&context).unwrap();
    db.with_connection(|conn| conn.execute_batch(
        // SQLite's unused cells may retain bytes from transient move batches.
        // Scrub them in this fixture so the file pin represents stored data.
        "PRAGMA secure_delete=ON;
         UPDATE replica_state SET store_id='12345678901234567890123456789012' WHERE id=1;
         UPDATE schema_migrations SET applied_at=0;
         CREATE TRIGGER fixture_generation AFTER INSERT ON compartment_history_versions BEGIN
             UPDATE compartment_history_versions SET generation='fixture-generation' WHERE session_id=NEW.session_id;
         END;
         INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
           VALUES ('one','opencode2',1,1,1,'same-1','same-1','First','First part','First part',1),
                  ('one','opencode2',2,2,2,'same-2','same-2','Second','Second part','Second part',1);
         INSERT INTO compartment_score_revisions(id,session_id,compartment_id,source_identity,old_importance,new_importance,rubric_version,prompt_hash,model,seed_ids,job_id,batch_id,attempt_id,completed_at,reason)
           VALUES (1,'one',1,'content',50,60,1,'prompt','model','[]','job','batch','attempt',1,'not selected');"
    )).unwrap();
    let summaries = db.compartments("opencode2", "one").unwrap();
    db.with_connection(|conn| conn.execute(
        "INSERT INTO history_stretches(session_id,harness,stretch_index,first_sequence,last_sequence,first_message,last_message,members,input_tokens,input_fingerprint,created_at,p1,p4,written_at)
           VALUES ('one','opencode2',1,1,1,1,1,1,10,?1,1,'Paid full text','Paid short text',1),
                  ('one','opencode2',2,2,2,2,2,1,10,'stale',1,'Obsolete full text','Obsolete short text',1)",
        [fingerprint(&writer_input(&summaries[..1]))],
    )).unwrap();
    db.with_connection(|conn| conn.execute_batch("VACUUM"))
        .unwrap();
    db.with_connection(|conn| conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
        .unwrap();
    let store = Store::open(&state).unwrap();
    let request: MoveRequest = serde_json::from_value(json!({
        "session":{"runner":"thalamus-harness","harness":"claude-code","session":"two"},
        "source_harness":"opencode2", "source_session":"one", "source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "context_window":100_000,"output_reserve":1_000,"tag_floor":42,"now":10,
        "newest":{"ordinal":3,"mid":"same-3","digest":"synthetic"},
        "messages":[{"mid":"same-1","entry":1,"source_entry":1},{"mid":"same-2","entry":2,"source_entry":2},{"mid":"same-3","entry":3,"source_entry":3}]
    })).unwrap();
    let moved = move_in(
        db,
        &store,
        &crate::pass::Settings::default().into(),
        &request,
    )
    .unwrap();
    assert!(moved.view.edits.iter().any(|edit| matches!(&edit.op, cortexkit_role_compaction::view::EditOp::Cut{through} if through == "same-2")));
    drop(store);
    let conn = Connection::open(&context).unwrap();
    let fence = crate::move_batches::record(&conn, &fence_key("claude-code", "two"))
        .unwrap()
        .unwrap();
    assert!(fence.get("previous_move").is_none());
    let stale: String = conn.query_row("SELECT input_fingerprint FROM history_stretches WHERE session_id='two' AND stretch_index=2", [], |r| r.get(0)).unwrap();
    assert_eq!(stale, "stale");
    drop(conn);
    let without_receipt = temp.path().join("without-receipt.db");
    let conn = Connection::open(&state).unwrap();
    // Both builds run this exact same projection and compact the file so
    // page layout cannot reflect the one deliberately excluded member.
    conn.execute("UPDATE sessions SET state=json_remove(state,'$.move_reply') WHERE runner=?1 AND harness=?2 AND session=?3",
        params![request.session.runner, request.session.harness, request.session.session]).unwrap();
    conn.execute("VACUUM INTO ?1", [without_receipt.to_str().unwrap()])
        .unwrap();
    // The full-store pin guards this schema's layout and data. Equality
    // with the schema-113 mover is checked separately by its projected pin.
    compare_pin(
        "MC_CAPTURE_MOVE_COMPAT",
        include_str!("../../testdata/harness-change-move-127/same-id-bytes.sha256"),
        [
            ("context.db rows", canonical_context(&context, false)),
            (
                "sessions.db without move_reply",
                std::fs::read(without_receipt).unwrap(),
            ),
            ("reply", serde_json::to_vec(&moved).unwrap()),
            ("view", serde_json::to_vec(&moved.view).unwrap()),
            ("fence", serde_json::to_vec::<Value>(&fence).unwrap()),
        ],
    );
    // Compare the old layout on a copy: rolling back restores the older
    // index definitions while the full-store hash still covers the current schema.
    let restored = temp.path().join("context-for-legacy-pin.db");
    Connection::open(&context)
        .unwrap()
        .execute("VACUUM INTO ?1", [restored.to_str().unwrap()])
        .unwrap();
    crate::context_db::rewind_126_for_tests(&restored);
    crate::context_db::rollback_context_125(&restored).unwrap();
    crate::context_db::rollback_context_124(&restored).unwrap();
    crate::context_db::rollback_context_123(&restored).unwrap();
    crate::context_db::rollback_context_122(&restored).unwrap();
    crate::context_db::rollback_context_121(&restored).unwrap();
    crate::context_db::rollback_context_120(&restored).unwrap();
    crate::context_db::rollback_context_119(&restored).unwrap();
    crate::context_db::rollback_context_118(&restored).unwrap();
    crate::context_db::rollback_context_117(&restored).unwrap();
    compare_pin(
        "MC_CAPTURE_SAME_ID_113",
        include_str!("../../testdata/harness-change-move/same-id-113.sha256"),
        [(
            "context.db projected rows",
            canonical_context(&restored, true),
        )],
    );
}

fn canonical_context(path: &std::path::Path, only_113: bool) -> Vec<u8> {
    use rusqlite::types::Value::Text;

    use crate::context_migrations::{retire_114, tests_115, KEEPER_TABLES};
    use crate::move_batches::GUARD;
    use crate::retire::rows::PLAN_EPOCH_KEY;

    let conn = Connection::open(path).unwrap();
    let mut list = conn
        .prepare("SELECT name FROM pragma_table_list WHERE schema='main' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = list
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut image = Vec::new();
    let newer_table = |name: &str| {
        retire_114::TABLES.contains(&name)
            || tests_115::TABLES.contains(&name)
            || KEEPER_TABLES.contains(&name)
    };
    for table in tables {
        if only_113 && newer_table(table.as_str()) {
            continue;
        }
        // Pin both the inventory and the full physical column list. A new
        // table or column changes this hash even when it contains no data.
        let name = crate::move_batches::quoted(&table);
        let mut stmt = conn.prepare(&format!("SELECT * FROM {name}")).unwrap();
        let columns = stmt.column_count();
        let names = stmt.column_names().map(str::to_owned).collect::<Vec<_>>();
        let rows = stmt
            .query_map([], |row| {
                (0..columns)
                    .map(|column| row.get::<_, rusqlite::types::Value>(column))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut rows: Vec<_> = rows
            .into_iter()
            .filter_map(|mut row| {
                if only_113 {
                    match (table.as_str(), row.as_mut_slice()) {
                        ("sqlite_schema", [_, Text(name), Text(owner), ..])
                            if newer_table(owner.as_str())
                                || matches!(
                                    name.as_str(),
                                    "memories_keeper_purge" | "memories_keeper_supersede"
                                ) =>
                        {
                            return None
                        }
                        ("sqlite_schema", [_, _, _, page, _]) => {
                            // SQLite can move a table or index to a different
                            // page without changing its catalog definition.
                            *page = rusqlite::types::Value::Integer(0);
                        }
                        ("schema_migrations", [rusqlite::types::Value::Integer(114..=116), ..]) => {
                            return None
                        }
                        ("schema_migrations_meta", [Text(key), Text(value)]) => {
                            if key == PLAN_EPOCH_KEY {
                                return None;
                            }
                            if [
                                crate::move_in::RUNNER_PROGRESS_PREFIX,
                                crate::move_renumber::PROGRESS_PREFIX,
                                crate::move_in::REKEY_PROGRESS_PREFIX,
                                "agent_data_install:",
                            ]
                            .iter()
                            .any(|prefix| key.starts_with(prefix))
                            {
                                if let Ok(Value::Object(mut members)) = serde_json::from_str(value)
                                {
                                    members.remove(GUARD);
                                    let mut canonical = Value::Object(members);
                                    canonical.sort_all_objects();
                                    *value = canonical.to_string();
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some(format!("{row:?}"))
            })
            .collect();
        rows.sort_unstable();
        image.push((table, names, rows));
    }
    serde_json::to_vec(&image).unwrap()
}

fn read(path: &std::path::Path) -> Vec<u8> {
    Connection::open(path)
        .unwrap()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    std::fs::read(path).unwrap()
}

fn compare_pin<const N: usize>(capture: &str, expected: &str, bytes: [(&str, Vec<u8>); N]) {
    let actual: String = bytes
        .into_iter()
        .map(|(label, bytes)| format!("{:x}  {label}\n", Sha256::digest(bytes)))
        .collect();
    if let Some(path) = std::env::var_os(capture) {
        std::fs::write(path, &actual).unwrap();
    } else {
        assert_eq!(actual, expected);
    }
}

pub(super) fn runner_only_request() -> MoveRequest {
    serde_json::from_value(json!({
        "session":{"runner":"target-runner","harness":"opencode2","session":"shared"},
        "source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "context_window":100_000,"output_reserve":1_000,"now":10,
        "newest":{"ordinal":1,"mid":"same-1","digest":"synthetic"},
        "messages":[{"mid":"same-1","entry":1,"source_entry":1}]
    }))
    .unwrap()
}

#[test]
fn runner_only_move_refuses_an_empty_chat_without_writing_either_store() {
    let temp = tempfile::tempdir().unwrap();
    let context = temp.path().join("context.db");
    let state = temp.path().join("sessions.db");
    let db = ContextDb::create_for_tests(&context).unwrap();
    let store = Store::open(&state).unwrap();
    store
        .save(
            &SessionRef::new("source-runner", "opencode2", "shared"),
            &crate::store::Durable {
                version: 5,
                ..Default::default()
            },
        )
        .unwrap();
    let before = [read(&context), read(&state)];
    let error = move_in(
        db,
        &store,
        &crate::pass::Settings::default().into(),
        &runner_only_request(),
    )
    .unwrap_err();
    assert_eq!(
        error,
        "invalid_request: A move must change the harness or the session name; use rekey-runner to change only the runner."
    );
    assert!([read(&context), read(&state)] == before);
}

#[test]
fn runner_only_move_refuses_before_checking_for_occupied_context() {
    let temp = tempfile::tempdir().unwrap();
    let context = temp.path().join("context.db");
    let state = temp.path().join("sessions.db");
    let db = ContextDb::create_for_tests(&context).unwrap();
    let store = Store::open(&state).unwrap();
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO notes(session_id,harness,content,created_at,updated_at) VALUES ('shared','opencode2','Occupied',1,1); PRAGMA wal_checkpoint(TRUNCATE)"
    )).unwrap();
    let before = [read(&context), read(&state)];
    let error = move_in(
        db,
        &store,
        &crate::pass::Settings::default().into(),
        &runner_only_request(),
    )
    .unwrap_err();
    assert_eq!(error, format!("invalid_request: {RUNNER_ONLY_GUIDANCE}"));
    assert!([read(&context), read(&state)] == before);
}
