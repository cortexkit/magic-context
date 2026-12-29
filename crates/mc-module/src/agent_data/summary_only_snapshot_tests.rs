use super::snapshot::{read_for_restore, read_rows};
use crate::context_db::ContextDb;
use crate::memory_levels::SUMMARY_ONLY_STAGE_KEY;

#[test]
fn summary_only_send_records_do_not_travel_in_agent_data_or_restore_carryover() {
    let conn = ContextDb::fresh_in_memory();
    conn.execute(
        "INSERT INTO memory_publications(publication_id,project_path,source_session_id,commit_order)
         VALUES ('finished',?1,'chat',1), ('open',?1,'chat',NULL)",
        [SUMMARY_ONLY_STAGE_KEY],
    ).unwrap();
    conn.execute(
        "INSERT INTO memory_stage_attempts(stage_key,project_path,publication_id,run_attempt,
           stage,session_id,harness,carrier,state,request_json,started_at)
         VALUES ('finished',?1,'finished',1,'turn_one','chat','pi','ck-mc:mock','published','{}',1),
                ('open',?1,'open',1,'turn_one','chat','pi','ck-mc:mock','dispatched','{}',2)",
        [SUMMARY_ONLY_STAGE_KEY],
    )
    .unwrap();
    let wire = read_rows(&conn, "pi", "chat").unwrap();
    let carried = read_for_restore(&conn, "pi", "chat", "[]").unwrap();
    for rows in [wire, carried] {
        assert!(rows.table("memory_publications").is_empty());
        assert!(rows.table("memory_stage_attempts").is_empty());
    }
}
