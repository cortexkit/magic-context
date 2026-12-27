use super::*;
#[cfg(test)]
use crate::context_db::ContextDb;
use crate::context_db::{FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION};
use crate::context_migrations::upgrade_through;

pub fn schema(conn: &Connection) -> Vec<(String, String)> {
    conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// A store as the build before this migration left it.
pub fn store_at_121(path: &Path) -> Connection {
    let mut conn = crate::sqlite_checkpoint::open_context(path, OpenFlags::default()).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 121).unwrap();
    conn
}

#[cfg(test)]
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
