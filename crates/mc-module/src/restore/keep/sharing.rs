use rusqlite::{params, Connection, Transaction};

use super::{Boundary, Progress, Result};
use crate::{context_db::ContextDb, restore::startup::Stopped};
use mc_db::shared_store::change_over::{self, OldStream, Stage};

pub(super) fn prepare_backup(
    db: &ContextDb,
    kept: Option<&Connection>,
    check_stop: &impl Fn() -> std::result::Result<(), Stopped>,
    reached: &impl Fn(Boundary),
) -> Result<()> {
    let stage = db.with_connection(|conn| change_over::stage(conn))?;
    match stage {
        Stage::Done(_) => return Ok(()),
        Stage::Legacy => {
            if !kept.map(change_over::started).transpose()?.unwrap_or(false) {
                return Ok(());
            }
            let last_seq = db.with_connection(|conn| {
                conn.query_row(
                    "SELECT stream_seq FROM replica_state WHERE id = 1",
                    [],
                    |row| crate::store::read_unsigned(row, 0),
                )
            })?;
            crate::replica::format_floor::raise(&db.path)?;
            reached(Boundary::Sharing);
            check_stop()?;
            // Nothing reads the old stream first: an edit that waited in the
            // backup can be older than what was settled or built on it since.
            change_over::begin_from(
                db,
                OldStream {
                    last_seq,
                    gap: true,
                },
                i64::MAX,
            )?;
            reached(Boundary::Sharing);
        }
        Stage::Converting => change_over::stamp_none(db)?,
    }
    loop {
        check_stop()?;
        let progress = change_over::convert(db, 200)?;
        reached(Boundary::Sharing);
        if progress.finished {
            check_stop()?;
            if change_over::finish(db)?.is_some() {
                reached(Boundary::Sharing);
                check_stop()?;
                return Ok(());
            }
            reached(Boundary::Sharing);
        }
        // The placed backup is not serving other writers yet.
    }
}

pub(super) fn finish_rows(
    tx: &Transaction<'_>,
    undo: Option<&Connection>,
    table: &'static mc_db::context_migrations::replica_schema::Table,
    locals: impl Iterator<Item = i64>,
    now: i64,
) -> rusqlite::Result<()> {
    if !matches!(change_over::stage(tx)?, Stage::Done(_)) {
        return Ok(());
    }
    let Some(undo) = undo else { return Ok(()) };
    let mut identities = Vec::new();
    for local in locals {
        let id = tx
            .prepare_cached(&format!(
                "SELECT global_id FROM {} WHERE id = ?1",
                table.name
            ))?
            .query_row([local], |row| row.get::<_, Option<String>>(0))?;
        if let Some(id) = id {
            identities.push((id, local));
        } else {
            mc_db::shared_store::restore::note_insert(tx, table, local, now)?;
        }
    }
    if !identities.is_empty() {
        let next = next_old_sequence(undo);
        let has_versions = mc_db::shared_store::restore::has_versions(undo)?;
        for (id, local) in identities {
            mc_db::shared_store::restore::carry(tx, undo, &id, Some(local), next, has_versions)?;
        }
    }
    Ok(())
}

pub(super) struct ProjectCopy<'a> {
    pub(super) undo: Option<&'a Connection>,
    pub(super) now: i64,
    pub(super) progress: &'a Progress<'a>,
}

fn next_old_sequence(undo: &Connection) -> u64 {
    use rusqlite::OptionalExtension;
    let converted = change_over::started(undo).ok() == Some(true);
    let read = if converted {
        "SELECT last_seq FROM shared_change_over WHERE singleton = 1"
    } else {
        "SELECT stream_seq FROM replica_state WHERE id = 1"
    };
    undo.query_row(read, [], |r| r.get::<_, u32>(0))
        .optional()
        .map(|seq| u64::from(seq.unwrap_or(0)) + 1)
        .unwrap_or(0)
}

