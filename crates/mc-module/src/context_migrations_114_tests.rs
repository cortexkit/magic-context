//! Migration 114 (`session_agent`) and its offline rollback.

use super::*;
use crate::context_db::{live_schema_version, ContextDb, FRESH_SCHEMA};

#[test]
fn checkpoint_flush_readback_for_context_schema_rollback_openers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(ContextDb::create(&path).unwrap());
    let writer = open_rollback_store(&path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    crate::sqlite_checkpoint::assert_readback(&writer, "context schema rollback writer");
    let reader = open_rollback_store(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let checkpoint_fullfsync: i32 = reader
        .pragma_query_one(None, "checkpoint_fullfsync")
        .unwrap();
    assert_eq!(checkpoint_fullfsync, 0, "read-only rollback preflight");
}

/// A store at schema version 113, made as the module made one before
/// migration 114.
pub(crate) fn store_at_113(path: &std::path::Path) -> Connection {
    let mut conn = Connection::open(path).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    let found = live_schema_version(&conn).unwrap();
    assert_eq!(upgrade_through(&mut conn, found, 113).unwrap(), 113);
    conn
}

pub(crate) fn store_at_114(path: &Path) -> Connection {
    let mut conn = store_at_113(path);
    upgrade_113_to_114(&mut conn);
    conn
}

fn upgrade_113_to_114(conn: &mut Connection) {
    assert_eq!(upgrade_through(conn, 113, 114).unwrap(), 114);
}

/// Keep the seeded data while preparing a schema-114 rollback fixture.
pub(crate) fn discard_empty_import_tables(path: &Path) {
    crate::context_db::rollback_context_123(path).unwrap();
    crate::context_db::rollback_context_122(path).unwrap();
    crate::context_db::rollback_context_121(path).unwrap();
    crate::context_db::rollback_context_120(path).unwrap();
    crate::context_db::rollback_context_119(path).unwrap();
    crate::context_db::rollback_context_118(path).unwrap();
    crate::context_db::rollback_context_117(path).unwrap();
    Connection::open(path)
        .unwrap()
        .execute_batch(include_str!(
            "../tests/fixtures/context-114-from-current.sql"
        ))
        .unwrap();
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
         UNION ALL SELECT json_array('k', key, value) FROM schema_migrations_meta
         ORDER BY 1",
    )
    .unwrap()
    .query_map([], |row| row.get::<_, String>(0))
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap()
}

fn schema(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT type || ' ' || name FROM sqlite_schema ORDER BY 1")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn migration_114_adds_its_tables_and_their_indexes_and_no_fence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store_at_113(&path);
    let before = schema(&conn);
    upgrade_113_to_114(&mut conn);
    let added: Vec<String> = schema(&conn)
        .into_iter()
        .filter(|name| !before.contains(name))
        .collect();
    let mut expected = vec![
        "index idx_session_agent_agent_id".to_owned(),
        "index idx_session_agent_session".to_owned(),
        "index sqlite_autoindex_session_agent_1".to_owned(),
        "index sqlite_autoindex_retire_chats_1".to_owned(),
        "index sqlite_autoindex_retire_refs_1".to_owned(),
        "table session_agent".to_owned(),
        "table retire_chats".to_owned(),
        "table retire_refs".to_owned(),
    ];
    expected.sort();
    assert_eq!(added, expected);
}

#[test]
fn migration_114_upgrades_a_populated_113_store_and_keeps_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store_at_113(&path);
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    populate(&conn, 50, 4_000);
    let before = rows(&conn);
    let start = std::time::Instant::now();
    upgrade_113_to_114(&mut conn);
    eprintln!(
        "Migration 114 on 50 sessions, 20,000 summaries and 200,000 tags: {:?}",
        start.elapsed()
    );
    assert_eq!(live_schema_version(&conn).unwrap(), 114);
    assert!(has_table(&conn));
    // As sets: 220,000 rows compared pairwise in vectors took minutes on a slow machine.
    let before: std::collections::BTreeSet<String> = before.into_iter().collect();
    let after: std::collections::BTreeSet<String> = rows(&conn).into_iter().collect();
    let added: Vec<&String> = after.difference(&before).collect();
    assert_eq!(added.len(), 1, "{added:?}");
    assert!(added[0].starts_with("[\"m\",114,"), "{added:?}");
    assert!(before.is_subset(&after));
}

