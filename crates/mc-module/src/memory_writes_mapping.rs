//! Memory verification mappings and their journal representation.

use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// The origin of a mapping the model chose.
pub(crate) const MAPPER: &str = "mapper";

pub(crate) const ATTEMPT_KEY: &str = "dreamerMappingAttempt";

pub(crate) const METADATA_OBJECT: &str = "CASE WHEN json_valid(metadata_json)
    THEN CASE WHEN json_type(metadata_json) = 'object' THEN metadata_json ELSE '{}' END
    ELSE '{}' END";

/// One row of a memory's mapping, as `memory_verifications` holds it. The
/// file-independent mark is the row with the empty path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MappingRow {
    pub file_path: String,
    pub mapping_origin: String,
    /// When verify last checked the memory against the file; 0 when mapped
    /// and not yet checked.
    pub verified_at: i64,
    pub mapped_at: i64,
}

/// Memory `id`'s mapping rows, by path.
pub(crate) fn mapping_rows(conn: &Connection, id: i64) -> rusqlite::Result<Vec<MappingRow>> {
    conn.prepare_cached(
        "SELECT file_path, mapping_origin, verified_at, mapped_at FROM memory_verifications
          WHERE memory_id = ?1 ORDER BY file_path",
    )?
    .query_map(params![id], |row| {
        Ok(MappingRow {
            file_path: row.get(0)?,
            mapping_origin: row.get(1)?,
            verified_at: row.get(2)?,
            mapped_at: row.get(3)?,
        })
    })?
    .collect()
}

/// Replace memory `id`'s mapping with `rows`; none leaves it unmapped.
pub(crate) fn put_mapping(conn: &Connection, id: i64, rows: &[MappingRow]) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM memory_verifications WHERE memory_id = ?1",
        params![id],
    )?;
    for row in rows {
        conn.execute(
            "INSERT INTO memory_verifications(memory_id, file_path, verified_at, mapped_at, mapping_origin)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, row.file_path, row.verified_at, row.mapped_at, row.mapping_origin],
        )?;
    }
    if rows
        .iter()
        .any(|row| !row.file_path.is_empty() || row.mapping_origin == MAPPER)
    {
        clear_attempt(conn, id)?;
    }
    Ok(())
}

/// Whether two mappings name the same files with the same origins. When
/// verify last checked them doesn't count.
pub(crate) fn same_mapping(a: &[MappingRow], b: &[MappingRow]) -> bool {
    let key = |rows: &[MappingRow]| {
        let mut key: Vec<(String, String)> = rows
            .iter()
            .map(|row| (row.file_path.clone(), row.mapping_origin.clone()))
            .collect();
        key.sort();
        key
    };
    key(a) == key(b)
}

/// A mapping as the journal records it.
pub(crate) fn mapping_json(rows: &[MappingRow]) -> Value {
    Value::Array(
        rows.iter()
            .map(|row| {
                json!({
                    "filePath": row.file_path,
                    "mappingOrigin": row.mapping_origin,
                    "verifiedAt": row.verified_at,
                    "mappedAt": row.mapped_at,
                })
            })
            .collect(),
    )
}

/// A mapping the journal recorded; `None` when `value` isn't one.
pub(crate) fn mapping_of_json(value: &Value) -> Option<Vec<MappingRow>> {
    value
        .as_array()?
        .iter()
        .map(|row| {
            Some(MappingRow {
                file_path: row["filePath"].as_str()?.to_owned(),
                mapping_origin: row["mappingOrigin"].as_str()?.to_owned(),
                verified_at: row["verifiedAt"].as_i64()?,
                mapped_at: row["mappedAt"].as_i64()?,
            })
        })
        .collect()
}

pub(crate) fn clear_attempt(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "UPDATE memories SET metadata_json = json_remove(metadata_json, '$.{ATTEMPT_KEY}')
                  WHERE id = ?1 AND json_type({METADATA_OBJECT}, '$.{ATTEMPT_KEY}') IS NOT NULL"
        ),
        [id],
    )?;
    Ok(())
}