pub(super) fn pending_removals(tx: &Transaction<'_>, undo: &Connection) -> rusqlite::Result<()> {
    if !matches!(change_over::stage(tx)?, Stage::Done(_))
        || !mc_db::shared_store::restore::has_versions(undo)?
    {
        return Ok(());
    }
    let ids = tx.prepare_cached("SELECT r.global_id, r.kind, r.deleted_at
        FROM import_source.replica_ids r
        WHERE NOT EXISTS (SELECT 1 FROM main.replica_ids WHERE global_id = r.global_id)
          AND NOT EXISTS (SELECT 1 FROM import_source.memories WHERE global_id = r.global_id)
          AND NOT EXISTS (SELECT 1 FROM import_source.primers WHERE global_id = r.global_id)
          AND NOT EXISTS (SELECT 1 FROM import_source.memory_observations WHERE global_id = r.global_id)
          AND (EXISTS (SELECT 1 FROM import_source.shared_changes WHERE global_id = r.global_id AND change = 'delete')
               OR (r.deleted_at IS NOT NULL AND EXISTS (SELECT 1 FROM import_source.shared_rows WHERE id = r.global_id)))")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = next_old_sequence(undo);
    for (id, kind, deleted) in ids {
        tx.prepare_cached(
            "INSERT INTO main.replica_ids(global_id, kind, deleted_at) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![id, kind, deleted])?;
        mc_db::shared_store::restore::carry(tx, undo, &id, None, next, true)?;
    }
    Ok(())
}

pub(super) fn memory(conn: &Connection, old: i64, here: i64, now: i64) -> rusqlite::Result<()> {
    carry(
        conn,
        "memories",
        "memory",
        old,
        here,
        now,
        "COALESCE(source_type, 'ck-mc')",
    )
}

pub(super) fn observation(
    conn: &Connection,
    old: i64,
    here: i64,
    now: i64,
) -> rusqlite::Result<()> {
    carry(
        conn,
        "memory_observations",
        "observation",
        old,
        here,
        now,
        "'ck-mc'",
    )
}

fn carry(
    conn: &Connection,
    table: &str,
    kind: &str,
    old: i64,
    here: i64,
    now: i64,
    actor: &str,
) -> rusqlite::Result<()> {
    if matches!(change_over::stage(conn)?, Stage::Done(_)) {
        // Keep only the identity. finish_rows reads the old evidence in the
        // undo store without ever putting it in the converted backup.
        conn.prepare_cached(&format!(
            "INSERT INTO main.replica_ids(kind, global_id, local_id)
            SELECT ?2, global_id, id FROM main.{table} WHERE id = ?1 AND global_id IS NOT NULL"
        ))?
        .execute(params![here, kind])?;
        return Ok(());
    }
    conn.prepare_cached(&format!(
        "INSERT INTO main.replica_ids (kind, global_id, local_id, revision, seq, level, owner, subject)
         SELECT ?2, m.global_id, m.id, r.revision, r.seq, r.level, r.owner, r.subject
         FROM main.{table} m LEFT JOIN import_source.replica_ids r USING (global_id)
         WHERE m.id = ?1 AND m.global_id IS NOT NULL
         ON CONFLICT(global_id) DO UPDATE SET local_id = excluded.local_id",
    ))?.execute(params![here, kind])?;
    conn.prepare_cached(&format!(
        "INSERT INTO main.replica_outbox (
            kind, local_id, revision, base_revision, change, created_at, state,
            global_id, level, owner, actor, epoch, sender, frozen)
         SELECT o.kind, m.id, o.revision, o.base_revision, o.change, o.created_at, o.state,
                o.global_id, o.level, o.owner, o.actor, o.epoch, o.sender, o.frozen
           FROM import_source.replica_outbox o JOIN main.{table} m ON m.id = ?2
          WHERE o.kind = ?3 AND o.local_id = ?1 AND m.global_id IS NOT NULL
            AND o.state IN ('pending', 'sending', 'too_large', 'unaddressable') AND o.change <> 'delete'
          ORDER BY o.id",
    ))?.execute(params![old, here, kind])?;
    conn.prepare_cached(&format!(
        "INSERT INTO main.replica_outbox (kind, local_id, revision, base_revision, change, created_at, actor)
         SELECT ?3, id, revision, 0, 'create', ?2, {actor}
         FROM main.{table} WHERE id = ?1 AND global_id IS NULL
            AND EXISTS (SELECT 1 FROM main.replica_state WHERE joined_at IS NOT NULL)",
    ))?.execute(params![here, now, kind])?;
    Ok(())
}

pub(super) fn deleted(conn: &Connection, table: &str, old: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM main.replica_ids r
             JOIN import_source.{table} s USING (global_id)
              WHERE s.id = ?1 AND (r.deleted_at IS NOT NULL OR (r.local_id IS NULL AND
                  EXISTS (SELECT 1 FROM main.shared_rows WHERE id = r.global_id))))
          OR EXISTS (SELECT 1 FROM main.shared_rows r JOIN import_source.{table} s
              ON s.global_id = r.id WHERE s.id = ?1)",
    ))?
    .query_row([old], |row| row.get(0))
}

pub(super) fn primer(conn: &Connection, old: i64, here: i64, now: i64) -> rusqlite::Result<()> {
    carry(conn, "primers", "primer", old, here, now, "'ck-mc'")
}
