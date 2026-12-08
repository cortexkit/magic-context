use super::*;

pub(crate) const TABLES: [&str; 4] = [
    "mc_import_decisions",
    "mc_import_origins",
    "mc_import_records",
    "mc_import_replies",
];

type SchemaRow = (String, String, String, Option<String>, i64);

fn schema(conn: &Connection) -> Vec<SchemaRow> {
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

fn read_rows(conn: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut statement = conn.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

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

    assert_eq!(upgrade(&mut conn, 114).unwrap(), 115);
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

#[test]
fn import_keys_are_unique_and_the_replica_does_not_capture_import_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = tests_114::store_at_114(&dir.path().join("mc.db"));
    upgrade(&mut conn, 114).unwrap();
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

#[test]
fn import_completion_time_is_set_with_done() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = tests_114::store_at_114(&dir.path().join("mc.db"));
    upgrade(&mut conn, 114).unwrap();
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
