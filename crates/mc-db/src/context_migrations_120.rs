use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{live_schema_version, open_rollback_store, removal_119};

pub(super) const VERSION: i64 = 120;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE project_removal_groups (
            removal_id TEXT NOT NULL,
            computer TEXT NOT NULL,
            group_id TEXT NOT NULL,
            scope TEXT NOT NULL CHECK (scope IN ('this_computer', 'all_computers')),
            state TEXT NOT NULL CHECK (state IN (
                'pending', 'deleting', 'done', 'not_reviewed_here', 'review_expired', 'review_mismatch'
            )),
            next_item INTEGER NOT NULL DEFAULT 0,
            deleted INTEGER NOT NULL DEFAULT 0,
            kept_changed INTEGER NOT NULL DEFAULT 0,
            work_json TEXT CHECK (work_json IS NULL OR json_valid(work_json)),
            PRIMARY KEY (removal_id, computer, group_id, scope)
         );
         CREATE TABLE project_removal_chats (
            removal_id TEXT NOT NULL,
            computer TEXT NOT NULL,
            session TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('started', 'done', 'kept')),
            PRIMARY KEY (removal_id, computer, session)
         );
         CREATE UNIQUE INDEX project_removal_chats_started ON project_removal_chats(session)
             WHERE state = 'started';
         CREATE TABLE project_removal_tombstones (
            removal_id TEXT NOT NULL,
            computer TEXT NOT NULL,
            global_id TEXT NOT NULL,
            row_kind TEXT NOT NULL,
            digest TEXT,
            project_id TEXT,
            subject TEXT NOT NULL,
            payload TEXT CHECK (payload IS NULL OR json_valid(payload)),
            state TEXT NOT NULL CHECK (state IN ('pending', 'sent', 'applied', 'kept', 'abandoned')),
            PRIMARY KEY (removal_id, computer, global_id)
         );
         CREATE INDEX project_removal_tombstones_global ON project_removal_tombstones(global_id, digest);
         CREATE INDEX project_removal_tombstones_pending ON project_removal_tombstones(removal_id)
             WHERE state = 'pending';
         ALTER TABLE project_removal_reviews ADD COLUMN computer TEXT;
         -- Older reviews do not bind per-chat items, content digests or the
         -- issuing computer. Keep only the identity needed to report expiry.
         UPDATE project_removal_reviews SET groups_json = NULL;",
    )
}

fn check_rollback(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let parent: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
            [removal_119::VERSION],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 119 is missing".into());
    }
    let in_flight = conn
        .prepare(
            "SELECT removal_id FROM project_removal_chats WHERE state = 'started'
         UNION SELECT removal_id FROM project_removal_groups WHERE state IN ('deleting', 'pending')
         UNION SELECT removal_id FROM project_removal_tombstones WHERE state = 'pending'
         ORDER BY removal_id",
        )
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|error| error.to_string())?;
    if !in_flight.is_empty() {
        return Err(format!("removal work is in flight ({}); finish or let the removal complete before rolling back", in_flight.join(", ")));
    }
    Ok(())
}

/// Verify that the store can safely stop processing removals.
pub fn check_rollback_context_120(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check_rollback(&tx)
}

