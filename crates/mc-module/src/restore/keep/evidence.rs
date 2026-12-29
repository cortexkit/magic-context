use rusqlite::Connection;
use serde_json::Value;

use super::records;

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

pub(super) fn retained_key(
    conn: &Connection,
    key: &str,
    value: &Value,
) -> rusqlite::Result<Option<String>> {
    let original = original_key(value, key);
    if linked_in_backup(conn, original)? {
        return Ok(Some(original.to_owned()));
    }
    // An earlier restore may have renamed the decision while leaving the
    // chat receipt under its original key.
    let alias = conn
        .prepare_cached(
            "SELECT receipt_json FROM import_source.memory_journal
          WHERE decision_key=?1 AND typeof(receipt_json)='text'",
        )?
        .query_row([original], |row| row.get::<_, String>(0));
    let alias = records::lookup(alias).transpose()?;
    let alias = alias
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    if let Some(alias) = alias
        .as_ref()
        .and_then(|value| value["restoredDecisionKey"].as_str())
    {
        if linked_in_backup(conn, alias)? {
            return Ok(Some(alias.to_owned()));
        }
    }
    Ok(None)
}
