use super::*;

#[test]
fn released_context_steps_keep_their_classifications() {
    let released = include_str!("../testdata/released-context-steps.txt");
    let actual: String = MIGRATIONS
        .iter()
        .map(|migration| match migration.step.harmless {
            None => format!("{} needed\n", migration.step.version),
            Some(reason) => {
                assert!(!reason.trim().is_empty(), "harmless steps need a reason");
                format!("{} harmless\n", migration.step.version)
            }
        })
        .collect();
    assert_eq!(
        actual, released,
        "record new steps without reclassifying released ones"
    );
    assert_eq!(MIGRATIONS.last().unwrap().step.version, SCHEMA_VERSION);
    assert!(MIGRATIONS
        .windows(2)
        .all(|pair| pair[0].step.version < pair[1].step.version));
}

#[test]
fn context_124_indexes_and_mark_commit_together() {
    let mut conn = Connection::open_in_memory().unwrap();
    crate::cjk::register(&conn).unwrap();
    conn.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 123).unwrap();
    let indexes = |conn: &Connection| {
        conn.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN
             ('idx_memory_stage_attempts_session', 'idx_memory_check_attempts_session')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    let migration = MIGRATIONS.iter().find(|m| m.step.version == 124).unwrap();
    conn.execute_batch(
        "CREATE TABLE cortexkit_schema_needed (namespace TEXT PRIMARY KEY, version INTEGER NOT NULL);
         CREATE TRIGGER reject_mark BEFORE INSERT ON cortexkit_schema_needed BEGIN
             SELECT RAISE(ABORT, 'cannot write mark');
         END;",
    ).unwrap();
    assert!(apply(&mut conn, migration)
        .unwrap_err()
        .to_string()
        .contains("cannot write mark"));
    assert_eq!(live_schema_version(&conn).unwrap(), 123);
    assert_eq!(indexes(&conn), 0);

    conn.execute_batch("DROP TRIGGER reject_mark; DROP TABLE cortexkit_schema_needed;")
        .unwrap();
    apply(&mut conn, migration).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 124);
    assert_eq!(indexes(&conn), 2);
    let needed: u32 = conn
        .query_row(
            "SELECT version FROM cortexkit_schema_needed WHERE namespace = 'context'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(needed, 124);
    for table in ["memory_stage_attempts", "memory_check_attempts"] {
        let query = format!(
            "EXPLAIN QUERY PLAN SELECT DISTINCT harness FROM {table} WHERE session_id = ?1"
        );
        let plan: String = conn
            .query_row(&query, ["chat-7"], |row| row.get(3))
            .unwrap();
        assert!(
            plan.contains(&format!("COVERING INDEX idx_{table}_session")),
            "{plan}"
        );
    }
}

#[test]
fn searches_read_an_ahead_store_beside_its_writer_and_an_offline_move_refuses_it() {
    use crate::context_db::ContextDb;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(ContextDb::create(&path).unwrap());
    Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'future', 0)",
            [SCHEMA_VERSION + 1],
        )
        .unwrap();

    let db = ContextDb::open(&path).unwrap();
    // A search whose reader is refused falls back to the shared writer, where
    // it still answers but holds up every chat meanwhile.
    assert!(db.with_search_reader(|conn, _| conn.is_readonly("main").unwrap()));
    assert!(ContextDb::diagnostics_reader(&path).is_ok());
    drop(db);

    let refused = ContextDb::open_for_move(&path).err().unwrap();
    assert!(refused.contains("schema version"), "{refused}");
}
