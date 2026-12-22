use super::*;

#[test]
fn import_retry_clears_its_orphaned_fts_rows_by_rowid() {
    let mut conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch("INSERT INTO schema_migrations_meta(key,value) VALUES ('message_fts_rowid_cleanup_done','1');
        INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
            VALUES('pi','old','mock','retry','in_progress');
        INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content) VALUES
            (12,'retry','m1',1,'user','mapped old'),(13,'retry','m2',2,'user','unmapped old'),
            (15,'elsewhere','other',1,'user','other chat');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES ('retry',1,12),('elsewhere',1,15);").unwrap();
    let target = Destination {
        session: "retry".into(),
        harness: "mock".into(),
        runner: "runner".into(),
        session_ref: "fixture".into(),
    };
    crate::search::messages::row_map_tests::assert_fts_seeks(&mut conn, true, |conn| {
        clear_partial(conn, &target).unwrap();
    });
    assert_eq!(
        conn.query_row("SELECT rowid FROM message_history_fts", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        15
    );
    assert_eq!(
        conn.query_row("SELECT fts_rowid FROM message_fts_rowid_map", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        15
    );
}
