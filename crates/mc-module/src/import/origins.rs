//! The durable map from a source key to its local copy.

use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) struct Origin {
    pub destination_key: String,
    pub import_id: String,
    pub app_move_id: Option<String>,
    pub proof: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct SourceKey<'a> {
    pub namespace: &'a str,
    pub table: &'a str,
    pub key: &'a str,
}

#[derive(Clone, Copy)]
pub(crate) struct MoveOwner<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub source: &'a str,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CopyProof {
    pub kind: String,
    pub source: String,
    pub stamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_stamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_fields: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_move: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<(String, String)>,
}

impl SourceKey<'_> {
    pub(crate) fn find(self, tx: &Transaction<'_>) -> rusqlite::Result<Option<Origin>> {
        tx.prepare_cached(
            "SELECT destination_key, import_id, app_move_id, app_move_copy FROM mc_import_origins
              WHERE namespace = ?1 AND source_table = ?2 AND source_key = ?3",
        )?
        .query_row(params![self.namespace, self.table, self.key], |row| {
            Ok(Origin {
                destination_key: row.get(0)?,
                import_id: row.get(1)?,
                app_move_id: row.get(2)?,
                proof: row.get(3)?,
            })
        })
        .optional()
    }

    /// Call in the same IMMEDIATE transaction that checked for this origin
    /// and inserted the destination row.
    pub(crate) fn record(
        self,
        tx: &Transaction<'_>,
        destination: &str,
        import_id: &str,
    ) -> rusqlite::Result<()> {
        tx.prepare_cached(
            "INSERT INTO mc_import_origins
                 (namespace, source_table, source_key, destination_key, import_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            self.namespace,
            self.table,
            self.key,
            destination,
            import_id
        ])?;
        Ok(())
    }

    pub(crate) fn record_copy(
        self,
        tx: &Transaction<'_>,
        destination: &str,
        import_id: &str,
        owner: Option<MoveOwner<'_>>,
    ) -> rusqlite::Result<()> {
        self.record(tx, destination, import_id)?;
        if let Some(owner) = owner {
            let stamp = if destination == "skipped" {
                None
            } else {
                Some(
                    destination_stamp(tx, self.table, destination)?
                        .ok_or(rusqlite::Error::QueryReturnedNoRows)?,
                )
            };
            let proof = CopyProof {
                kind: owner.kind.into(),
                source: owner.source.into(),
                stamp,
                source_stamp: None,
                destination_fields: None,
                previous_move: None,
                comparison: None,
            };
            self.save_proof(tx, owner.id, &proof)?;
        }
        Ok(())
    }

    pub(crate) fn save_proof(
        self,
        tx: &Transaction<'_>,
        owner: &str,
        proof: &CopyProof,
    ) -> rusqlite::Result<()> {
        tx.prepare_cached(
            "UPDATE mc_import_origins SET app_move_id=?4,app_move_copy=?5
             WHERE namespace=?1 AND source_table=?2 AND source_key=?3",
        )?
        .execute(params![
            self.namespace,
            self.table,
            self.key,
            owner,
            encode_proof(proof)?
        ])?;
        Ok(())
    }
}