#[test]
fn migration_114_fresh_store_and_an_upgraded_113_store_have_the_same_retire_schema() {
    let dir = tempfile::tempdir().unwrap();
    let mut upgraded = store_at_113(&dir.path().join("upgraded.db"));
    upgrade_113_to_114(&mut upgraded);
    let fresh = ContextDb::create(&dir.path().join("fresh.db")).unwrap();
    let retire_schema = |conn: &Connection| -> Vec<(String, String, Option<String>)> {
        conn.prepare(
            "SELECT type, name, sql FROM sqlite_schema
              WHERE tbl_name IN ('session_agent', 'retire_chats', 'retire_refs') ORDER BY type, name",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let from_upgrade = retire_schema(&upgraded);
    assert_eq!(from_upgrade.len(), 8, "{from_upgrade:?}");
    fresh.with_connection(|conn| assert_eq!(retire_schema(conn), from_upgrade));
}

#[test]
fn migration_114_fresh_store_has_the_session_agent_schema() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        assert_eq!(live_schema_version(conn).unwrap(), i64::from(SCHEMA_VERSION));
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
            ]
        );
        let index = conn
            .prepare(
                "SELECT i.name FROM pragma_index_list('session_agent') AS l,
                      pragma_index_info(l.name) AS i WHERE l.origin = 'c' ORDER BY l.name, i.seqno",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(index, ["agent_id", "session"]);
        let insert = |agent: &str, role: &str| {
            conn.execute(
                "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
                 VALUES ('r', 'h', 's', ?1, ?2, 1)",
                rusqlite::params![agent, role],
            )
        };
        assert!(
            insert("a", "worker").is_err(),
            "a role other than head or delegated"
        );
        assert!(insert("", "head").is_err(), "an empty agent id");
        assert!(insert("  ", "head").is_err(), "a blank agent id");
        let decide = |session: &str, state: &str, reason: Option<&str>| {
            conn.execute(
                "INSERT INTO retire_chats (session, agent_id, state, reason, state_at)
                 VALUES (?1, 'a', ?2, ?3, 1)",
                rusqlite::params![session, state, reason],
            )
        };
        assert!(
            decide("s1", "recorded", None).is_err(),
            "a state other than the four"
        );
        assert!(
            decide("s2", "left_stored", None).is_err(),
            "left stored without a reason"
        );
        assert!(
            decide("s3", "left_stored", Some("guess")).is_err(),
            "an unknown reason"
        );
        assert!(
            decide("s4", "deleted", Some("store_not_known")).is_err(),
            "a reason on a delete"
        );
        assert!(decide("", "deleted", None).is_err(), "an empty chat id");
        for (n, reason) in [
            "not_caught_up",
            "held_by_another",
            "record_disagrees",
            "store_not_known",
            "list_unknown",
        ]
        .into_iter()
        .enumerate()
        {
            decide(&format!("s5-{n}"), "left_stored", Some(reason)).unwrap();
        }
        decide("s6", "deleting", None).unwrap();
        decide("s7", "parked", None).unwrap();
        let found = |reference: &str, found: &str| {
            conn.execute(
                "INSERT INTO retire_refs (ref_kind, ref, found, seen_at) VALUES ('pi-session', ?1, ?2, 1)",
                rusqlite::params![reference, found],
            )
        };
        found("r1", "nothing_stored_here").unwrap();
        found("r2", "journal_unreadable").unwrap();
        assert!(found("r3", "deleted").is_err(), "an unknown finding");
    });
}

