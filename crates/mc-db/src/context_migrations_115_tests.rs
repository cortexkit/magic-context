use super::*;

pub const TABLES: [&str; 4] = [
    "mc_import_decisions",
    "mc_import_origins",
    "mc_import_records",
    "mc_import_replies",
];

pub(super) type SchemaRow = (String, String, String, Option<String>, i64);

pub fn schema(conn: &Connection) -> Vec<SchemaRow> {
    conn.prepare("SELECT type, tbl_name, name, sql, rootpage FROM sqlite_schema ORDER BY name")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

pub fn read_rows(conn: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut statement = conn.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[cfg(test)]
#[test]
fn migration_115_only_adds_import_tables_and_its_ledger_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = tests_114::store_at_114(&path);
    conn.execute_batch(
        "INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
             VALUES ('session', 'pi', 'old', 'message', 7, 100);
         INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
             VALUES ('runner', 'pi', 'session', 'agent', 'head', 8);",
    )
    .unwrap();
    let before = schema(&conn);
    let existing_tables = before.iter().filter(|(kind, _, _, ddl, _)| {
        // Read the underlying FTS shadow rows too, not the derived views.
        kind == "table"
            && !ddl
                .as_ref()
                .is_some_and(|ddl| ddl.starts_with("CREATE VIRTUAL TABLE"))
    });
    let old_data: Vec<_> = existing_tables
        .map(|(_, table, _, _, _)| {
            let filter = if table == "schema_migrations" {
                " WHERE version != 115"
            } else {
                ""
            };
            let query = format!("SELECT * FROM \"{table}\"{filter}");
            (read_rows(&conn, &query), query)
        })
        .collect();

    upgrade_114_to_115(&mut conn).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
    let after = schema(&conn);
    let untouched = after
        .clone()
        .into_iter()
        .filter(|(_, table, _, _, _)| !TABLES.contains(&table.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(untouched, before);
    let added = after
        .iter()
        .filter(|(kind, table, _, _, _)| kind == "table" && TABLES.contains(&table.as_str()))
        .map(|(_, table, _, _, _)| table.as_str())
        .collect::<Vec<_>>();
    assert_eq!(added, TABLES);
    for (data, query) in old_data {
        assert_eq!(read_rows(&conn, &query), data, "{query}");
    }
}

#[cfg(test)]
#[test]
fn import_keys_are_unique_and_the_replica_does_not_capture_import_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = tests_114::store_at_114(&dir.path().join("mc.db"));
    upgrade_114_to_115(&mut conn).unwrap();
    conn.execute_batch(
        "INSERT INTO mc_import_decisions VALUES ('project-a', 'project_key_files', 'first', 'copy');
         INSERT INTO mc_import_decisions VALUES ('project-a', 'project_key_files', 'second', 'skip');
         INSERT INTO mc_import_origins VALUES ('project-a', 'memories', '1', '52', 'first');
         INSERT INTO mc_import_origins VALUES ('project-b', 'memories', '1', '53', 'first');
         INSERT INTO mc_import_origins VALUES ('project-a', 'notes', '1', '12', 'first');
         INSERT INTO mc_import_records (source_harness, source_session, destination_harness,
             destination_session, state) VALUES ('pi', 'old', 'pi', 'new', 'retired');
         INSERT INTO mc_import_replies VALUES ('import.project', 'first', 'project-a', '',
             NULL, 'hash', X'7B7D');",
    )
    .unwrap();
    let duplicate = conn
        .execute_batch(
            "INSERT INTO mc_import_origins VALUES ('project-a', 'memories', '1', '54', 'second');",
        )
        .unwrap_err();
    assert_eq!(
        duplicate.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    for sql in [
        "INSERT INTO mc_import_decisions VALUES ('project-a', 'project_key_files', 'first', 'skip')",
        "INSERT INTO mc_import_decisions VALUES ('project-a', 'project_key_files', 'third', 'pending')",
    ] {
        assert_eq!(
            conn.execute(sql, []).unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
    }
    for table in TABLES {
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
    let queued: i64 = conn
        .query_row("SELECT count(*) FROM replica_outbox", [], |row| row.get(0))
        .unwrap();
    assert_eq!(queued, 0);
}

#[cfg(test)]
#[test]
fn import_completion_time_is_set_with_done() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = tests_114::store_at_114(&dir.path().join("mc.db"));
    upgrade_114_to_115(&mut conn).unwrap();
    let insert = "INSERT INTO mc_import_records (source_harness, source_session,
        destination_harness, destination_session, state, completed_at_ms)
        VALUES ('pi', 'old', 'pi', 'new', ?1, ?2)";
    for (state, at) in [
        ("done", None),
        ("in_progress", Some(10)),
        ("finishing", Some(10)),
    ] {
        let error = conn.execute(insert, params![state, at]).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
    }
    conn.execute(insert, params!["in_progress", Option::<i64>::None])
        .unwrap();
    conn.execute_batch(
        "UPDATE mc_import_records SET state = 'finishing';
         UPDATE mc_import_records SET state = 'done', completed_at_ms = 10;
         UPDATE mc_import_records SET state = 'retired';",
    )
    .unwrap();
    assert_eq!(
        conn.query_row("SELECT completed_at_ms FROM mc_import_records", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        10
    );
}

pub fn upgrade_114_to_115(conn: &mut Connection) -> Result<(), String> {
    assert_eq!(upgrade_through(conn, 114, 115)?, 115);
    Ok(())
}

pub fn store_at_115(path: &Path) -> Connection {
    let mut conn = tests_114::store_at_114(path);
    upgrade_114_to_115(&mut conn).unwrap();
    conn
}

#[cfg(test)]
#[test]
fn rollback_115_restores_the_114_schema_and_keeps_imported_rows() {
    for imported in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let mut conn = tests_114::store_at_114(&path);
        let before = schema(&conn);
        conn.execute(
            "INSERT INTO schema_migrations (version, description, applied_at) VALUES (10001, 'fork', 0)",
            [],
        )
        .unwrap();
        let ledger = read_rows(&conn, "SELECT * FROM schema_migrations ORDER BY version");
        upgrade_114_to_115(&mut conn).unwrap();
        if imported {
            conn.execute_batch(
                "INSERT INTO session_agent (runner, harness, session, agent_id, role, first_seen_at)
                     VALUES ('runner', 'pi', 'new', 'agent', 'head', 8);
                 INSERT INTO tags (session_id, harness, message_id, type, tag_number, byte_size)
                     VALUES ('new', 'pi', 'message', 'message', 7, 100);
                 INSERT INTO compartments (session_id, harness, sequence, start_message, end_message,
                                           title, content, created_at)
                     VALUES ('new', 'pi', 1, 0, 10, 'Title', 'Imported summary', 8);
                 INSERT INTO memories (level, owner_id, category, origin_category, content,
                                       normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                     VALUES ('project', 'project', 'swe:project-rules', 'PROJECT_RULES',
                             'Imported memory', 'hash', 8, 8, 8, 8);
                 INSERT INTO mc_import_records (source_harness, source_session, destination_harness,
                     destination_session, state, completed_at_ms) VALUES ('pi', 'old', 'pi', 'new', 'done', 8);",
            )
            .unwrap();
        }
        let imported_rows = ["session_agent", "tags", "compartments", "memories"].map(|table| {
            let query = format!("SELECT * FROM {table}");
            (read_rows(&conn, &query), query)
        });
        drop(conn);

        if imported {
            let error = check_rollback_context_115(&path).unwrap_err();
            assert!(
                error.contains("reruns idempotent and replay their replies"),
                "{error}"
            );
            assert!(error.contains("--give-up-imports"), "{error}");
            assert_eq!(rollback_context_115(&path).unwrap_err(), error);
            check_rollback_context_115_with(&path, true).unwrap();
            rollback_context_115_with(&path, true).unwrap();
        } else {
            let contents = std::fs::read(&path).unwrap();
            check_rollback_context_115(&path).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), contents);
            rollback_context_115(&path).unwrap();
        }
        let mut conn = Connection::open(&path).unwrap();
        let found = live_schema_version(&conn).unwrap();
        assert_eq!(found, 114);
        assert_eq!(upgrade_through(&mut conn, found, 114).unwrap(), 114);
        assert_eq!(schema(&conn), before);
        assert_eq!(
            read_rows(&conn, "SELECT * FROM schema_migrations ORDER BY version"),
            ledger
        );
        for (rows, query) in imported_rows {
            assert_eq!(read_rows(&conn, &query), rows, "{query}");
        }
    }
}

#[cfg(test)]
#[test]
fn rollback_115_names_all_non_done_records_even_with_consent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_at_115(&path);
    conn.execute_batch(
        "INSERT INTO mc_import_records (source_harness, source_session, destination_harness,
             destination_session, state, completed_at_ms) VALUES
             ('pi', 'copying', 'pi', 'a', 'in_progress', NULL),
             ('opencode', 'committing', 'pi', 'b', 'finishing', NULL),
             ('pi', 'removed', 'pi', 'c', 'retired', NULL),
             ('pi', 'finished', 'pi', 'd', 'done', 8);",
    )
    .unwrap();
    drop(conn);

    for consent in [false, true] {
        let error = check_rollback_context_115_with(&path, consent).unwrap_err();
        for identity in [
            "\"pi\"/\"copying\" (in_progress)",
            "\"opencode\"/\"committing\" (finishing)",
            "\"pi\"/\"removed\" (retired)",
        ] {
            assert!(error.contains(identity), "missing {identity}: {error}");
        }
        assert!(!error.contains("\"finished\""), "{error}");
        assert!(error.contains("through their own retry"), "{error}");
        assert_eq!(
            rollback_context_115_with(&path, consent).unwrap_err(),
            error
        );
    }
    let conn = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
    assert_eq!(read_rows(&conn, "SELECT * FROM mc_import_records").len(), 4);
}

