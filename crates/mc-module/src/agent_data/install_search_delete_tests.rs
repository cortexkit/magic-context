use super::*;

fn seed(conn: &Connection) {
    conn.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
        (11,'restored','m1',1,'user','old words'), (13,'restored','m2',2,'user','legacy words'),
        (14,'elsewhere','other',1,'user','keep words');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('restored',1,11),('elsewhere',1,14);").unwrap();
}

#[test]
fn restore_plan_collects_keyed_fts_deletes_for_every_old_row() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    seed(&conn);
    let mut steps = Vec::new();
    crate::search::messages::row_map_tests::assert_fts_seeks(&mut conn, true, |conn| {
        deletes(
            conn,
            &mut steps,
            "message_history_fts",
            "session_id=?1",
            &["restored"],
        )
        .unwrap();
    });
    assert_eq!(steps.len(), 2);
    assert_eq!(
        steps[0].args,
        [SqlValue::Integer(11), SqlValue::Text("restored".into())]
    );
    assert_eq!(
        steps[1].args,
        [SqlValue::Integer(13), SqlValue::Text("restored".into())]
    );
    assert!(steps
        .iter()
        .all(|step| step.sql.contains("rowid=?1 AND session_id=?2")));
}

#[test]
fn restore_resumes_legacy_saved_fts_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = crate::context_db::ContextDb::create_for_tests(&path).unwrap();
    db.with_connection(|conn| {
        seed(conn);
        let plan = move_batches::Plan::default();
        let key = super::key("fixture-cut", "mock", "restored");
        plan.guard(&["restored"]);
        plan.phase("agent_data/delete/message_fts_rowid_map");
        plan.execute("DELETE FROM message_fts_rowid_map WHERE session_id=?1", &[&"restored"]).unwrap();
        plan.phase("agent_data/delete/message_history_fts");
        for _ in 0..2 {
            plan.execute("DELETE FROM \"message_history_fts\" WHERE (rowid) IN (SELECT rowid FROM \"message_history_fts\" WHERE session_id=?1 LIMIT 1)", &[&"restored"]).unwrap();
        }
        crate::move_in::tests::crash_after_phase("stage/ready");
        assert!(plan.stage(conn, &key, json!({"cut":"fixture-cut","session":"restored","harness":"mock"})).is_err());
        assert_eq!(move_batches::record(conn, &key).unwrap().unwrap()["state"], "applying");
        assert!(super::resume(conn, &key).unwrap());
        assert_eq!(move_batches::record(conn, &key).unwrap().unwrap()["state"], "done");
        assert_eq!(conn.query_row("SELECT rowid FROM message_history_fts", [], |r| r.get::<_, i64>(0)).unwrap(), 14);
        assert_eq!(conn.query_row("SELECT fts_rowid FROM message_fts_rowid_map", [], |r| r.get::<_, i64>(0)).unwrap(), 14);
    });
}
