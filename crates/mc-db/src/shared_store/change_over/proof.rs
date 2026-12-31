use rusqlite::{params, Connection};

use super::{legacy::Remembered, FACTS, PROOF_START, PROVED};

fn schema_cookie(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "schema_version", |row| row.get(0))
}

/// Fix the high-water marks for the proof. Once capture is installed, any
/// later insert commits its global ID and a `shared_changes` insert record
/// together. The ordinary writer builds its first version after change-over.
pub(super) fn start(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE shared_change_over SET phase = ?1, local_after = NULL, global_after = NULL,
           proof_id = NULL, proof_schema = ?2,
           memory_end = (SELECT max(id) FROM memories),
           observation_end = (SELECT max(id) FROM memory_observations),
           primer_end = (SELECT max(id) FROM primers)",
        params![PROOF_START, schema_cookie(conn)?],
    )?;
    Ok(())
}

pub(super) fn covered_id(conn: &Connection, row: &Remembered) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM shared_rows INDEXED BY shared_rows_exportable
                       WHERE id = ?1 AND shared_rank IS NOT NULL)
             OR EXISTS(SELECT 1 FROM shared_rows INDEXED BY shared_rows_private
                       WHERE id = ?1 AND private_rank IS NOT NULL)
             OR EXISTS(SELECT 1 FROM shared_conversion_skipped WHERE id = ?1)
             OR (?2 AND (SELECT change FROM shared_changes WHERE global_id = ?1
                           ORDER BY sequence LIMIT 1) IS 'insert')",
    )?
    .query_row(params![row.id, row.unsettled_identity()], |r| r.get(0))
}

/// Every row has its version now, so the copies of a fact can be compared.
pub(super) fn covered(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE shared_change_over SET phase = ?1, local_after = NULL",
        [FACTS],
    )?;
    Ok(())
}

pub(super) fn complete(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE shared_change_over SET phase = ?1, proof_id = conversion_id",
        [PROVED],
    )?;
    Ok(())
}

pub(super) fn certified(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT phase = ?1 AND proof_id IS conversion_id AND proof_schema IS ?2 FROM shared_change_over",
        params![PROVED, schema_cookie(conn)?], |row| row.get(0),
    )
}
