//! Durable requests to release sessions that Magic Context started on a runner.

use rusqlite::Transaction;

pub(super) const VERSION: i64 = 126;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE side_chat_releases (
            runner TEXT NOT NULL,
            harness TEXT NOT NULL,
            session TEXT NOT NULL,
            enqueued_at_ms INTEGER NOT NULL,
            next_attempt_at_ms INTEGER NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            revision INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (runner, harness, session)
         ) WITHOUT ROWID;
         CREATE INDEX side_chat_releases_due ON side_chat_releases (next_attempt_at_ms);
         CREATE INDEX attribution_facts_recent ON attribution_facts (recorded_at_ms);
         ALTER TABLE attribution_facts ADD COLUMN deletion_fence TEXT;
         CREATE TABLE side_chat_deletion_generations (
            kind TEXT NOT NULL,
            owner TEXT NOT NULL,
            name TEXT NOT NULL,
            generation INTEGER NOT NULL,
            PRIMARY KEY (kind, owner, name)
         ) WITHOUT ROWID;",
    )
}

/// Start an older migration fixture from a store its test already seeded.
/// This is not a production downgrade: the queue must survive a rollback to
/// a binary that can still open the newer store.
#[cfg(any(test, feature = "test-support"))]
pub fn rewind_126_for_tests(path: &std::path::Path) {
    use crate::schema_compat;
    let mut conn = rusqlite::Connection::open(path).unwrap();
    crate::cjk::register(&conn).unwrap();
    let tx = conn.transaction().unwrap();
    let version = super::live_schema_version(&tx).unwrap();
    if version == 125 {
        return;
    }
    assert_eq!(version, VERSION);
    tx.execute_batch(
        "DROP TABLE side_chat_releases;
         DROP TABLE side_chat_deletion_generations;
         DROP INDEX attribution_facts_recent;
         ALTER TABLE attribution_facts DROP COLUMN deletion_fence;
         DELETE FROM schema_migrations WHERE version=126;",
    )
    .unwrap();
    schema_compat::record_needed(&tx, schema_compat::CONTEXT, 125).unwrap();
    tx.commit().unwrap();
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;
    use crate::{
        context_db::{ContextDb, FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION},
        context_migrations::{live_schema_version, upgrade_through},
        schema_compat::{self, Compatibility},
    };

    #[test]
    fn migration_126_adds_release_queue_and_125_can_still_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut old = Connection::open(&path).unwrap();
        crate::cjk::register(&old).unwrap();
        old.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        assert_eq!(
            upgrade_through(&mut old, i64::from(PLUGIN_SCHEMA_VERSION), 125).unwrap(),
            125
        );
        assert!(old.prepare("SELECT * FROM side_chat_releases").is_err());
        drop(old);

        let new = ContextDb::open(&path).unwrap();
        new.with_connection(|conn| {
            assert_eq!(live_schema_version(conn)?, VERSION);
            conn.execute(
                "INSERT INTO side_chat_releases
                     (runner, harness, session, enqueued_at_ms, next_attempt_at_ms)
                 VALUES ('runner', 'harness', 'mc-dream:work', 1, 2)",
                [],
            )
        })
        .unwrap();
        drop(new);

        let old = Connection::open(&path).unwrap();
        assert_eq!(
            schema_compat::compare_for_start(
                &old,
                schema_compat::CONTEXT,
                live_schema_version(&old).unwrap(),
                125,
            )
            .unwrap(),
            Compatibility::AheadUsable
        );
        old.execute(
            "INSERT INTO app_moves (move_id,state,step,apps,after_switch,old_store,
                                    created_at_ms,updated_at_ms)
             VALUES ('move','ready','checking','[]',0,'old.db',3,4)",
            [],
        )
        .unwrap();
        old.execute(
            "INSERT INTO attribution_facts(fact_id,body,recorded_at_ms) VALUES ('old','{}',1)",
            [],
        )
        .unwrap();
        assert_eq!(
            old.query_row(
                "SELECT body FROM attribution_facts WHERE fact_id='old'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "{}"
        );
        assert_eq!(
            old.query_row("SELECT count(*) FROM side_chat_releases", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );
    }
}
