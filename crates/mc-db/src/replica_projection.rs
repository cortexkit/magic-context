//! Operations on the local tables that both replication protocols share.

mod columns;
mod facts;
pub use columns::{insert_columns, update_columns, update_shared_columns, ColumnUpdate};
pub use facts::{fact_of, settle_fact, Fact};

use rusqlite::{params, types::Value as Sql, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::replica_writer::snapshot::LINK_COLUMNS;
use crate::{
    context_db::Change,
    context_migrations::replica_schema::{Table, MEMORIES},
};

/// A former visible memory and the document that replaced it.
pub struct Replacement<'a> {
    pub local: i64,
    pub key: &'a str,
    pub before: Option<&'a Value>,
    pub after: Option<&'a Value>,
    pub previous_text: &'a str,
    pub status_before_archive: Option<&'a str>,
    pub reason: &'a str,
    pub evidence: Value,
}

/// Record the prior revision once under the replication protocol's key.
pub fn record_replacement(tx: &Connection, entry: Replacement<'_>) -> rusqlite::Result<()> {
    use crate::memory_writes::{history_json, now_ms};
    let revision = entry
        .before
        .and_then(|before| before["revision"].as_i64())
        .unwrap_or(0);
    let after_text = entry
        .after
        .and_then(|after| after["content"].as_str())
        .unwrap_or_default();
    let mut after = json!({"version": 1, "snapshot": entry.after});
    if let Some(prior) = entry
        .status_before_archive
        .filter(|_| after["snapshot"]["status"] == "archived")
    {
        after["statusBeforeArchive"] = json!(prior);
    }
    tx.prepare_cached(
        "INSERT OR IGNORE INTO memory_history(memory_id, revision, previous_text, after_text,
        before_json, after_json, applied_at, reason, evidence_json, source_ids_json, decision_key)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?10, ?8, '[]', ?9)",
    )?
    .execute(params![
        entry.local,
        revision,
        entry.previous_text,
        after_text,
        history_json(&json!({"version": 1, "snapshot": entry.before})),
        history_json(&after),
        now_ms(),
        history_json(&entry.evidence),
        entry.key,
        entry.reason
    ])?;
    Ok(())
}

/// Record a replicated decision without copying its body into the journal.
pub fn record_journal(
    tx: &Connection,
    owner: &str,
    key: &str,
    operation: &str,
    receipt: Value,
) -> rusqlite::Result<()> {
    tx.prepare_cached("INSERT OR IGNORE INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at)
       VALUES (?1, ?2, ?3, ?4, ?5)")?
        .execute(params![owner, key, operation, receipt.to_string(), crate::memory_writes::now_ms()])?;
    Ok(())
}

/// The change notice for row `local`'s owner, as a local write of its kind
/// reports it.
pub fn owner_change(
    tx: &Connection,
    table: &Table,
    local: i64,
) -> rusqlite::Result<Option<Change>> {
    match table.kind {
        "memory" => tx
            .query_row(
                "SELECT level, owner_id FROM memories WHERE id = ?1",
                [local],
                |row| {
                    Ok(Change::Memories {
                        level: row.get(0)?,
                        owner: row.get(1)?,
                    })
                },
            )
            .optional(),
        "observation" => Ok(Some(Change::global_memories())),
        _ => tx
            .query_row(
                "SELECT project_path FROM primers WHERE id = ?1",
                [local],
                |row| Ok(Change::project_memories(&row.get::<_, String>(0)?)),
            )
            .optional(),
    }
}

/// Columns a snapshot carries as plain values.
pub fn plain(table: &Table) -> Vec<&'static str> {
    table
        .replicated
        .iter()
        .copied()
        .filter(|column| {
            !(table.kind == MEMORIES.kind
                && (LINK_COLUMNS.contains(column)
                    || matches!(*column, "merged_from" | "metadata_json")))
        })
        .collect()
}

/// The local id of memory `global`, if it is here.
pub fn local_memory(tx: &Connection, global: &str) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT r.local_id FROM replica_ids r JOIN memories m ON m.id = r.local_id
          WHERE r.global_id = ?1 AND r.kind = 'memory' AND r.deleted_at IS NULL",
        [global],
        |row| row.get(0),
    )
    .optional()
}

