use super::*;
use crate::context_db::{ContextDb, FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION, SCHEMA_VERSION};
use crate::context_migrations::moved_numbers_122::rollback_context_122;
use crate::context_migrations::upgrade_through;
use crate::storage_name::{set, storage_of, StorageName, TABLES};

/// A store as the build before this migration left it.
fn store_at_120(path: &Path) -> Connection {
    let mut conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::default()).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 120).unwrap();
    conn.execute_batch(
        "INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,
             normalized_content_hash,role,harness,updated_at)
         VALUES ('chat','m1',1,'d','h','user','pi',5), ('chat','m2',2,'d','h','user','pi',5);
         INSERT INTO message_history_fts(rowid,session_id,message_ordinal,message_id,role,content)
         VALUES (1,'chat',1,'m1','user','paired zirconium'),
                (2,'chat',2,'m2','user','unpaired zirconium');
         INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
         VALUES ('chat',1,1,1000);
         INSERT INTO message_history_index(session_id,last_indexed_ordinal,updated_at,harness)
         VALUES ('chat',2,5,'pi');
         INSERT INTO tags(session_id,harness,message_id,tag_number,type)
         VALUES ('chat','pi','m1',1,'message');
         UPDATE message_fts_rowid_map_backfill_state SET completed = 1;",
    )
    .unwrap();
    conn
}

fn rows(conn: &Connection) -> Vec<Vec<rusqlite::types::Value>> {
    let mut all = Vec::new();
    for table in TABLES
        .iter()
        .chain(&["message_history_index", "session_meta"])
    {
        let mut read = conn
            .prepare(&format!("SELECT rowid, * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns = read.column_count();
        all.extend(
            read.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap(),
        );
    }
    all
}

fn schema(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn migration_121_changes_nothing_for_the_chats_a_store_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_at_120(&path);
    let before = rows(&conn);
    drop(conn);
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        assert_eq!(
            live_schema_version(conn).unwrap(),
            i64::from(SCHEMA_VERSION)
        );
        assert_eq!(schema(conn), schema(&ContextDb::fresh_in_memory()));
        assert_eq!(rows(conn), before);
        assert_eq!(
            storage_of(conn, "pi", "chat").unwrap(),
            Some(StorageName::own("pi", "chat"))
        );
    });
}

#[test]
fn migration_121_makes_the_search_row_clean_up_check_everything_again() {
    let left = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT count(*) FROM schema_migrations_meta WHERE key LIKE 'message_fts_rowid_cleanup%'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    // A finished clean-up, and one stopped behind the unpaired row.
    for state in [
        vec![(CLEANUP_DONE.to_owned(), "1")],
        vec![
            (cleanup::SCAN.to_owned(), "2"),
            (
                cleanup::RETRY.to_owned(),
                "message_fts_rowid_cleanup_deferred:2",
            ),
            (format!("{}2", cleanup::DEFERRED), "2"),
        ],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_at_120(&path);
        for (key, value) in &state {
            conn.execute(
                "INSERT INTO schema_migrations_meta(key, value) VALUES (?1, ?2)",
                [key.as_str(), value],
            )
            .unwrap();
        }
        assert_eq!(left(&conn), state.len() as i64);
        drop(conn);
        let db = ContextDb::open(&path).unwrap();
        assert_eq!(db.with_connection(|conn| left(conn)), 0, "{state:?}");
        drop(db);
        assert!(cleanup::run(&path, &Default::default()).unwrap());
        let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
        let mapped: i64 = conn
            .query_row(
                "SELECT fts_rowid FROM message_fts_rowid_map WHERE session_id='chat' AND message_ordinal=2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mapped, 2, "{state:?}");
    }
}

/// The check that refuses a newer store compares its version with the one the
/// build was made for, so each older build refuses this store as this one
/// refuses the next version.
#[test]
fn an_older_build_refuses_the_store_and_leaves_it_alone() {
    let later = SCHEMA_VERSION + 1;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(ContextDb::create(&path).unwrap());
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    conn.execute(
        "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?1, 'later', 0)",
        [later],
    )
    .unwrap();
    drop(conn);
    let refused = ContextDb::open(&path).err().expect("a newer store");
    assert!(refused.contains(&later.to_string()), "{refused}");
    // Nor can it be reached by the downgrade while a chat needs the mapping.
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE version = ?1", [later])
        .unwrap();
    set(&conn, ("broca", "new"), &StorageName::own("pi", "chat")).unwrap();
    drop(conn);
    crate::context_db::rollback_context_123(&path).unwrap();
    rollback_context_122(&path).unwrap();
    for rollback in [check_rollback_context_121, rollback_context_121] {
        let refused = rollback(&path).unwrap_err();
        assert!(refused.contains("1 chats switched harness"), "{refused}");
    }
}

#[test]
fn rollback_121_restores_the_older_schema_also_while_a_retire_fence_stands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_at_120(&path);
    let old = schema(&conn);
    let before = rows(&conn);
    drop(conn);
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        crate::retire::rows::begin_delete(conn, "gone", "agent", 1).unwrap();
        // The fence on a message table reads the mapping.
        assert!(schema(conn)
            .iter()
            .any(|(name, sql)| name == "retire_fence_message_history_source"
                && sql.contains("chat_storage_names")));
    });
    drop(db);
    crate::context_db::rollback_context_123(&path).unwrap();
    rollback_context_122(&path).unwrap();
    check_rollback_context_121(&path).unwrap();
    rollback_context_121(&path).unwrap();
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 120);
    assert_eq!(rows(&conn), before);
    let left: Vec<_> = schema(&conn)
        .into_iter()
        .filter(|(name, _)| !name.starts_with("retire_fence_"))
        .collect();
    assert_eq!(left, old);
    assert!(schema(&conn)
        .iter()
        .all(|(_, sql)| !sql.contains("chat_storage_names")));
    // The tables whose fence went still take a row.
    conn.execute("DELETE FROM message_fts_rowid_map", [])
        .unwrap();
    conn.execute(
        "INSERT INTO message_fts_rowid_map VALUES ('chat', 1, 1, 1000)",
        [],
    )
    .unwrap();
}
