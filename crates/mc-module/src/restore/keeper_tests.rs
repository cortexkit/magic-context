use crate::context_db::ContextDb;
use crate::dreamer::tasks::keeper::session::recover_started;

#[test]
fn restored_keeper_cohorts_cannot_apply_saved_verdicts_at_startup() {
    let db = ContextDb::in_memory_lab().unwrap();
    db.with_connection(|db| {
        db.execute_batch(
            "INSERT INTO keeper_passes(run_id,project_id,pass_date,project_folder,status) VALUES
                ('night','project','2026-12-26','/test','open'),
                ('before','project','2026-12-25','/test','finalized');
             INSERT INTO keeper_sessions(run_id,session_index,status) VALUES
                ('night',0,'started'), ('night',1,'planned'), ('night',2,'finalized'),
                ('before',0,'finalized');
             INSERT INTO keeper_session_memories(run_id,session_index,memory_id,position,shown,reserved,revision) VALUES
                ('night',0,1,1,1,0,1), ('night',1,2,1,0,1,NULL), ('night',2,3,1,1,0,1);
             INSERT INTO keeper_verdicts(run_id,session_index,memory_id,verdict_json,route_json) VALUES
                ('night',0,1,'{}','{}'), ('night',2,3,'{}','{}');
             INSERT INTO keeper_receipts(run_id,session_index,memory_id,status) VALUES
                ('night',2,3,'applied');
             INSERT INTO keeper_daily_slots(project_id,pass_date,memory_id) VALUES
                ('project','2026-12-26',1), ('project','2026-12-26',3);",
        ).unwrap();
    });
    assert_eq!(recover_started(&db).unwrap().len(), 1);
    super::dreams::take_over(&db, "restore:run:test", 1_798_286_430_000, || None).unwrap();
    assert!(recover_started(&db).unwrap().is_empty());

    db.with_connection(|db| {
        let rows = |sql| -> Vec<String> {
            db.prepare(sql).unwrap()
                .query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<_>>().unwrap()
        };
        assert_eq!(rows("SELECT run_id || ':' || status FROM keeper_passes ORDER BY run_id"),
            ["before:finalized", "night:closed"]);
        assert_eq!(rows("SELECT run_id || ':' || session_index || ':' || status FROM keeper_sessions ORDER BY run_id,session_index"),
            ["before:0:finalized", "night:0:closed", "night:1:closed", "night:2:finalized"]);
        assert_eq!(rows("SELECT memory_id || ':' || shown || ':' || reserved FROM keeper_session_memories ORDER BY memory_id"),
            ["1:1:0", "2:0:0", "3:1:0"]);
        assert_eq!(rows("SELECT CAST(memory_id AS TEXT) FROM keeper_verdicts ORDER BY memory_id"), ["1", "3"]);
        assert_eq!(rows("SELECT memory_id || ':' || status FROM keeper_receipts"), ["3:applied"]);
        assert_eq!(rows("SELECT CAST(memory_id AS TEXT) FROM keeper_daily_slots ORDER BY memory_id"), ["1", "3"]);
        assert_eq!(rows("SELECT CAST(charged_count AS TEXT) FROM keeper_daily_slot_counts"), ["2"]);
    });
}
