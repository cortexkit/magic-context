//! Migration 114 (`session_agent`) and its offline rollback.

use super::*;
use crate::context_db::{live_schema_version, ContextDb, FRESH_SCHEMA};

fn store_at_113(path: &std::path::Path) -> Connection {
    let mut conn = Connection::open(path).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    let found = live_schema_version(&conn).unwrap();
    assert_eq!(upgrade_through(&mut conn, found, 113).unwrap(), 113);
    conn
}

fn has_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'session_agent')",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

/// A store shaped like a long-lived one: several sessions with summaries,
/// tags and searchable messages, and project memories.
fn populate(conn: &Connection, sessions: i64, tags_per_session: i64) {
    conn.execute(
        "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < ?1),
              q(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM q WHERE n < 400)
         INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                                   title, content, created_at)
         SELECT 'ses_' || s.n, 'opencode', q.n, q.n * 10, q.n * 10 + 9, 'Work ' || q.n,
                'Summary ' || q.n, q.n * 1000
           FROM s, q",
        [sessions],
    )
    .unwrap();
    conn.execute(
        "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < ?1),
              t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < ?2)
         INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
         SELECT 'ses_' || s.n, 'opencode', 'msg_' || t.n, 'message', t.n, 100
           FROM s, t",
        params![sessions, tags_per_session],
    )
    .unwrap();
}

fn rows(conn: &Connection) -> Vec<String> {
    conn.prepare(
        "SELECT json_array('c', id, session_id, harness, sequence, title, content) FROM compartments
         UNION ALL SELECT json_array('t', id, session_id, tag_number) FROM tags
         UNION ALL SELECT json_array('m', version, applied_at, description) FROM schema_migrations
         ORDER BY 1",
    )
    .unwrap()
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap()
}

#[test]
fn migration_114_payload_only_creates_the_table_and_index() {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};

    static SQL: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let migration = MIGRATIONS.iter().find(|m| m.version == 114).unwrap();
    let mut conn = Connection::open_in_memory().unwrap();
    conn.trace_v2(
        TraceEventCodes::SQLITE_TRACE_STMT,
        Some(|event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(_, sql) = event {
                SQL.lock().unwrap().push(sql.trim().to_owned());
            }
        }),
    )
    .unwrap();
    let tx = conn.transaction().unwrap();
    (migration.up)(&tx).unwrap();
    tx.commit().unwrap();

    let sql = SQL.lock().unwrap();
    assert_eq!(sql.len(), 4, "{sql:#?}");
    assert!(sql[1].starts_with("CREATE TABLE session_agent"), "{sql:#?}");
    assert!(
        sql[2].starts_with("CREATE INDEX idx_session_agent_agent_id"),
        "{sql:#?}"
    );
}

#[test]
fn migration_114_upgrades_a_populated_113_store_and_keeps_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let conn = store_at_113(&path);
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    populate(&conn, 50, 4_000);
    let before = rows(&conn);
    drop(conn);

    let start = std::time::Instant::now();
    let db = ContextDb::open(&path).unwrap();
    eprintln!(
        "Migration 114 on 50 sessions, 20,000 summaries and 200,000 tags (ContextDb::open): {:?}",
        start.elapsed()
    );
    db.with_connection(|conn| {
        assert_eq!(live_schema_version(conn).unwrap(), 114);
        assert!(has_table(conn));
        let after = rows(conn);
        // Every earlier row is unchanged; the history gains migration 114.
        let added: Vec<&String> = after.iter().filter(|row| !before.contains(row)).collect();
        assert_eq!(added.len(), 1, "{added:?}");
        assert!(added[0].starts_with("[\"m\",114,"), "{added:?}");
        assert!(before.iter().all(|row| after.contains(row)));
    });
}

