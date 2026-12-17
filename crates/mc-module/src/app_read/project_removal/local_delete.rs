//! Revision-checked deletion of data this computer owns.

use rusqlite::types::Value as Sql;
use rusqlite::{params, params_from_iter, OptionalExtension, Transaction};
use serde_json::Value;

use super::inventory::{
    local_revision_columns, local_row_revision, record_tables, row_revision,
    stored_revision_columns, REPLICATED,
};

#[derive(PartialEq, Eq)]
pub(super) enum LocalOutcome {
    Deleted,
    Kept,
    Gone,
}

pub(super) fn delete_local(
    tx: &Transaction<'_>,
    project: &str,
    group: &str,
    kind: &str,
    id: &Value,
    revision: &Value,
) -> rusqlite::Result<LocalOutcome> {
    let Some(revision) = revision.as_str() else {
        return Ok(LocalOutcome::Kept);
    };
    if matches!(group, "memories_local" | "answers_local") {
        return delete_local_replica_row(tx, project, group, kind, id, revision);
    }
    let (table, selection) = match (group, kind) {
        ("notes", "notes") => ("notes", "r.project_path = ?1 AND r.type <> 'session'"),
        ("notes", "smart_notes") => ("smart_notes", "r.project_path = ?1"),
        // The commit's own delete trigger uses this map to erase its full-text
        // entry. Preserve it until that delete, even in an older review.
        ("records", "git_commit_fts_rowid_map") => return Ok(LocalOutcome::Gone),
        ("records", "dream_locks" | "git_sweep_coordinator") => return Ok(LocalOutcome::Gone),
        ("records", _) => record_tables()
            .into_iter()
            .find_map(|(table, selection, _)| (table == kind).then_some((table, selection)))
            .ok_or(rusqlite::Error::InvalidQuery)?,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    let mut keys = tx
        .prepare_cached("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")?
        .query_map([table], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if keys.is_empty() {
        keys.push("rowid".into());
    }
    let parts: Vec<_> = if keys.len() == 1 {
        vec![id]
    } else {
        id.as_array()
            .ok_or(rusqlite::Error::InvalidQuery)?
            .iter()
            .collect()
    };
    if keys.len() != parts.len() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut bindings = vec![Sql::Text(project.to_owned())];
    for part in parts {
        bindings.push(from_key(part)?);
    }
    let mut condition = format!("({selection})");
    for (index, key) in keys.iter().enumerate() {
        condition.push_str(&format!(
            " AND r.\"{}\" IS ?{}",
            key.replace('"', "\"\""),
            index + 2
        ));
    }
    let found = {
        let mut stmt =
            tx.prepare_cached(&format!("SELECT r.* FROM {table} AS r WHERE {condition}"))?;
        let columns = stored_revision_columns(table, &stmt, 0);
        stmt.query_row(params_from_iter(&bindings), |row| {
            row_revision(row, columns)
        })
        .optional()?
    };
    let Some(found) = found else {
        return Ok(LocalOutcome::Gone);
    };
    if found != revision {
        return Ok(LocalOutcome::Kept);
    }
    // The trigger would otherwise erase newly added or changed memberships.
    // The child-first order leaves no members when all were reviewed and still match.
    if table == "keeper_list_items" {
        condition.push_str(
            " AND NOT EXISTS (SELECT 1 FROM keeper_list_item_memories WHERE item_id = r.item_id)",
        );
    }
    match tx.execute(
        &format!("DELETE FROM {table} AS r WHERE {condition}"),
        params_from_iter(&bindings),
    ) {
        Ok(1) => Ok(LocalOutcome::Deleted),
        Ok(0) => Ok(LocalOutcome::Kept),
        Err(rusqlite::Error::SqliteFailure(code, _))
            if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY =>
        {
            Ok(LocalOutcome::Kept)
        }
        Ok(_) => Err(rusqlite::Error::InvalidQuery),
        Err(error) => Err(error),
    }
}

fn from_key(key: &Value) -> rusqlite::Result<Sql> {
    match key {
        Value::Null => Ok(Sql::Null),
        Value::String(value) => Ok(Sql::Text(value.clone())),
        Value::Number(value) => value
            .as_i64()
            .map(Sql::Integer)
            .ok_or(rusqlite::Error::InvalidQuery),
        Value::Object(object) => {
            if let Some(bits) = object.get("real_bits").and_then(Value::as_str) {
                return u64::from_str_radix(bits, 16)
                    .map(|bits| Sql::Real(f64::from_bits(bits)))
                    .map_err(|_| rusqlite::Error::InvalidQuery);
            }
            if let Some(bytes) = object.get("blob") {
                return serde_json::from_value::<Vec<u8>>(bytes.clone())
                    .map(Sql::Blob)
                    .map_err(|_| rusqlite::Error::InvalidQuery);
            }
            // A malformed SQLite TEXT key cannot be bound as a string.
            Err(rusqlite::Error::InvalidQuery)
        }
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn delete_local_replica_row(
    tx: &Transaction<'_>,
    project: &str,
    group: &str,
    kind: &str,
    id: &Value,
    revision: &str,
) -> rusqlite::Result<LocalOutcome> {
    if (group == "answers_local") != (kind == "primers") {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let (table, selection, _) = REPLICATED
        .iter()
        .copied()
        .find(|(table, ..)| *table == kind)
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let id = id.as_i64().ok_or(rusqlite::Error::InvalidQuery)?;
    let found = {
        let mut stmt = tx.prepare_cached(&format!(
            "SELECT global_id, r.* FROM {table} AS r WHERE {selection} AND id = ?2"
        ))?;
        let columns = local_revision_columns(table, &stmt, 1);
        stmt.query_row(params![project, id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?.is_some(),
                local_row_revision(table, row, columns)?,
            ))
        })
        .optional()?
    };
    match found {
        None => return Ok(LocalOutcome::Gone),
        Some((true, _)) => return Ok(LocalOutcome::Kept),
        Some((false, digest)) if digest != revision => return Ok(LocalOutcome::Kept),
        Some(_) => {}
    }
    if table == "memories" {
        // As with the person's delete, keeper rows about this memory are
        // derived from it and go with it, even without selecting records.
        crate::memory_writes::person::purge_replica_tombstone(tx, id)?;
    } else {
        tx.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id])?;
    }
    Ok(LocalOutcome::Deleted)
}
