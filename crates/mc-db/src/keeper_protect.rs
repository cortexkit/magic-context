//! Keeper protection is separate from the policy used by verify and curate.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

macro_rules! replica_edit_key {
    ($id:literal) => {
        concat!("'replica-person-edit:' || ", $id)
    };
}
pub(crate) use replica_edit_key;

/// A memory's journal-only replica edit key, as SQL over `memories m`.
pub const REPLICA_EDIT_KEY_SQL: &str = replica_edit_key!("m.id");

macro_rules! person_edit {
    () => {
        concat!("(EXISTS(SELECT 1 FROM memory_history h JOIN memory_journal j ON j.decision_key = h.decision_key
               WHERE h.memory_id = m.id AND j.operation LIKE 'person\\_%' ESCAPE '\\'
                  AND j.operation NOT IN ('person_undo', 'person_undo_run'))
          OR EXISTS(SELECT 1 FROM memory_journal j WHERE j.decision_key = ",
          $crate::keeper_protect::replica_edit_key!("m.id"),
          " AND j.operation = 'replica_person_edit'))")
    };
}
pub(crate) use person_edit;

/// Whether history or replica provenance records a person's edit, as SQL over `memories m`.
pub const PERSON_EDIT: &str = person_edit!();

/// Whether the keeper must leave a memory alone, as SQL over `memories m`.
/// Undoing an automated write is not itself a person edit. An earlier person
/// edit or an original person source still protects the memory.
pub const PROTECTED: &str = concat!(
    "(COALESCE(m.safety_critical, 0) = 1 OR m.status = 'permanent'
    OR m.authority = 'policy' OR m.source_type = 'person' OR ",
    person_edit!(),
    ")"
);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplicaEdit<'a> {
    memory_id: i64,
    global_id: &'a str,
    revision: i64,
    box_id: &'a str,
}

/// Keep edit provenance without adding a content history row when another replica's version wins.
pub fn record_replica_edit(
    conn: &Connection,
    id: i64,
    global_id: &str,
    revision: i64,
    box_id: &str,
) -> rusqlite::Result<bool> {
    let receipt = ReplicaEdit {
        memory_id: id,
        global_id,
        revision,
        box_id,
    };
    insert_replica_edit(conn, &receipt, crate::memory_writes::now_ms())
}

fn insert_replica_edit(
    conn: &Connection,
    receipt: &ReplicaEdit<'_>,
    at: i64,
) -> rusqlite::Result<bool> {
    let json =
        serde_json::to_string(receipt).expect("a replica edit contains only strings and integers");
    Ok(conn.prepare_cached(&format!(
        "INSERT INTO memory_journal (project_path, decision_key, operation, receipt_json, applied_at)
         SELECT m.owner_id, {REPLICA_EDIT_KEY_SQL}, 'replica_person_edit', ?3, ?4 FROM memories m
          WHERE m.id = ?1 AND m.global_id = ?2 AND NOT {PERSON_EDIT}
         ON CONFLICT(decision_key) DO NOTHING",
    ))?.execute(params![receipt.memory_id, receipt.global_id, json, at])? != 0)
}

/// Carry the journal-only provenance of a copied memory, using its new number.
pub fn carry_replica_edit(conn: &Connection, old: i64, here: i64) -> rusqlite::Result<()> {
    let source: Option<(String, i64)> = conn
        .prepare_cached(concat!(
            "SELECT receipt_json, applied_at FROM import_source.memory_journal
          WHERE operation = 'replica_person_edit' AND decision_key = ",
            replica_edit_key!("?1"),
        ))?
        .query_row([old], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((json, at)) = source {
        if let Ok(mut receipt) = serde_json::from_str::<ReplicaEdit<'_>>(&json) {
            if receipt.memory_id == old {
                receipt.memory_id = here;
                insert_replica_edit(conn, &receipt, at)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn forget_replica_edit(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.prepare_cached(concat!(
        "DELETE FROM memory_journal WHERE operation = 'replica_person_edit' AND decision_key = ",
        replica_edit_key!("?1"),
    ))?
    .execute([id])?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[path = "keeper_protect_tests.rs"]
pub mod tests;
