use std::fmt;

use mc_base::storage_values::store_failed;
use rusqlite::{ffi, Connection, Error};
use serde::{Deserialize, Serialize};

use crate::agent_data::snapshot::ReadError;

use super::{plan, Fault, Result};

#[derive(Debug)]
pub(super) struct Unusable(pub &'static str);

impl fmt::Display for Unusable {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.0)
    }
}

impl std::error::Error for Unusable {}

/// A storage failure is not evidence that the source record is bad. Only
/// known row errors may become a skip and let startup acknowledge the restore.
pub(super) fn bad_record(error: &(dyn std::error::Error + 'static)) -> bool {
    if error.is::<Unusable>() || error.is::<serde_json::Error>() {
        return true;
    }
    if let Some(error) = error.downcast_ref::<ReadError>() {
        return match error {
            ReadError::Sqlite(error) => bad_record(error),
            _ => true,
        };
    }
    error.downcast_ref::<Error>().is_some_and(unreadable_row)
        || matches!(error.downcast_ref::<Error>(), Some(Error::SqliteFailure(code, _)) if matches!(
            code.extended_code, ffi::SQLITE_CONSTRAINT_UNIQUE | ffi::SQLITE_CONSTRAINT_PRIMARYKEY
            | ffi::SQLITE_CONSTRAINT_NOTNULL | ffi::SQLITE_CONSTRAINT_CHECK | ffi::SQLITE_CONSTRAINT_FOREIGNKEY
            | ffi::SQLITE_CONSTRAINT_DATATYPE | ffi::SQLITE_MISMATCH
        ))
}

fn unreadable_row(error: &Error) -> bool {
    !store_failed(error)
}

/// A row that cannot be decoded is not evidence of a match. Keep SQLite
/// failures, such as a damaged page or interrupted scan, visible to callers.
pub(super) fn lookup<T>(row: rusqlite::Result<T>) -> Option<rusqlite::Result<T>> {
    match row {
        Err(error) if unreadable_row(&error) => None,
        row => Some(row),
    }
}

/// Whose chats a list names: the backup's, which stay where they are, or
/// this computer's own from before the restore, which are carried over.
#[derive(Clone, Copy)]
pub(super) enum Inventory {
    Backup,
    Source,
}

impl Inventory {
    /// A chat whose name can't be decoded is on neither list. One of this
    /// computer's own stays in the undo folder, as any unreadable record.
    pub(super) fn row<T>(self, row: rusqlite::Result<T>) -> Option<rusqlite::Result<T>> {
        match (self, row) {
            (Self::Source, Err(error)) if unreadable_row(&error) => {
                skipped("chat", "unreadable name", &error.into());
                None
            }
            (_, row) => lookup(row),
        }
    }
}

#[cfg(test)]
#[test]
fn a_sqlite_scan_failure_is_not_an_unreadable_row() {
    let conn = Connection::open_in_memory().unwrap();
    let result = conn.query_row("SELECT json_extract('not JSON', '$.key')", [], |row| {
        row.get::<_, String>(0)
    });
    assert!(matches!(
        lookup(result),
        Some(Err(Error::SqliteFailure(..)))
    ));
}

pub(super) fn skipped(kind: &str, id: impl fmt::Display, error: &Fault) {
    tracing::warn!(kind, %id, %error, "ck-mc: a local record was left in the restore undo folder");
}

/// SQLite's non-strict tables can contain a value with a different storage
/// class. Do not copy a row that readers of the restored store cannot decode.
pub(super) fn validate_row(conn: &Connection, table: &str, id: i64) -> Result<()> {
    let wrong = wrong_types(conn, table)?;
    let wrong: bool = conn
        .prepare_cached(&format!(
            "SELECT {wrong} FROM import_source.{} WHERE id = ?1",
            crate::agent_data::snapshot::quoted(table),
        ))?
        .query_row([id], |row| row.get(0))?;
    if wrong {
        return Err(Unusable("a column holds a value of the wrong kind").into());
    }
    Ok(())
}

pub(super) fn validate_scope(
    conn: &Connection,
    schema: &str,
    table: &str,
    scope: &str,
    params: impl rusqlite::Params,
) -> Result<()> {
    let wrong = wrong_types(conn, table)?;
    let wrong: bool = conn
        .prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM {schema}.{} WHERE {scope} AND ({wrong}))",
            crate::agent_data::snapshot::quoted(table),
        ))?
        .query_row(params, |row| row.get(0))?;
    if wrong {
        return Err(Unusable("a related row holds a value of the wrong kind").into());
    }
    Ok(())
}

fn wrong_types(conn: &Connection, table: &str) -> rusqlite::Result<String> {
    use crate::agent_data::snapshot::quoted;
    let columns = conn
        .prepare_cached("SELECT name, upper(type) FROM pragma_table_info(?1)")?
        .query_map([table], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(columns
        .into_iter()
        .filter_map(|(column, data_type)| {
            let column = quoted(&column);
            let kinds = match data_type.as_str() {
                "INTEGER" => "'integer'",
                "TEXT" => "'text'",
                "REAL" => "'integer', 'real'",
                "BLOB" => "'blob'",
                _ => return None,
            };
            Some(format!("typeof({column}) NOT IN ('null', {kinds})"))
        })
        .chain(["0".into()])
        .collect::<Vec<_>>()
        .join(" OR "))
}

#[derive(Default, Deserialize, Serialize)]
pub(super) struct NumbersReceipt {
    pub map: super::memories::Numbers,
    pub skipped: usize,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Notice {
    pub(crate) at_ms: i64,
    pub(crate) chats: usize,
    pub(crate) memories: usize,
    pub(crate) notes: usize,
}

const NOTICE_KEY: &str = "restore:last_skipped_records";

impl Notice {
    pub(super) fn write(&self, conn: &Connection) -> Result<()> {
        plan::write(conn, NOTICE_KEY, self)
    }

    pub(crate) fn read(conn: &Connection) -> Result<Option<Self>> {
        plan::read(conn, NOTICE_KEY)
    }
}
