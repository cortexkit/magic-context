use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;
use crate::retire::delete::{delete_session, erase_chat};

use super::fixture_tests::{everything, store, GONE, HARNESS, OTHER};

#[test]
fn erasing_or_retiring_a_chat_removes_only_its_summary_only_records() {
    for erase in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = store(dir.path());
        for chat in [GONE, OTHER] {
            conn.execute(
                "INSERT INTO memory_publications(publication_id,project_path,source_session_id) VALUES (?1,?2,?1)",
                [chat, SUMMARY_ONLY_STAGE_KEY],
            ).unwrap();
            conn.execute(
                "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,
                  stage,session_id,harness,carrier,state,request_json,started_at)
                 VALUES (?1,?2,?1,1,'turn_one',?1,?3,'ck-mc:mock','dispatched','{}',1)",
                [chat, SUMMARY_ONLY_STAGE_KEY, HARNESS],
            ).unwrap();
        }
        if erase {
            erase_chat(&mut conn, GONE, HARNESS.into(), None).unwrap();
        } else {
            delete_session(&mut conn, everything(HARNESS, GONE)).unwrap();
        }
        for table in ["memory_publications", "memory_stage_attempts"] {
            let rows = conn
                .prepare(&format!("SELECT publication_id FROM {table}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(rows, [OTHER], "{table}, erase={erase}");
        }
    }
}
