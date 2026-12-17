use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{agent_replica_118, live_schema_version, open_rollback_store};

pub(crate) const VERSION: i64 = 119;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // At expiry the item payload is erased. Keep only the digest, project,
    // and expiry for 90 more days so a received receipt can say review_expired.
    tx.execute_batch(
        "CREATE TABLE project_removal_reviews (
            review_digest TEXT PRIMARY KEY NOT NULL,
            project_id TEXT NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            groups_json TEXT CHECK (groups_json IS NULL OR json_valid(groups_json))
         );
         CREATE INDEX project_removal_reviews_live_expiry
             ON project_removal_reviews(expires_at_ms, review_digest) WHERE groups_json IS NOT NULL;
         CREATE INDEX project_removal_reviews_erased_expiry
             ON project_removal_reviews(expires_at_ms, review_digest) WHERE groups_json IS NULL;",
    )
}

pub fn check_rollback_context_119(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

fn check_rollback(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let has_parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [agent_replica_118::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_parent {
        return Err("schema migration 118 is missing".into());
    }
    conn.prepare("SELECT review_digest FROM project_removal_reviews LIMIT 0")
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Downgrade to schema 118, discarding only local removal reviews.
pub fn rollback_context_119(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback(&tx)?;
    tx.execute_batch("DROP TABLE project_removal_reviews")
        .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_119_fresh_upgrade_and_rollback_preserve_the_old_schema() {
        use super::super::{upgrade_through, PLUGIN_SCHEMA_VERSION};
        fn schema(conn: &Connection) -> Vec<(String, String)> {
            conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let mut conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
        conn.execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 118).unwrap();
        let original = schema(&conn);
        conn.execute("UPDATE replica_state SET stream_seq = 123", [])
            .unwrap();
        upgrade_through(&mut conn, 118, VERSION as u32).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), VERSION);
        let fresh_path = dir.path().join("fresh.db");
        let mut fresh =
            crate::sqlite_checkpoint::open_context(&fresh_path, OpenFlags::default()).unwrap();
        fresh
            .execute_batch(&crate::context_db::FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        upgrade_through(&mut fresh, i64::from(PLUGIN_SCHEMA_VERSION), VERSION as u32).unwrap();
        assert_eq!(schema(&conn), schema(&fresh));
        conn.execute(
            "INSERT INTO project_removal_reviews VALUES ('digest', 'pj-test', 1234, '[]')",
            [],
        )
        .unwrap();
        drop(conn);

        check_rollback_context_119(&path).unwrap();
        rollback_context_119(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 118);
        assert_eq!(schema(&conn), original);
        assert_eq!(
            conn.query_row("SELECT stream_seq FROM replica_state", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            123
        );
    }
}
