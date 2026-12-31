//! Move immutable versions and unsettled work out of the attached undo store.

use mc_share::store::Row;
use rusqlite::{params, Connection, Transaction};

use crate::{
    context_migrations::replica_schema::Table,
    replica_projection::{local_memory, pend, write_pending_link},
};

use super::{change_over, display, records, TableProjection, WinnerHook};

pub fn has_versions(undo: &Connection) -> rusqlite::Result<bool> {
    undo.prepare_cached(
        "SELECT count(*) = 2 FROM sqlite_schema
          WHERE type = 'table' AND name IN ('shared_rows', 'shared_changes')",
    )?
    .query_row([], |row| row.get(0))
}

/// Copy a version without the undo store's mailbox or file credit.
/// If the undo store had a later pending edit, keep the already-copied visible
/// row. The sharing task will build its next version above the restored rank
/// from the original note and the visible body.
pub fn carry(
    tx: &Transaction<'_>,
    undo: &Connection,
    id: &str,
    local: Option<i64>,
    next_seq: u64,
    has_versions: bool,
) -> rusqlite::Result<()> {
    if let Some(local) = local {
        carry_waiting_links(tx, id, local)?;
    }
    if !has_versions {
        return change_over::convert_kept(tx, undo, id, next_seq);
    }
    let source = records::load_row(
        tx,
        "SELECT shared_rank, shared_body, NULL, NULL, private_rank, private_body, changed
        FROM import_source.shared_rows WHERE id = ?1",
        id,
    )?;
    let notes = tx.prepare_cached(
        "INSERT INTO main.shared_changes(global_id, row_kind, local_id, revision, change, actor,
                   run_id, lease_created, lease_number, noted_at)
         SELECT global_id, row_kind, COALESCE(?2, local_id), revision, change, actor,
                run_id, lease_created, lease_number, noted_at
            FROM import_source.shared_changes WHERE global_id = ?1 ORDER BY sequence",
    )?.execute(params![id, local])?;
    if source.winner().is_none() {
        return change_over::convert_kept(tx, undo, id, next_seq);
    }

    let before = Row::default();
    let mut row = Row::default();
    if let Some(version) = source.shared {
        row.merge(version, None);
    }
    if let Some(version) = source.private {
        row.local(version, false);
    }
    let (_, initial) = records::state_and_change(tx)?;
    let change = records::write_row(tx, id, &before, &mut row, initial)?;
    if change != initial {
        records::save_change(tx, change)?;
    }
    tx.prepare_cached(
        "UPDATE main.shared_rows SET (oversize_rank, received_rank) =
        (SELECT oversize_rank, received_rank FROM import_source.shared_rows WHERE id = ?1)
        WHERE id = ?1",
    )?
    .execute([id])?;

    if notes == 0 && local.is_some() {
        // The undo store already decided which scoped removals hide this
        // computer's copy. Restore only projects the winning body of a row
        // that remained visible there.
        let hook = TableProjection::new(String::new());
        if let Some(version) = row
            .winner()
            .filter(|v| matches!(v.content(), mc_share::Content::Body { .. }))
        {
            hook.begin(tx)?;
            display::project(tx, &hook, Some(env!("CARGO_PKG_VERSION")), None, version)?;
            hook.finish(tx)?;
        }
    }
    Ok(())
}

/// The memory's next version is built from the tables. If they lacked the
/// links whose target isn't here yet, it would remove them on every computer.
fn carry_waiting_links(tx: &Transaction<'_>, id: &str, local: i64) -> rusqlite::Result<()> {
    let links = tx
        .prepare_cached(
            "SELECT p.field, p.target_global_id, p.detail
               FROM import_source.replica_pending_links p
               JOIN import_source.memories m ON m.id = p.local_id
              WHERE p.kind = 'memory' AND m.global_id = ?1",
        )?
        .query_map([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if links.is_empty() {
        return Ok(());
    }
    // The backup can hold a target that was missing before the restore.
    tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])?;
    for (field, target, detail) in links {
        match local_memory(tx, &target)? {
            Some(target) => write_pending_link(tx, local, target, &field, detail.as_deref())?,
            None => pend(tx, local, &field, &target, detail.as_deref())?,
        }
    }
    tx.execute("DELETE FROM replica_applying", [])?;
    Ok(())
}

pub fn note_insert(
    tx: &Transaction<'_>,
    table: &Table,
    local: i64,
    now: i64,
) -> rusqlite::Result<()> {
    let id: String = tx.prepare_cached(&format!(
        "UPDATE {} SET global_id = 'r.' || lower(hex(randomblob(16))) WHERE id = ?1 RETURNING global_id",
        table.name,
    ))?.query_row([local], |row| row.get(0))?;
    tx.prepare_cached("INSERT INTO replica_ids(kind, global_id, local_id) VALUES (?1, ?2, ?3)")?
        .execute(params![table.kind, id, local])?;
    let actor = if table.kind == "memory" {
        "CASE WHEN source_type = 'person' THEN 'person' END"
    } else {
        "NULL"
    };
    tx.prepare_cached(&format!("INSERT INTO shared_changes(global_id, row_kind, local_id, revision, change, actor, noted_at)
        SELECT global_id, ?2, id, revision, 'insert', {actor}, ?3 FROM {} WHERE id = ?1", table.name))?
        .execute(params![local, table.kind, now])?;
    Ok(())
}
