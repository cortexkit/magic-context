use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

/// A decided fact and its receipt are not copied when adding a chat to the
/// backup. The backup may already have the link that future deletion needs. Match
/// both ends of that link by publication and fact index, not by row id.
fn linked_in_backup(conn: &Connection, key: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS (
           SELECT 1 FROM import_source.memory_decision_receipts sr
           JOIN import_source.memory_pending_facts sf ON sf.id=sr.fact_id
           JOIN import_source.memory_publications sp ON sp.publication_id=sf.publication_id
           JOIN main.memory_decision_receipts dr ON dr.decision_key=sr.decision_key
           JOIN main.memory_pending_facts df ON df.id=dr.fact_id
               AND df.publication_id=sf.publication_id AND df.fact_index=sf.fact_index
           JOIN main.memory_publications dp ON dp.publication_id=df.publication_id
               AND dp.source_session_id=sp.source_session_id
           WHERE sr.decision_key=?1)",
    )?
    .query_row([key], |row| row.get(0))
}

/// A restored revision can contain a wrapper around evidence from an earlier
/// decision. The innermost decision identifies the chat the words came from.
fn original_key<'a>(value: &'a Value, key: &'a str) -> &'a str {
    let key = value["restoredDecisionKey"].as_str().unwrap_or(key);
    value
        .get("originalEvidence")
        .map_or(key, |inner| original_key(inner, key))
}

pub(super) fn remove_unlinked_history(conn: &Connection, memory: i64) -> rusqlite::Result<()> {
    let mut statement = conn.prepare_cached(
        "SELECT id, decision_key, evidence_json FROM memory_history
          WHERE memory_id=?1 AND evidence_json <> '[]'",
    )?;
    let rows = statement
        .query_map([memory], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, key, text) in rows {
        let linked = serde_json::from_str::<Value>(&text)
            .ok()
            .map(|value| linked_in_backup(conn, original_key(&value, &key)))
            .transpose()?
            .unwrap_or(false);
        if !linked {
            conn.prepare_cached("UPDATE memory_history SET evidence_json='[]' WHERE id=?1")?
                .execute([id])?;
        }
    }
    Ok(())
}
