use super::*;
use crate::context_db::{ContextDb, FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION};
use crate::context_migrations::upgrade_through;

fn schema(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// A store as the build before this migration left it.
fn store_at_121(path: &Path) -> Connection {
    let mut conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::default()).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 121).unwrap();
    conn
}

#[test]
fn migration_122_adds_the_table_a_fresh_store_has() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    drop(store_at_121(&path));
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        assert_eq!(
            live_schema_version(conn).unwrap(),
            super::super::summary_search_123::VERSION
        );
        assert_eq!(schema(conn), schema(&ContextDb::fresh_in_memory()));
        let rows: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {TABLE}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "no chat of an older store has old numbers");
    });
}

#[test]
fn rollback_122_forgets_the_old_numbers_also_while_a_retire_fence_stands() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_at_121(&path);
    let old = schema(&conn);
    drop(conn);
    let db = ContextDb::open(&path).unwrap();
    db.with_connection(|conn| {
        conn.execute(
            &format!("INSERT INTO {TABLE} VALUES ('chat', 'pi', '[[57,null]]', '[]')"),
            [],
        )
        .unwrap();
        crate::retire::rows::begin_delete(conn, "gone", "agent", 1).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations_meta(key, value) VALUES ('engram_discard:ref', '{}')",
            [],
        )
        .unwrap();
        assert!(schema(conn)
            .iter()
            .any(|(name, _)| *name == format!("retire_fence_{TABLE}")));
    });
    drop(db);
    let copies = dir.path().join("damaged-summaries");
    std::fs::create_dir(&copies).unwrap();
    std::fs::write(copies.join("a.json"), "{}").unwrap();
    let given_up = GivenUp {
        chats: 1,
        damaged_summaries: 1,
        discards: 1,
    };
    crate::context_db::rollback_context_123(&path).unwrap();
    assert_eq!(check_rollback_context_122(&path), Ok(given_up));
    assert_eq!(rollback_context_122(&path), Ok(given_up));
    let conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 121);
    let left: Vec<_> = schema(&conn)
        .into_iter()
        .filter(|(name, _)| !name.starts_with("retire_fence_"))
        .collect();
    assert_eq!(left, old);
    assert!(schema(&conn).iter().all(|(_, sql)| !sql.contains(TABLE)));
}
