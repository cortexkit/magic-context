//! Connection-local metadata checks for unit-test stores.

use std::path::Path;
use std::sync::OnceLock;

use rusqlite::{params, Connection};

const INSERT_TRIGGER: &str = "fixture_classed_metadata_insert";
const UPDATE_TRIGGER: &str = "fixture_classed_metadata_update";

fn trigger_sql() -> &'static str {
    static SQL: OnceLock<String> = OnceLock::new();
    SQL.get_or_init(|| {
        let allowed = super::FAMILIES
            .iter()
            .map(|(name, _)| {
                let literal = name.replace('\'', "''");
                if name.ends_with(':') {
                    format!("substr(NEW.key, 1, {}) COLLATE BINARY = '{literal}'", name.len())
                } else {
                    format!("NEW.key COLLATE BINARY = '{literal}'")
                }
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        [(INSERT_TRIGGER, "INSERT"), (UPDATE_TRIGGER, "UPDATE")]
            .into_iter()
            .map(|(name, op)| {
                format!("CREATE TEMP TRIGGER IF NOT EXISTS {name} BEFORE {op} ON main.schema_migrations_meta
                         WHEN NOT COALESCE({allowed}, 0)
                         BEGIN SELECT RAISE(ABORT, 'unclassified schema_migrations_meta key'); END;")
            })
            .collect()
    })
}

fn applies(conn: &Connection) -> rusqlite::Result<bool> {
    if conn.is_readonly("main")? {
        return Ok(false);
    }
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name = 'schema_migrations_meta' AND type = 'table')",
        [], |row| row.get(0),
    )
}

fn enable(conn: &Connection) {
    conn.execute_batch(trigger_sql())
        .expect("installing the test metadata write guard");
}

/// Called only after the open and schema validation have succeeded.
pub(crate) fn install(conn: &Connection) {
    if applies(conn).expect("checking the test metadata write guard on a validated store") {
        enable(conn);
    }
}

/// SQLite can open a file without reading its schema. If that first read
/// fails, leave it to the caller's own query to report the database error.
pub(crate) fn install_after_lazy_open(conn: &Connection) {
    if let Ok(true) = applies(conn) {
        enable(conn);
    }
}

pub(crate) fn open(path: impl AsRef<Path>) -> rusqlite::Result<Connection> {
    let conn =
        crate::sqlite_checkpoint::open_context(path.as_ref(), rusqlite::OpenFlags::default())?;
    install_after_lazy_open(&conn);
    Ok(conn)
}

/// Seed an intentionally unclassed fixture row without disabling the guard
/// for any other write. The temporary trigger is restored before returning.
pub(crate) fn insert_unclassified_fixture(
    conn: &Connection,
    key: &str,
    value: &str,
    reason: &str,
) -> rusqlite::Result<()> {
    assert!(super::class(key).is_none() && !reason.trim().is_empty());
    conn.execute_batch("SAVEPOINT fixture_unclassified_metadata")?;
    let result = (|| {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS temp.{INSERT_TRIGGER}"))?;
        conn.execute(
            "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        install(conn);
        Ok(())
    })();
    if result.is_err() {
        conn.execute_batch("ROLLBACK TO fixture_unclassified_metadata")?;
    }
    conn.execute_batch("RELEASE fixture_unclassified_metadata")?;
    result
}
