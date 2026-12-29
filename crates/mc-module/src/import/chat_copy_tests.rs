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

#[tokio::test]
async fn clearing_a_partial_import_removes_its_unreadable_search_warning() {
    use crate::search::{self, background::test_support::Fixture};
    use serde_json::json;

    let f = Fixture::new(4);
    let mut conn = crate::context_db::open_connection(&f.path, Default::default()).unwrap();
    let target = Destination {
        session: f.key.session.clone(),
        harness: f.key.harness.clone(),
        runner: f.key.runner.clone(),
        session_ref: "fixture".into(),
    };
    conn.execute(
        "INSERT INTO mc_import_records(source_harness,source_session,destination_harness,destination_session,state)
            VALUES('pi','old',?1,?2,'in_progress')",
        params![target.harness, target.session],
    )
    .unwrap();

    // An indexer left running elsewhere can still write against the old copy.
    f.client.seal(1..=2, "missing");
    let worker = f.worker();
    worker.mark(&f.key, f.client.mark(None));
    worker.idle(&f.key).await.unwrap();

    let scope = search::Scope {
        harness: &target.harness,
        session: &target.session,
        project: None,
        workspace: None,
        agent: None,
        memory_reader: Default::default(),
        cutoff: i64::MAX,
        visible_messages: None,
        visible_summaries: Vec::new(),
        seen: &Default::default(),
        memory_enabled: false,
        git_commits_enabled: false,
        git_repository: None,
        semantic: None,
    };
    let query = json!({"query": "searchable", "sources": ["message"]});
    let before = search::run(&mut conn, &scope, &query).unwrap();
    assert!(before.contains("Messages 1 to 2"), "{before}");

    clear_partial(&mut conn, &target).unwrap();

    let after = search::run(&mut conn, &scope, &query).unwrap();
    assert!(!after.contains("stored copy"), "{after}");
    assert!(after.starts_with("No results found"), "{after}");
}
