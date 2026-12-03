//! Score revisions and their append-only children must change owners together.

use rusqlite::{params, Connection};
use serde_json::Value;
use std::collections::BTreeSet;

/// A staged operation interpreted by the replay loop, not a SQL statement.
pub(crate) const REKEY: &str = "rekey score revisions with selections";

pub(super) fn rekey(conn: &Connection, args: &[Value]) -> Result<u64, String> {
    let invalid = || {
        "move_progress_invalid: expected a score batch with revision and selection lists".to_owned()
    };
    let [source, target, revisions, captured, without_revision] = args else {
        return Err(invalid());
    };
    let [Some(source), Some(target), Some(revisions), Some(captured), Some(without_revision)] =
        [source, target, revisions, captured, without_revision].map(Value::as_str)
    else {
        return Err(invalid());
    };
    let captured: BTreeSet<i64> =
        serde_json::from_str(captured).map_err(|error| error.to_string())?;
    rekey_scores(conn, source, target, revisions, &captured, without_revision)
        .map_err(|error| error.to_string())
}

fn rekey_scores(
    conn: &Connection,
    source: &str,
    target: &str,
    revisions: &str,
    captured: &BTreeSet<i64>,
    without_revision: &str,
) -> rusqlite::Result<u64> {
    // The replay transaction already owns the writer lock. Read late
    // children here so none can be inserted between the read and deletion.
    conn.pragma_update(None, "defer_foreign_keys", true)?;
    let rows = conn
        .prepare(
            "SELECT rowid,compartment_id,sequence,revision_id,origin,job_id,batch_id,attempt_id
           FROM compartment_score_selections WHERE session_id=?1 AND (
                revision_id IN (SELECT value FROM json_each(?2)) OR
                (revision_id IS NULL AND sequence IN (SELECT value FROM json_each(?3))))
          ORDER BY sequence",
        )?
        .query_map(params![source, revisions, without_revision], |row| {
            (0..8)
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<Result<Vec<_>, _>>()
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut delete = conn.prepare_cached(
        "DELETE FROM compartment_score_selections WHERE rowid=?1 AND session_id=?2",
    )?;
    for row in &rows {
        delete.execute(params![row[0], source])?;
    }
    conn.execute("UPDATE compartment_score_revisions SET session_id=?1 WHERE session_id=?2 AND id IN (SELECT value FROM json_each(?3))",
        params![target,source,revisions])?;
    let mut insert=conn.prepare_cached(
        "INSERT INTO compartment_score_selections(rowid,compartment_id,sequence,revision_id,origin,job_id,batch_id,attempt_id,session_id)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
    )?;
    let mut late = 0;
    for row in &rows {
        let sequence = match row[2] {
            rusqlite::types::Value::Integer(seq) => seq,
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        late += u64::from(!captured.contains(&sequence));
        insert.execute(params![
            row[0], row[1], row[2], row[3], row[4], row[5], row[6], row[7], target
        ])?;
    }
    Ok(late)
}