#[test]
fn migration_114_fresh_store_has_the_session_agent_schema() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        assert_eq!(live_schema_version(conn).unwrap(), 114);
        let columns = conn
            .prepare(
                "SELECT name, type, \"notnull\", COALESCE(dflt_value, ''), pk
                   FROM pragma_table_info('session_agent') ORDER BY cid",
            )
            .unwrap()
            .query_map([], |row| {
                Ok(format!(
                    "{} {} {} {} {}",
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            columns,
            [
                "runner TEXT 1  1",
                "harness TEXT 1  2",
                "session TEXT 1  3",
                "agent_id TEXT 1  0",
                "role TEXT 1  0",
                "first_seen_at INTEGER 1  0",
                "gone_seen_at INTEGER 0  0",
            ]
        );
        let index = conn
            .prepare(
                "SELECT i.name FROM pragma_index_list('session_agent') AS l,
                      pragma_index_info(l.name) AS i WHERE l.origin = 'c' ORDER BY i.seqno",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(index, ["agent_id"]);
        let refused = conn.execute(
            "INSERT INTO session_agent VALUES ('r', 'h', 's', 'a', 'worker', 1, NULL)",
            [],
        );
        assert!(refused.is_err(), "a role other than head or delegated");
    });
}

#[test]
fn rollback_114_drops_only_the_table_and_its_migration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store_at_113(&path);
    populate(&conn, 3, 10);
    conn.execute("INSERT INTO schema_migrations (version, applied_at, description) VALUES (10001, 17, 'fork')", [])
        .unwrap();
    let before = rows(&conn);
    let schema = |conn: &Connection| -> Vec<String> {
        conn.prepare("SELECT type || ' ' || name FROM sqlite_schema ORDER BY 1")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let schema_before = schema(&conn);
    assert_eq!(upgrade(&mut conn, 113).unwrap(), 114);
    conn.execute(
        "INSERT INTO session_agent VALUES ('thalamus', 'opencode', 'ses_1', 'agent_1', 'head', 5, NULL)",
        [],
    )
    .unwrap();
    drop(conn);

    let start = std::time::Instant::now();
    assert_eq!(rollback_context_114(&path).unwrap(), 1);
    eprintln!("Rollback 114 -> 113: {:?}", start.elapsed());
    let mut conn = Connection::open(&path).unwrap();
    let found = live_schema_version(&conn).unwrap();
    assert_eq!(found, 113);
    assert_eq!(upgrade_through(&mut conn, found, 113).unwrap(), 113);
    assert!(!has_table(&conn));
    assert_eq!(rows(&conn), before);
    assert_eq!(schema(&conn), schema_before);
}

#[test]
fn rollback_114_failure_after_drop_leaves_a_usable_114_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create(&path).unwrap());
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refuse_114_delete BEFORE DELETE ON schema_migrations
             WHEN OLD.version = 114 AND NOT EXISTS (
                 SELECT 1 FROM sqlite_schema WHERE name = 'session_agent'
             ) BEGIN SELECT RAISE(ABORT, 'injected after DROP'); END;",
        )
        .unwrap();

    let error = rollback_context_114(&path).unwrap_err();
    assert!(error.contains("injected after DROP"), "{error}");
    let db = ContextDb::open_background(&path).unwrap();
    db.with_connection(|conn| {
        assert_eq!(live_schema_version(conn).unwrap(), 114);
        assert!(has_table(conn));
    });
}

#[test]
fn rollback_114_check_sees_a_migration_committed_only_to_wal_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut writer = store_at_113(&path);
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    let main_file = std::fs::read(&path).unwrap();

    // Keep the writer open so closing its connection cannot checkpoint 114.
    assert_eq!(upgrade(&mut writer, 113).unwrap(), 114);
    assert_eq!(std::fs::read(&path).unwrap(), main_file);
    check_rollback_context_114(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), main_file);
}

#[test]
fn rollback_114_refuses_the_wrong_version_or_a_missing_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store_at_113(&path);
    let error = rollback_context_114(&path).unwrap_err();
    assert!(error.contains("found 113"), "{error}");
    let error = check_rollback_context_114(&path).unwrap_err();
    assert!(error.contains("found 113"), "{error}");
    assert_eq!(upgrade(&mut conn, 113).unwrap(), 114);
    conn.execute_batch("DROP TABLE session_agent").unwrap();
    let error = rollback_context_114(&path).unwrap_err();
    assert!(error.contains("session_agent is missing"), "{error}");
    assert_eq!(live_schema_version(&conn).unwrap(), 114);
}
