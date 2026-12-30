use std::path::Path;

use rusqlite::{Connection, OpenFlags};

#[cfg(test)]
use super::{check_rollback_context_118, rollback_context_118};
#[cfg(test)]
use crate::context_db::ContextDb;

pub fn store_117(path: &Path) -> Connection {
    use super::super::{upgrade_through, PLUGIN_SCHEMA_VERSION};
    let mut conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::default()).unwrap();
    conn.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    assert_eq!(
        upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 117).unwrap(),
        117
    );
    conn
}

pub fn insert(conn: &Connection, level: &str, owner: &str) -> i64 {
    conn.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, content,
             normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
         VALUES (?1, ?2, 'swe:architecture', 'ARCHITECTURE', ?2, ?2, 1, 1, 1, 1)",
        [level, owner],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[cfg(test)]
fn queued(conn: &Connection) -> Vec<(i64, String)> {
    conn.prepare(
        "SELECT local_id, change FROM replica_outbox WHERE state <> 'published' ORDER BY id",
    )
    .unwrap()
    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[cfg(test)]
#[test]
fn a_fresh_store_captures_agent_memories() {
    let conn = ContextDb::fresh_in_memory();
    assert_eq!(
        super::live_schema_version(&conn).unwrap(),
        i64::from(crate::context_db::SCHEMA_VERSION)
    );
    let outbox_sequence: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name = 'replica_outbox')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!outbox_sequence, "empty backfill must not touch the outbox");
    let agent = insert(&conn, "agent", "agent_0000000000000002");
    assert_eq!(queued(&conn), [(agent, "create".into())]);
}

#[cfg(test)]
#[test]
fn schema_118_backfills_agent_memories_without_rejoining_or_requeuing_other_owners() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_117(&path);
    let agent = insert(&conn, "agent", "agent_0000000000000002");
    let archived = insert(&conn, "agent", "agent_0000000000000003");
    insert(&conn, "project", "pj-one");
    conn.execute_batch(
        "DELETE FROM replica_outbox;
        UPDATE replica_state SET joined_at = 17, stream_seq = 42 WHERE id = 1;
        UPDATE memories SET status = 'archived' WHERE owner_id = 'agent_0000000000000003';",
    )
    .unwrap();
    assert!(queued(&conn).is_empty());
    drop(conn);

    for _ in 0..2 {
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            assert_eq!(
                super::live_schema_version(conn).unwrap(),
                i64::from(crate::context_db::SCHEMA_VERSION)
            );
            assert_eq!(
                queued(conn),
                [(agent, "create".into()), (archived, "create".into())]
            );
            let position: (i64, i64) = conn
                .query_row(
                    "SELECT joined_at, stream_seq FROM replica_state",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(position, (17, 42));
        });
    }
}

#[cfg(test)]
#[test]
fn rollback_118_drops_only_queued_agent_sends_and_restores_the_117_capture_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let db = crate::context_migrations::app_move_125::create_125_for_tests(&path);
    let (agent, project) = {
        let conn = &db;
        let agent = insert(conn, "agent", "agent_0000000000000002");
        let retired = insert(conn, "agent", "agent_0000000000000003");
        let project = insert(conn, "project", "pj-one");
        conn.execute_batch(&format!(
            "UPDATE memories SET global_id = 'store.m2' WHERE id = {retired};
             DELETE FROM memories WHERE id = {retired};"
        ))
        .unwrap();
        assert_eq!(
            queued(conn),
            [
                (agent, "create".into()),
                (project, "create".into()),
                (retired, "delete".into())
            ]
        );
        (agent, project)
    };
    drop(db);
    crate::context_db::rollback_context_125(&path).unwrap();
    crate::context_db::rollback_context_124(&path).unwrap();
    crate::context_db::rollback_context_123(&path).unwrap();
    crate::context_db::rollback_context_122(&path).unwrap();
    crate::context_db::rollback_context_121(&path).unwrap();
    crate::context_db::rollback_context_120(&path).unwrap();
    crate::context_db::rollback_context_119(&path).unwrap();
    check_rollback_context_118(&path).unwrap();
    rollback_context_118(&path).unwrap();
    assert!(check_rollback_context_118(&path)
        .unwrap_err()
        .contains("found 117"));
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    let definitions = |conn: &Connection| {
        conn.prepare("SELECT sql FROM sqlite_schema WHERE type = 'trigger' AND name LIKE '%_replica_%' ORDER BY name")
            .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    assert_eq!(
        definitions(&conn),
        definitions(&store_117(&dir.path().join("117.db")))
    );
    assert_eq!(queued(&conn), [(project, "create".into())]);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM memories WHERE level = 'agent'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    insert(&conn, "agent", "agent_0000000000000004");
    conn.execute_batch(&format!(
        "UPDATE memories SET importance = 10 WHERE id = {agent};
         INSERT INTO memory_verifications (memory_id, file_path, verified_at)
             VALUES ({agent}, 'src/config.rs', 1);"
    ))
    .unwrap();
    assert_eq!(queued(&conn), [(project, "create".into())]);
    conn.execute(
        "UPDATE memories SET level = 'project', owner_id = 'pj-two' WHERE id = ?1",
        [agent],
    )
    .unwrap();
    assert_eq!(
        queued(&conn),
        [(project, "create".into()), (agent, "create".into())]
    );
}