pub(crate) fn encode_proof(proof: &CopyProof) -> rusqlite::Result<String> {
    serde_json::to_string(proof)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(crate) fn decode_proof(proof: &str) -> rusqlite::Result<CopyProof> {
    serde_json::from_str(proof).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

/// The destination table and a condition that finds the row of key `?1`.
/// Only tables and destination-key expressions used by the project copier.
fn destination_shape(source: &str) -> rusqlite::Result<(&str, String)> {
    if source == super::session_note_origins::TABLE {
        return Ok(("notes", by_key("CAST(id AS TEXT)")));
    }
    if matches!(source, "memories" | "user_memories") {
        return Ok(("memories", by_key("CAST(id AS TEXT)")));
    }
    super::project::child_destination_key(source)
        .or_else(|| super::project_tables::destination_key(source))
        .map(|key| (source, by_key(key)))
        .ok_or(rusqlite::Error::InvalidQuery)
}

/// `key` builds a row's key from its columns. Comparing that expression with
/// `?1` would read the whole table for every row, inside a write transaction.
/// Taking `?1` apart instead lets SQLite use the table's own index.
fn by_key(key: &str) -> String {
    let inner = |start: &str, end: &str| key.strip_prefix(start)?.strip_suffix(end);
    if let Some(column) = inner("CAST(", " AS TEXT)") {
        return format!("{column}=CAST(?1 AS INTEGER)");
    }
    if let Some(columns) = inner("json_array(", ")") {
        return columns
            .split(", ")
            .enumerate()
            .map(|(at, column)| format!("{column}=json_extract(?1,'$[{at}]')"))
            .collect::<Vec<_>>()
            .join(" AND ");
    }
    format!("{key}=?1")
}

pub(crate) fn destination_stamp(
    conn: &Connection,
    source: &str,
    key: &str,
) -> rusqlite::Result<Option<String>> {
    let (table, by) = destination_shape(source)?;
    let cols = match table {
        "memories" => "revision",
        // Verify updates its clock without changing the chosen file mapping.
        "memory_verifications" => "memory_id,file_path,mapped_at,mapping_origin",
        _ => "*",
    };
    stamp(
        conn,
        &format!("SELECT {cols} FROM main.{table} AS c WHERE {by}"),
        key,
    )
}

pub(crate) fn destination_fields(
    conn: &Connection,
    source: &str,
    key: &str,
) -> rusqlite::Result<Option<String>> {
    match source {
        "memories" | "user_memories" => stamp(
            conn,
            "SELECT revision,content,status,category,importance,expires_at,level,owner_id
               FROM main.memories WHERE id=CAST(?1 AS INTEGER)",
            key,
        ),
        _ => destination_stamp(conn, source, key),
    }
}

pub(crate) fn stamp(conn: &Connection, sql: &str, key: &str) -> rusqlite::Result<Option<String>> {
    let mut statement = conn.prepare_cached(sql)?;
    let mut rows = statement.query([key])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let mut digest = Sha256::new();
    hash_row(&mut digest, row)?;
    Ok(Some(format!("{:x}", digest.finalize())))
}

pub(crate) fn destination_exists(
    conn: &Connection,
    source: &str,
    key: &str,
) -> rusqlite::Result<bool> {
    let (table, by) = destination_shape(source)?;
    conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM main.{table} AS c WHERE {by})"
    ))?
    .query_row([key], |r| r.get(0))
}

pub(crate) fn delete_destination(
    conn: &Connection,
    source: &str,
    key: &str,
) -> rusqlite::Result<()> {
    let (table, by) = destination_shape(source)?;
    conn.prepare_cached(&format!("DELETE FROM main.{table} AS c WHERE {by}"))?
        .execute([key])?;
    Ok(())
}

pub(crate) fn hash_row(digest: &mut Sha256, row: &rusqlite::Row<'_>) -> rusqlite::Result<()> {
    for column in 0..row.as_ref().column_count() {
        let (tag, bytes): (u8, &[u8]) = match row.get_ref(column)? {
            ValueRef::Null => (0, &[]),
            ValueRef::Integer(n) => {
                digest.update([1]);
                digest.update(n.to_le_bytes());
                continue;
            }
            ValueRef::Real(n) => {
                digest.update([2]);
                digest.update(n.to_le_bytes());
                continue;
            }
            ValueRef::Text(s) => (3, s),
            ValueRef::Blob(b) => (4, b),
        };
        digest.update([tag]);
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copied_row_is_found_through_an_index_of_its_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mc.db");
        drop(crate::context_db::ContextDb::create(&path).unwrap());
        let conn = Connection::open(path).unwrap();
        let children = super::super::project::child_tables();
        let tables = super::super::project_tables::copied_tables();
        for source in ["memories", "user_memories"]
            .into_iter()
            .chain(children)
            .chain(tables)
        {
            let (table, by) = destination_shape(source).unwrap();
            let plan: String = conn
                .query_row(
                    &format!("EXPLAIN QUERY PLAN SELECT * FROM main.{table} AS c WHERE {by}"),
                    [r#"["a","b","c"]"#],
                    |row| row.get(3),
                )
                .unwrap();
            assert!(plan.starts_with("SEARCH"), "{source}: {plan}");
        }
    }
}
