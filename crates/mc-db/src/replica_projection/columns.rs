use rusqlite::{params_from_iter, types::Value as Sql, Connection};
use serde_json::{Map, Value};

use crate::{
    context_migrations::replica_schema::{Table, MEMORIES, OBSERVATIONS},
    memory_writes::now_ms,
    replica_writer::snapshot::{merged_metadata, to_sql},
};

use super::{plain, written_status};

/// Insert a body, temporarily archiving a live memory until its fact is settled.
pub fn insert_columns(
    tx: &Connection,
    table: &Table,
    global_id: &str,
    revision: i64,
    snapshot: &Map<String, Value>,
) -> rusqlite::Result<i64> {
    let now = now_ms();
    let mut columns: Vec<String> = Vec::new();
    let mut values: Vec<Sql> = Vec::new();
    let status = written_status(table, snapshot);
    for column in plain(table) {
        if let Some(value) = snapshot.get(column) {
            columns.push(column.to_owned());
            values.push(match (&status, column) {
                (Some(status), "status") => status.clone(),
                _ => to_sql(value),
            });
        }
    }
    if status.is_some() && !snapshot.contains_key("status") {
        columns.push("status".into());
        values.push(Sql::Text("archived".into()));
    }
    let extra: &[(&str, Sql)] = match table.kind {
        "memory" => &[
            ("last_seen_at", Sql::Integer(now)),
            ("updated_at", Sql::Integer(now)),
        ],
        "observation" => &[("session_id", Sql::Text(String::new()))],
        _ => &[("updated_at", Sql::Integer(now))],
    };
    for (column, value) in extra {
        columns.push((*column).to_owned());
        values.push(value.clone());
    }
    columns.push("global_id".into());
    values.push(Sql::Text(global_id.to_owned()));
    columns.push("revision".into());
    values.push(Sql::Integer(revision.max(1)));
    if table.kind == MEMORIES.kind {
        columns.push("metadata_json".into());
        values.push(
            match merged_metadata(snapshot.get("metadata_json").unwrap_or(&Value::Null), None) {
                Some(text) => Sql::Text(text),
                None => Sql::Null,
            },
        );
    }
    tx.execute(
        &format!(
            "INSERT INTO {} ({}) VALUES ({})",
            table.name,
            columns.join(", "),
            vec!["?"; columns.len()].join(", ")
        ),
        params_from_iter(values),
    )?;
    Ok(tx.last_insert_rowid())
}

/// Values from before the update that determine local history and index work.
pub struct ColumnUpdate {
    pub old_text: Option<String>,
    pub old_question: Option<String>,
    pub old_revision: i64,
    pub text_changed: bool,
}

/// Update only replicated columns, keeping this computer’s local fields.
pub fn update_columns(
    tx: &Connection,
    table: &Table,
    local: i64,
    revision: i64,
    snapshot: &Map<String, Value>,
) -> rusqlite::Result<ColumnUpdate> {
    update(tx, table, local, revision, snapshot, None, true)
}

/// A frozen winning body is also the previous physical state of the shared
/// fields. Omit unchanged columns so a metadata edit doesn't reindex text.
pub fn update_shared_columns(
    tx: &Connection,
    table: &Table,
    local: i64,
    snapshot: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
    rewrite_own_state: bool,
) -> rusqlite::Result<ColumnUpdate> {
    update(tx, table, local, 0, snapshot, previous, rewrite_own_state)
}

fn update(
    tx: &Connection,
    table: &Table,
    local: i64,
    revision: i64,
    snapshot: &Map<String, Value>,
    previous: Option<&Map<String, Value>>,
    rewrite_own_state: bool,
) -> rusqlite::Result<ColumnUpdate> {
    let memory = table.kind == MEMORIES.kind;
    let (text_column, old_text, old_question, metadata, old_revision): (
        &str,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    ) = match table.kind {
        "memory" => tx
            .prepare_cached("SELECT content, metadata_json, revision FROM memories WHERE id = ?1")?
            .query_row([local], |row| {
                Ok(("content", row.get(0)?, None, row.get(1)?, row.get(2)?))
            })?,
        "observation" => tx
            .prepare_cached("SELECT content, revision FROM memory_observations WHERE id = ?1")?
            .query_row([local], |row| {
                Ok(("content", row.get(0)?, None, None, row.get(1)?))
            })?,
        _ => tx
            .prepare_cached("SELECT answer, question, revision FROM primers WHERE id = ?1")?
            .query_row([local], |row| {
                Ok(("answer", row.get(0)?, row.get(1)?, None, row.get(2)?))
            })?,
    };
    let status = rewrite_own_state
        .then(|| written_status(table, snapshot))
        .flatten();
    let changed = |key| previous.is_none_or(|old| old.get(key) != snapshot.get(key));
    let mut sets: Vec<String> = Vec::new();
    let mut values: Vec<Sql> = Vec::new();
    for column in plain(table) {
        if let Some(value) = snapshot
            .get(column)
            .filter(|_| changed(column) || (column == "status" && rewrite_own_state))
        {
            values.push(match (&status, column) {
                (Some(status), "status") => status.clone(),
                _ => to_sql(value),
            });
            sets.push(format!("{column} = ?{}", values.len()));
        }
    }
    if let (Some(status), false) = (&status, snapshot.contains_key("status")) {
        values.push(status.clone());
        sets.push(format!("status = ?{}", values.len()));
    }
    values.push(Sql::Integer(revision));
    sets.push(format!("revision = MAX(revision + 1, ?{})", values.len()));
    if table.kind != OBSERVATIONS.kind {
        values.push(Sql::Integer(now_ms()));
        sets.push(format!("updated_at = ?{}", values.len()));
    }
    if memory && changed("metadata_json") {
        values.push(
            match merged_metadata(
                snapshot.get("metadata_json").unwrap_or(&Value::Null),
                metadata.as_deref(),
            ) {
                Some(text) => Sql::Text(text),
                None => Sql::Null,
            },
        );
        sets.push(format!("metadata_json = ?{}", values.len()));
    }
    values.push(Sql::Integer(local));
    tx.prepare_cached(&format!(
        "UPDATE {} SET {} WHERE id = ?{}",
        table.name,
        sets.join(", "),
        values.len()
    ))?
    .execute(params_from_iter(values))?;
    let new_text = snapshot.get(text_column).and_then(Value::as_str);
    let text_changed = new_text.is_some() && new_text != old_text.as_deref();
    Ok(ColumnUpdate {
        old_text,
        old_question,
        old_revision,
        text_changed,
    })
}