pub fn pend(
    tx: &Connection,
    local: i64,
    field: &str,
    target: &str,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO replica_pending_links (kind, local_id, field, target_global_id, detail)
         VALUES ('memory', ?1, ?2, ?3, ?4)",
        params![local, field, target, detail],
    )?;
    Ok(())
}

/// A memory snapshot's links as local ids: the ones here now, with the
/// rest recorded as pending for row `local`.
struct Links {
    superseded_by: Option<i64>,
    overrides: Option<i64>,
    merged_from: Option<String>,
}

fn links(tx: &Connection, local: i64, snapshot: &Map<String, Value>) -> rusqlite::Result<Links> {
    tx.execute(
        "DELETE FROM replica_pending_links WHERE kind = 'memory' AND local_id = ?1",
        [local],
    )?;
    let single = |column: &str| -> rusqlite::Result<Option<i64>> {
        let Some(target) = snapshot.get(column).and_then(Value::as_str) else {
            return Ok(None);
        };
        let found = local_memory(tx, target)?;
        if found.is_none() {
            pend(tx, local, column, target, None)?;
        }
        Ok(found)
    };
    let superseded_by = single(LINK_COLUMNS[0])?;
    let overrides = single(LINK_COLUMNS[1])?;
    let merged_from = match snapshot.get("merged_from").and_then(Value::as_array) {
        None => None,
        Some(sources) => {
            let mut ids = Vec::new();
            for source in sources.iter().filter_map(Value::as_str) {
                match local_memory(tx, source)? {
                    Some(id) => ids.push(id),
                    None => pend(tx, local, "merged_from", source, None)?,
                }
            }
            ids.sort_unstable();
            ids.dedup();
            Some(serde_json::to_string(&ids).expect("ids serialize"))
        }
    };
    Ok(Links {
        superseded_by,
        overrides,
        merged_from,
    })
}

/// Whether a status keeps a memory live, as the store's unique key counts
/// it ([`crate::context_migrations::LIVE`]).
pub fn is_live(status: Option<&str>) -> bool {
    matches!(status, None | Some("active" | "permanent"))
}

/// The status column's value a memory snapshot is written with. A live
/// snapshot is written archived at first, so two live rows never hold one
/// fact even for a moment, and [`settle_fact`] then decides which stays.
pub fn written_status(table: &Table, snapshot: &Map<String, Value>) -> Option<Sql> {
    if table.kind != MEMORIES.kind {
        return None;
    }
    let status = snapshot.get("status").and_then(Value::as_str);
    is_live(status).then(|| Sql::Text("archived".into()))
}

/// After a memory snapshot was written: its own status and successor, as
/// the snapshot gave them, are kept aside while it is written archived
/// ([`written_status`]), for [`settle_fact`] to put back or keep aside.
pub fn keep_own_state(
    tx: &Connection,
    local: i64,
    snapshot: &Map<String, Value>,
) -> rusqlite::Result<()> {
    let status = snapshot.get("status").and_then(Value::as_str);
    if is_live(status) {
        tx.execute(
            "INSERT INTO replica_derived (local_id, survivor, status, superseded_by)
             SELECT id, NULL, ?2, superseded_by_memory_id FROM memories WHERE id = ?1
             ON CONFLICT (local_id) DO UPDATE SET
                 survivor = NULL, status = excluded.status, superseded_by = excluded.superseded_by",
            params![local, status],
        )?;
    } else {
        tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [local])?;
    }
    Ok(())
}

pub fn set_links(
    tx: &Connection,
    local: i64,
    snapshot: &Map<String, Value>,
) -> rusqlite::Result<()> {
    let links = links(tx, local, snapshot)?;
    tx.execute(
        "UPDATE memories SET superseded_by_memory_id = ?2, overrides_memory_id = ?3, merged_from = ?4
          WHERE id = ?1",
        params![local, links.superseded_by, links.overrides, links.merged_from],
    )?;
    Ok(())
}