/// Downgrade to 119 without undoing completed deletions or dropping active work.
pub fn rollback_context_120(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check_rollback(&tx)?;
    tx.execute_batch(
        "DROP TABLE project_removal_tombstones;
         DROP TABLE project_removal_chats;
         DROP TABLE project_removal_groups;
         ALTER TABLE project_removal_reviews DROP COLUMN computer;",
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

/// [`check_rollback_context_120`] for a store of the current schema, asked
/// of a copy taken back to 120 first.
#[cfg(any(test, feature = "test-support"))]
pub fn check_rollback_on_a_copy(path: &Path) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("mc.db");
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    super::rewind_126_for_tests(&copy);
    super::app_move_125::rollback_context_125(&copy)?;
    super::attempt_indexes_124::rollback_context_124(&copy)?;
    super::summary_search_123::rollback_context_123(&copy)?;
    super::moved_numbers_122::rollback_context_122(&copy)?;
    super::storage_names_121::rollback_context_121(&copy)?;
    check_rollback_context_120(&copy)
}

#[cfg(test)]
mod tests {
    use super::{
        super::upgrade_through, check_rollback_context_120, rollback_context_120, VERSION,
    };
    use crate::context_db::{ContextDb, FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION};
    use rusqlite::{Connection, OpenFlags};

    #[test]
    fn migration_120_refuses_every_in_flight_state_and_reupgrade_expires_completed_reviews() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = super::super::app_move_125::create_125_for_tests(&path);
        db.execute_batch(
            "INSERT INTO project_removal_chats VALUES ('chat','issuer','session','started');
             INSERT INTO project_removal_groups (removal_id,computer,group_id,scope,state) VALUES
                ('working','issuer','local','this_computer','deleting'),
                ('waiting','issuer','shared','all_computers','pending');
             INSERT INTO project_removal_tombstones (removal_id,computer,global_id,row_kind,digest,subject,state)
                VALUES ('send','issuer','global','primer','digest','subject','pending');
             INSERT INTO project_removal_reviews (review_digest,project_id,expires_at_ms,groups_json,computer)
                VALUES ('digest','pj-test',1234,'[]','issuer');",
        ).unwrap();
        drop(db);
        crate::context_db::rollback_context_125(&path).unwrap();
        crate::context_db::rollback_context_124(&path).unwrap();
        crate::context_db::rollback_context_123(&path).unwrap();
        crate::context_db::rollback_context_122(&path).unwrap();
        crate::context_db::rollback_context_121(&path).unwrap();
        for rollback in [check_rollback_context_120, rollback_context_120] {
            let reason = rollback(&path).unwrap_err();
            assert!(
                reason.contains("(chat, send, waiting, working)"),
                "{reason}"
            );
            assert!(reason.contains("finish or let the removal complete before rolling back"));
        }
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            conn.execute_batch(
                "UPDATE project_removal_chats SET state = 'done';
             UPDATE project_removal_groups SET state = 'done';
              UPDATE project_removal_tombstones SET state = 'abandoned', payload = NULL;",
            )
        })
        .unwrap();
        drop(db);
        crate::context_migrations::rewind_126_for_tests(&path);
        crate::context_db::rollback_context_125(&path).unwrap();
        crate::context_db::rollback_context_124(&path).unwrap();
        crate::context_db::rollback_context_123(&path).unwrap();
        crate::context_db::rollback_context_122(&path).unwrap();
        crate::context_db::rollback_context_121(&path).unwrap();
        check_rollback_context_120(&path).unwrap();
        rollback_context_120(&path).unwrap();
        crate::context_db::check_rollback_context_119(&path).unwrap();
        let db = ContextDb::open(&path).unwrap();
        db.with_connection(|conn| {
            let row = conn.query_row("SELECT expires_at_ms, groups_json IS NULL, computer IS NULL FROM project_removal_reviews WHERE review_digest = 'digest'", [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?))).unwrap();
            assert_eq!(row, (1234, true, true));
        });
    }

    #[test]
    fn migration_120_expires_reviews_without_an_issuer_and_preserves_replica_position() {
        fn schema(conn: &Connection) -> Vec<(String, String)> {
            conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
        conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 119).unwrap();
        conn.execute_batch(
            r#"INSERT INTO project_removal_reviews VALUES
                ('old-local', 'pj-test', 1234, '[{"group":"answers_local","items":[{"revision":1}]}]'),
                ('old-shared', 'pj-test', 1234, '[{"group":"memories_shared","items":[{"revision":1}]}]'),
                ('note', 'pj-test', 1234, '[{"group":"notes","items":[{"revision":"hash"}]}]');
                UPDATE replica_state SET stream_seq = 123;"#,
        ).unwrap();
        drop(conn);

        let mut conn = crate::sqlite_checkpoint::open_context(&path, OpenFlags::default()).unwrap();
        upgrade_through(&mut conn, 119, VERSION as u32).unwrap();
        let mut fresh = crate::sqlite_checkpoint::open_context(
            &dir.path().join("fresh.db"),
            OpenFlags::default(),
        )
        .unwrap();
        fresh
            .execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
            .unwrap();
        upgrade_through(&mut fresh, i64::from(PLUGIN_SCHEMA_VERSION), VERSION as u32).unwrap();
        {
            assert_eq!(
                crate::context_db::live_schema_version(&conn).unwrap(),
                VERSION
            );
            assert_eq!(schema(&conn), schema(&fresh));
            let rows = conn.prepare(
                "SELECT review_digest, expires_at_ms, groups_json IS NULL FROM project_removal_reviews ORDER BY review_digest",
            ).unwrap().query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?)))
                .unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
            assert_eq!(
                rows,
                [
                    ("note".into(), 1234, true),
                    ("old-local".into(), 1234, true),
                    ("old-shared".into(), 1234, true)
                ]
            );
            assert_eq!(
                conn.query_row("SELECT stream_seq FROM replica_state", [], |row| row
                    .get::<_, i64>(0))
                    .unwrap(),
                123
            );
        }
    }
}