#[test]
fn rollback_114_removes_the_table_its_fences_and_every_retire_record_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let mut conn = store_at_113(&path);
    populate(&conn, 3, 10);
    conn.execute("INSERT INTO schema_migrations (version, applied_at, description) VALUES (10001, 17, 'fork')", [])
        .unwrap();
    let before = rows(&conn);
    let schema_before = schema(&conn);
    upgrade_113_to_114(&mut conn);
    conn.execute_batch(
        "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
             VALUES ('thalamus', 'opencode', 'ses_1', 'agent_1', 'head', 5);
         INSERT INTO retire_chats (session, agent_id, state, state_at)
             VALUES ('ses_2', 'agent_1', 'deleted', 6);
         INSERT INTO retire_refs (ref_kind, ref, found, seen_at)
             VALUES ('pi-session', 'ref_3', 'nothing_stored_here', 7);
         INSERT INTO schema_migrations_meta (key, value) VALUES
             ('retire_scrub:[\"s1\"]', '{}');",
    )
    .unwrap();
    drop(conn);

    let start = std::time::Instant::now();
    // The store records a deleted chat: the rollback runs only when that
    // record is given up.
    assert!(rollback_context_114(&path).is_err());
    assert_eq!(rollback_context_114_with(&path, true).unwrap(), 1);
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
    store_at_114(&path)
        .execute_batch(
            "CREATE TRIGGER refuse_114_delete BEFORE DELETE ON schema_migrations
             WHEN OLD.version = 114 AND NOT EXISTS (
                 SELECT 1 FROM sqlite_schema WHERE name = 'session_agent'
             ) BEGIN SELECT RAISE(ABORT, 'injected after DROP'); END;",
        )
        .unwrap();

    let error = rollback_context_114(&path).unwrap_err();
    assert!(error.contains("injected after DROP"), "{error}");
    let conn = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 114);
    assert!(has_table(&conn));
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
    upgrade_113_to_114(&mut writer);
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
    upgrade_113_to_114(&mut conn);
    conn.execute_batch("DROP TABLE session_agent").unwrap();
    let error = rollback_context_114(&path).unwrap_err();
    assert!(error.contains("session_agent is missing"), "{error}");
    assert_eq!(live_schema_version(&conn).unwrap(), 114);
}

#[test]
fn rollback_114_clears_the_retire_mark_from_the_stored_memory_contexts() {
    use cortexkit_role_compaction::read::SessionRef;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let marked = SessionRef::new("r", "pi", "gone");
    let plain = SessionRef::new("r", "pi", "live");
    let mut context: crate::memory_profile::MemoryContext = serde_json::from_value(
        serde_json::json!({"profile": {"state": "resolved"}, "stamp": null}),
    )
    .unwrap();
    store.keep_memory_context(&plain, context.clone());
    context.agent_gone = true;
    store.keep_memory_context(&marked, context);
    drop(store);
    assert_eq!(crate::store::rollback_agent_gone(&path).unwrap(), 1);
    let store = crate::store::Store::open(&path).unwrap();
    assert!(!store.memory_context(&marked).unwrap().agent_gone);
    assert!(!store.memory_context(&plain).unwrap().agent_gone);
    // A missing store is nothing to roll back.
    assert_eq!(
        crate::store::rollback_agent_gone(&dir.path().join("absent.db")).unwrap(),
        0
    );
}

/// The tables of later versions that the fence of this build (the triggers
/// that keep writes off chats a retire is deleting) reads or covers. A store
/// at 114 with a fence got it from the build of its time, whose fence did not
/// know them; they let this build raise its own fence there in a test.
pub(crate) fn add_later_tables(conn: &Connection) {
    conn.execute_batch(
        "CREATE TABLE session_moved_numbers (session_id TEXT, harness TEXT, memories TEXT, notes TEXT)",
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TABLE chat_storage_names (session_id TEXT, harness TEXT,
             storage_session_id TEXT, storage_harness TEXT)",
    )
    .unwrap();
}

/// Rollback from 114, and its check, work with the retire's fence present
/// (a delete ran since the last start) and absent.
#[test]
fn rollback_114_and_its_check_work_with_the_fence_present_and_absent() {
    for fenced in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let conn = store_at_114(&path);
        if fenced {
            add_later_tables(&conn);
            retire_114::create_fence(&conn).unwrap();
        }
        drop(conn);
        check_rollback_context_114(&path).unwrap();
        rollback_context_114(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 113);
        let triggers: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND name LIKE 'retire_fence%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(triggers, 0, "fenced: {fenced}");
    }
}