#[cfg(test)]
#[test]
fn rollback_115_requires_consent_for_bookkeeping_without_chat_records() {
    for sql in [
        "INSERT INTO mc_import_decisions VALUES ('project', 'notes', 'import', 'copy')",
        "INSERT INTO mc_import_origins VALUES ('project', 'memories', '1', '52', 'import')",
        "INSERT INTO mc_import_replies VALUES ('import.project', 'import', 'project', '',
             NULL, 'hash', X'7B7D')",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        let conn = store_at_115(&path);
        conn.execute(sql, []).unwrap();
        drop(conn);

        let error = check_rollback_context_115(&path).unwrap_err();
        assert!(error.contains("--give-up-imports"), "{sql}: {error}");
        assert_eq!(rollback_context_115(&path).unwrap_err(), error);
        rollback_context_115_with(&path, true).unwrap();
    }
}

#[cfg(test)]
#[test]
fn rollback_115_failure_after_drop_leaves_a_usable_115_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let conn = store_at_115(&path);
    conn.execute_batch(
        "INSERT INTO mc_import_replies VALUES ('import.project', 'import', 'project', '',
             NULL, 'hash', X'7B7D');
         CREATE TRIGGER refuse_115_delete BEFORE DELETE ON schema_migrations
         WHEN OLD.version = 115 AND NOT EXISTS (
             SELECT 1 FROM sqlite_schema WHERE name = 'mc_import_replies'
         ) BEGIN SELECT RAISE(ABORT, 'injected after DROP'); END;",
    )
    .unwrap();
    let schema_before = schema(&conn);
    let replies = read_rows(&conn, "SELECT * FROM mc_import_replies");
    drop(conn);

    let error = rollback_context_115_with(&path, true).unwrap_err();
    assert!(error.contains("injected after DROP"), "{error}");
    let conn = Connection::open(&path).unwrap();
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
    assert_eq!(schema(&conn), schema_before);
    assert_eq!(read_rows(&conn, "SELECT * FROM mc_import_replies"), replies);
}

