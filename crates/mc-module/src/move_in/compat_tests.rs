use super::*;
use crate::summary::stretch::{fingerprint, writer_input};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[test]
fn runner_same_id_identity_preserves_base_database_reply_and_view_bytes() {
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
    let images = std::env::var_os("MC_CAPTURE_MOVE_IMAGES").map(std::path::PathBuf::from);
    if let Some(dir) = &images {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::copy(&context, dir.join("before.db")).unwrap();
    }
    let store = Store::open(&state).unwrap();
    let request: MoveRequest = serde_json::from_value(json!({
        "session":{"runner":"thalamus-harness","harness":"claude-code","session":"two"},
        "source_harness":"opencode2", "source_session":"one", "source_runner_entries":true,
        "preset":"head","model":{"provider":"test","model":"model"},
        "rules":{"signed_parts":"none","history_edit_cost":"suffix"},
        "context_window":100_000,"output_reserve":1_000,"tag_floor":42,"now":10,
        "newest":{"ordinal":2,"mid":"same-2","digest":"synthetic"},
        "messages":[{"mid":"same-1","entry":1,"source_entry":1},{"mid":"same-2","entry":2,"source_entry":2}]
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
    let read = |path| {
        Connection::open(path)
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        std::fs::read(path).unwrap()
    };
    let conn = Connection::open(&context).unwrap();
    let fence = crate::move_batches::record(&conn, &fence_key("claude-code", "two"))
        .unwrap()
        .unwrap();
    assert!(fence.get("previous_move").is_none());
    let stale: String = conn.query_row("SELECT input_fingerprint FROM history_stretches WHERE session_id='two' AND stretch_index=2", [], |r| r.get(0)).unwrap();
    assert_eq!(stale, "stale");
    drop(conn);
    if let Some(dir) = &images {
        std::fs::write(dir.join("after.db"), read(&context)).unwrap();
    }
    let actual: String = [
        ("context.db", read(&context)),
        ("sessions.db", read(&state)),
        ("reply", serde_json::to_vec(&moved).unwrap()),
        ("view", serde_json::to_vec(&moved.view).unwrap()),
        ("fence", serde_json::to_vec::<Value>(&fence).unwrap()),
    ]
    .into_iter()
    .map(|(label, bytes)| format!("{:x}  {label}\n", Sha256::digest(bytes)))
    .collect();
    if let Some(path) = std::env::var_os("MC_CAPTURE_MOVE_COMPAT") {
        std::fs::write(path, &actual).unwrap();
    } else {
        assert_eq!(
            actual,
            include_str!("../../testdata/harness-change-move/same-id-bytes.sha256")
        );
    }
}
