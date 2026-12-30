use crate::context_db::{live_schema_version, rollback_context_124, ContextDb, SCHEMA_VERSION};
use crate::context_migrations::summary_search_123::*;
use rusqlite::{Connection, OpenFlags};

fn matches(conn: &Connection, query: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM compartments_fts WHERE compartments_fts MATCH ?1",
        [query],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn migration_123_uses_bounded_restartable_backfill_and_live_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create(&path).unwrap());
    crate::context_db::rewind_126_for_tests(&path);
    crate::context_db::rollback_context_125(&path).unwrap();
    rollback_context_124(&path).unwrap();
    rollback_context_123(&path).unwrap();
    let old = crate::context_db::open_connection(&path, OpenFlags::default()).unwrap();
    assert_eq!(live_schema_version(&old).unwrap(), 122);
    old.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<410)
         INSERT INTO compartments(id,session_id,sequence,start_message,end_message,title,content,p1,created_at)
         SELECT i,'old',i,i,i,'Compartment', 'Legacy body', '田中日本語 olderterm',0 FROM n;",
    ).unwrap();
    drop(old);
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        assert_eq!(live_schema_version(conn).unwrap(), i64::from(SCHEMA_VERSION));
        assert_eq!(matches(conn, "olderterm"), 0, "opening did not index old text");
        conn.execute_batch(
            "UPDATE compartments SET p1='changedterm' WHERE id=2;
             DELETE FROM compartments WHERE id=3;
             INSERT INTO compartments(session_id,sequence,start_message,end_message,title,content,created_at)
             VALUES ('new',1,1,1,'seedling', 'Growing beets',0);",
        ).unwrap();
        assert_eq!(matches(conn, "changedterm"), 1);
        assert_eq!(matches(conn, "grow beet"), 1);
        assert!(!crate::upkeep::summary_fts::batch(conn).unwrap());
        let count = matches(conn, "olderterm");
        assert!((1..=200).contains(&count), "indexed {count} in one batch");
    });
    drop(db);
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        while !crate::upkeep::summary_fts::batch(conn).unwrap() {}
        assert_eq!(matches(conn, "olderterm"), 408);
        assert_eq!(
            matches(conn, &crate::search::text::sanitize_fts_query("日本語")),
            408
        );
        assert_eq!(
            matches(conn, "changedterm"),
            1,
            "backfill did not duplicate the live write"
        );
        conn.execute_batch("DELETE FROM compartments WHERE id=2")
            .unwrap();
        // One vector of a stretch's messages and the one of its summary.
        for window in [1, crate::chunk_embedding::SUMMARY_WINDOW] {
            conn.execute(
                "INSERT INTO compartment_chunk_embeddings(compartment_id, session_id, project_path, harness,
                     window_index, start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at)
                 VALUES (4,'old','p','opencode',?1,4,4,'h','m',1,x'0000803f',0)",
                [window as i64],
            )
            .unwrap();
        }
        assert_eq!(matches(conn, "changedterm"), 0);
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name='compartments_fts_content'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    });
    drop(db);
    crate::context_db::rewind_126_for_tests(&path);
    crate::context_db::rollback_context_125(&path).unwrap();
    rollback_context_124(&path).unwrap();
    check_rollback_context_123(&path).unwrap();
    rollback_context_123(&path).unwrap();
    let old = crate::context_db::open_connection(&path, OpenFlags::default()).unwrap();
    assert_eq!(live_schema_version(&old).unwrap(), 122);
    assert_eq!(
        old.query_row("SELECT count(*) FROM compartments", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        409
    );
    // Version 122 would take the summary's vector for one of the messages'.
    assert_eq!(
        old.query_row(
            "SELECT json_group_array(window_index) FROM compartment_chunk_embeddings",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "[1]"
    );
    assert_eq!(
        old.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'compartments_fts%'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}