#[cfg(test)]
#[test]
fn rollback_115_write_refuses_a_serving_module_or_a_sqlite_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = store_at_115(&path);
    let serving = crate::serving_lock::try_acquire(&path).unwrap();
    let error = rollback_context_115(&path).unwrap_err();
    assert!(
        error.contains("stop the ck-mc that serves these stores"),
        "{error}"
    );
    drop(serving);

    let writer = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let error = rollback_context_115(&path).unwrap_err();
    assert!(error.contains("database is locked"), "{error}");
    drop(writer);
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
    drop(conn);
    rollback_context_115(&path).unwrap();
}

#[cfg(test)]
#[test]
fn rollback_115_refuses_the_wrong_version_or_an_incomplete_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    let mut conn = tests_114::store_at_114(&path);
    let error = check_rollback_context_115(&path).unwrap_err();
    assert!(error.contains("found 114"), "{error}");
    upgrade_114_to_115(&mut conn).unwrap();

    conn.execute_batch("DELETE FROM schema_migrations WHERE version = 114")
        .unwrap();
    let error = check_rollback_context_115(&path).unwrap_err();
    assert!(error.contains("schema migration 114 is missing"), "{error}");
    conn.execute_batch(
        "INSERT INTO schema_migrations (version, description, applied_at)
             VALUES (114, 'session attribution', 0);
         DROP TABLE mc_import_decisions;",
    )
    .unwrap();
    let error = rollback_context_115(&path).unwrap_err();
    assert!(error.contains("mc_import_decisions is missing"), "{error}");
    assert_eq!(live_schema_version(&conn).unwrap(), 115);
}
