//! Local bookkeeping for moving a person's old Magic Context store.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use super::{attempt_indexes_124, live_schema_version, open_rollback_store};
use crate::schema_compat;

pub(crate) const VERSION: i64 = 125;

pub(super) fn upgrade(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE app_moves (
            move_id TEXT PRIMARY KEY NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('running','ready','failed','switched','given_up')),
            step TEXT NOT NULL CHECK (step IN ('copying_store','listing','projects','chats','checking','removing')),
            apps TEXT NOT NULL,
            after_switch INTEGER NOT NULL CHECK (after_switch IN (0,1)),
            old_store TEXT NOT NULL,
            totals TEXT,
            problem TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
         );
         CREATE UNIQUE INDEX app_moves_one_open ON app_moves ((1))
            WHERE state IN ('running','ready','failed');
         CREATE TABLE app_move_units (
            move_id TEXT NOT NULL REFERENCES app_moves(move_id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('person','project','chat')),
            app TEXT NOT NULL,
            source_key TEXT NOT NULL,
            target TEXT,
            state TEXT NOT NULL CHECK (state IN ('waiting','copying','done','left')),
            reason TEXT,
            counts TEXT NOT NULL,
            old_rows_mark TEXT NOT NULL,
            saved_result BLOB,
            updated_at_ms INTEGER NOT NULL,
            CHECK ((kind = 'chat') = (app <> '')),
            PRIMARY KEY (move_id, kind, app, source_key)
         ) WITHOUT ROWID;
         ALTER TABLE mc_import_origins ADD COLUMN app_move_id TEXT;
         ALTER TABLE mc_import_origins ADD COLUMN app_move_copy TEXT;
         CREATE INDEX mc_import_origins_by_app_move ON mc_import_origins (app_move_id)
            WHERE app_move_id IS NOT NULL;",
    )
}

/// Keep programs without the ledger away from a store that a move writes to.
/// Call it in the transaction that starts the move.
pub fn need_app_move_ledger(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    schema_compat::raise_needed(tx, schema_compat::CONTEXT, VERSION as u32)
}

fn check(conn: &Connection) -> Result<(), String> {
    let found = live_schema_version(conn).map_err(|error| error.to_string())?;
    if found != VERSION {
        return Err(format!("expected schema version {VERSION}, found {found}"));
    }
    let (parent, unfinished): (bool, bool) = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1),
                    EXISTS(SELECT 1 FROM app_moves WHERE state IN ('running','ready','failed'))",
            [attempt_indexes_124::VERSION],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    if !parent {
        return Err("schema migration 124 is missing".into());
    }
    if unfinished {
        return Err("Finish or give up the offline move before downgrading.".into());
    }
    Ok(())
}

/// Verify that the offline downgrade to 124 will not strand an unfinished move.
pub fn check_rollback_context_125(path: &Path) -> Result<(), String> {
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    check(&tx)
}

/// Downgrade to 124, preserving content and the original import provenance.
pub fn rollback_context_125(path: &Path) -> Result<(), String> {
    let _serving = crate::serving_lock::try_acquire(path)?;
    let mut conn = open_rollback_store(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    check(&tx)?;
    tx.execute_batch(
        "DROP TABLE app_move_units;
         DROP TABLE app_moves;
         DROP INDEX mc_import_origins_by_app_move;
         ALTER TABLE mc_import_origins DROP COLUMN app_move_copy;
         ALTER TABLE mc_import_origins DROP COLUMN app_move_id;",
    )
    .map_err(|error| error.to_string())?;
    tx.execute(
        "DELETE FROM schema_migrations WHERE version = ?1",
        [VERSION],
    )
    .map_err(|error| error.to_string())?;
    schema_compat::record_needed(
        &tx,
        schema_compat::CONTEXT,
        attempt_indexes_124::VERSION as u32,
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

#[cfg(any(test, feature = "test-support"))]
pub fn create_125_for_tests(path: &Path) -> Connection {
    use crate::context_db::{FRESH_SCHEMA, PLUGIN_SCHEMA_VERSION};
    let mut conn = Connection::open(path).unwrap();
    crate::cjk::register(&conn).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    super::upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), VERSION as u32).unwrap();
    conn
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(conn: &Connection) -> Vec<(String, String)> {
        conn.prepare("SELECT name, sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn migration_125_upgraded_and_fresh_match_and_124_serves_until_a_move_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upgraded.db");
        drop(create_125_for_tests(&path));
        rollback_context_125(&path).unwrap();
        super::super::attempt_indexes_124::check_rollback_context_124(&path).unwrap();
        let fresh = create_125_for_tests(&dir.path().join("fresh.db"));
        let mut upgraded = Connection::open(&path).unwrap();
        super::super::upgrade_through(&mut upgraded, 124, VERSION as u32).unwrap();
        assert_eq!(schema(&fresh), schema(&upgraded));
        let check = |conn: &Connection| -> rusqlite::Result<()> {
            let version = live_schema_version(conn)?;
            assert_eq!(version, VERSION);
            let for_124 = |conn: &Connection| {
                schema_compat::compare(conn, schema_compat::CONTEXT, version, 124)
            };
            assert_eq!(for_124(conn), schema_compat::Compatibility::AheadUsable);
            // Statements of a 124 program name their columns.
            conn.execute(
                "INSERT INTO mc_import_origins
                        (namespace, source_table, source_key, destination_key, import_id)
                     VALUES ('project', 'notes', '1', '5', 'import')",
                [],
            )?;
            let tx = conn.unchecked_transaction()?;
            need_app_move_ledger(&tx)?;
            tx.commit()?;
            assert_eq!(for_124(conn), schema_compat::Compatibility::TooNew);
            // A later step's higher mark is never lowered.
            let tx = conn.unchecked_transaction()?;
            schema_compat::record_needed(&tx, schema_compat::CONTEXT, 126)?;
            need_app_move_ledger(&tx)?;
            let marked: i64 = tx.query_row(
                "SELECT version FROM cortexkit_schema_needed WHERE namespace = 'context'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(marked, 126);
            tx.rollback()
        };
        check(&upgraded).unwrap();
    }

    #[test]
    fn migration_125_rollback_preserves_provenance_and_refuses_unfinished_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let db = create_125_for_tests(&path);
        db.execute_batch(
            "INSERT INTO app_moves VALUES ('move','ready','checking','[]',0,'{}',NULL,NULL,1,1);
             INSERT INTO mc_import_origins
                (namespace,source_table,source_key,destination_key,import_id,app_move_id,app_move_copy)
                VALUES ('project','notes','1','5','move','move','{}');",
        )
        .unwrap();
        drop(db);
        assert!(check_rollback_context_125(&path)
            .unwrap_err()
            .contains("offline move"));
        assert!(rollback_context_125(&path)
            .unwrap_err()
            .contains("offline move"));
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE app_moves SET state = 'switched'", [])
            .unwrap();
        check_rollback_context_125(&path).unwrap();
        rollback_context_125(&path).unwrap();
        let conn = Connection::open(&path).unwrap();
        assert_eq!(live_schema_version(&conn).unwrap(), 124);
        assert_eq!(
            conn.query_row("SELECT destination_key FROM mc_import_origins", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap(),
            "5"
        );
        assert!(conn
            .prepare("SELECT app_move_id FROM mc_import_origins")
            .is_err());
    }
}
