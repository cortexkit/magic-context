use std::collections::BTreeSet;

use cortexkit_role_compaction::read::Cursor;
use rusqlite::params;

use crate::search::messages::row_map_tests::{assert_model, entry};
use crate::search::messages::{
    forget_from, index,
    test_support::{reconcile, set_watermark},
};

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