/// A memory snapshot's child rows: its file mappings and the memories it
/// replaced replace this computer's; its conflicts are added.
pub fn children(
    tx: &Connection,
    local: i64,
    snapshot: &Map<String, Value>,
) -> rusqlite::Result<()> {
    if let Some(files) = snapshot.get("files").and_then(Value::as_array) {
        tx.execute(
            "DELETE FROM memory_verifications WHERE memory_id = ?1",
            [local],
        )?;
        for file in files {
            tx.execute(
                "INSERT OR REPLACE INTO memory_verifications
                     (memory_id, file_path, verified_at, mapped_at, mapping_origin)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    local,
                    file["file_path"].as_str().unwrap_or_default(),
                    file["verified_at"].as_i64().unwrap_or(0),
                    file["mapped_at"].as_i64().unwrap_or(0),
                    file["mapping_origin"].as_str().unwrap_or("mapper"),
                ],
            )?;
        }
    }
    if let Some(sources) = snapshot.get("supersedes").and_then(Value::as_array) {
        tx.execute(
            "DELETE FROM memory_successor_links WHERE successor_id = ?1",
            [local],
        )?;
        for link in sources {
            let (Some(source), key) = (link["source"].as_str(), link["decision_key"].as_str())
            else {
                continue;
            };
            let key = key.unwrap_or_default();
            match local_memory(tx, source)? {
                Some(source) => successor(tx, source, local, key)?,
                None => pend(tx, local, "supersedes", source, Some(key))?,
            }
        }
    }
    if let Some(conflicts) = snapshot.get("conflicts").and_then(Value::as_array) {
        for link in conflicts {
            let (Some(other), key) = (link["other"].as_str(), link["decision_key"].as_str()) else {
                continue;
            };
            let key = key.unwrap_or_default();
            match local_memory(tx, other)? {
                Some(other) => conflict(tx, local, other, key)?,
                None => pend(tx, local, "conflicts", other, Some(key))?,
            }
        }
    }
    Ok(())
}

pub fn successor(tx: &Connection, source: i64, successor: i64, key: &str) -> rusqlite::Result<()> {
    if source != successor {
        tx.execute(
            "INSERT OR IGNORE INTO memory_successor_links (source_id, successor_id, decision_key)
             VALUES (?1, ?2, ?3)",
            params![source, successor, key],
        )?;
    }
    Ok(())
}

pub fn conflict(tx: &Connection, one: i64, other: i64, key: &str) -> rusqlite::Result<()> {
    if one != other {
        tx.execute(
            "INSERT OR IGNORE INTO memory_conflict_links (left_id, right_id, decision_key)
             VALUES (?1, ?2, ?3)",
            params![one.min(other), one.max(other), key],
        )?;
    }
    Ok(())
}

/// Materialize a waiting link once both ends exist on this computer.
pub fn write_pending_link(
    tx: &Connection,
    local: i64,
    target: i64,
    field: &str,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    let key = detail.unwrap_or_default();
    match field {
        "superseded_by_memory_id" => {
            let aside = tx.execute(
                "UPDATE replica_derived SET superseded_by = ?2 WHERE local_id = ?1",
                params![local, target],
            )?;
            if aside == 0 {
                tx.execute(
                    "UPDATE memories SET superseded_by_memory_id = ?2 WHERE id = ?1",
                    params![local, target],
                )?;
            }
        }
        "overrides_memory_id" => {
            tx.execute(
                "UPDATE memories SET overrides_memory_id = ?2 WHERE id = ?1",
                params![local, target],
            )?;
        }
        "merged_from" => {
            let merged: Option<String> = tx.query_row(
                "SELECT merged_from FROM memories WHERE id = ?1",
                [local],
                |row| row.get(0),
            )?;
            let mut ids: Vec<i64> = merged
                .as_deref()
                .and_then(|text| serde_json::from_str::<Vec<Value>>(text).ok())
                .unwrap_or_default()
                .iter()
                .filter_map(Value::as_i64)
                .collect();
            ids.push(target);
            ids.sort_unstable();
            ids.dedup();
            tx.execute(
                "UPDATE memories SET merged_from = ?2 WHERE id = ?1",
                params![local, serde_json::to_string(&ids).expect("ids serialize")],
            )?;
        }
        "supersedes" => successor(tx, target, local, key)?,
        "conflicts" => conflict(tx, local, target, key)?,
        _ => {}
    }
    Ok(())
}
