use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{params, Connection, OptionalExtension};

use crate::context_migrations::LIVE;
use crate::legacy_projects::memories::{merged_ids, ImportMemoryTable};

use super::{plan, Progress, Result};

pub(super) type Numbers = BTreeMap<i64, i64>;

pub(super) fn restore(
    conn: &mut Connection,
    key: &str,
    plan: &plan::Plan,
    progress: &Progress<'_>,
) -> Result<Numbers> {
    let key = format!("{key}:memories");
    if let Some(numbers) = plan::read(conn, &key)? {
        return Ok(numbers);
    }
    let mut numbers = Numbers::new();
    let mut copied = Numbers::new();
    let tx = conn.transaction()?;
    if !plan.memories.is_empty() {
        tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
        let writer = ImportMemoryTable::load(&tx)?;
        for (index, &old) in plan.memories.iter().enumerate() {
            if let Some(local) = existing(&tx, old)? {
                numbers.insert(old, local);
            } else if !deleted_in_backup(&tx, old)? {
                let local = writer.restore(&tx, old)?;
                numbers.insert(old, local);
                copied.insert(old, local);
            }
            progress.worked(
                index as u64 + 1,
                Some(plan.memories.len() as u64),
                cortexkit_restore::What::MEMORIES,
            );
        }
        links(&tx, &numbers, &copied)?;
        for (&old, &local) in &numbers {
            super::context::origins(&tx, "memories", old, local)?;
        }
        for (&old, &local) in &copied {
            super::sharing::memory(&tx, old, local, plan.now)?;
        }
        tx.execute("DELETE FROM replica_applying", [])?;
    }
    plan::write(&tx, &key, &numbers)?;
    tx.commit()?;
    Ok(numbers)
}

fn existing(conn: &Connection, old: i64) -> rusqlite::Result<Option<i64>> {
    let shared = conn
        .prepare_cached(
            "SELECT m.id FROM main.memories m JOIN import_source.memories s USING (global_id)
         WHERE s.id = ?1",
        )?
        .query_row([old], |row| row.get(0))
        .optional()?;
    if shared.is_some() {
        return Ok(shared);
    }
    conn.prepare_cached(&format!(
        "SELECT m.id FROM main.memories m JOIN import_source.memories s
           ON (m.level, m.owner_id, m.category) = (s.level, s.owner_id, s.category)
         WHERE s.id = ?1 AND (m.content = s.content
            OR (m.normalized_hash = s.normalized_hash AND m.id IN (
                SELECT id FROM main.memories WHERE {LIVE})))
         ORDER BY m.content <> s.content, m.id LIMIT 1",
    ))?
    .query_row([old], |row| row.get(0))
    .optional()
}

fn deleted_in_backup(conn: &Connection, old: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM main.replica_ids r
             JOIN import_source.memories s USING (global_id)
             WHERE s.id = ?1 AND r.deleted_at IS NOT NULL)",
    )?
    .query_row([old], |row| row.get(0))
}

fn links(conn: &Connection, numbers: &Numbers, copied: &Numbers) -> Result<()> {
    let mut source = conn.prepare_cached(
        "SELECT superseded_by_memory_id, overrides_memory_id, overrides_revision, merged_from
         FROM import_source.memories WHERE id = ?1",
    )?;
    let mut update = conn.prepare_cached(
        "UPDATE memories SET superseded_by_memory_id = ?1, overrides_memory_id = ?2,
          overrides_revision = ?3, merged_from = ?4 WHERE id = ?5",
    )?;
    for (&old, &local) in copied {
        let (superseded, overrides, revision, merged): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
        ) = source.query_row([old], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let target = |old: Option<i64>| {
            old.and_then(|id| numbers.get(&id).copied())
                .filter(|id| *id != local)
        };
        let superseded = target(superseded);
        let overrides = target(overrides);
        let merged = merged_ids(merged.as_deref())
            .into_iter()
            .filter_map(|id| target(Some(id)))
            .collect::<BTreeSet<_>>();
        let merged = (!merged.is_empty())
            .then(|| serde_json::to_string(&merged))
            .transpose()?;
        if superseded.is_some() || overrides.is_some() || merged.is_some() {
            update.execute(params![
                superseded,
                overrides,
                overrides.and(revision),
                merged,
                local
            ])?;
        }
    }
    let ids = serde_json::to_string(numbers)?;
    let fresh = serde_json::to_string(copied)?;
    for (table, left, right, order) in [
        (
            "memory_successor_links",
            "source_id",
            "successor_id",
            "l.value, r.value",
        ),
        (
            "memory_conflict_links",
            "left_id",
            "right_id",
            "min(l.value, r.value), max(l.value, r.value)",
        ),
    ] {
        conn.execute(&format!(
            "WITH ids AS MATERIALIZED (SELECT CAST(key AS INTEGER) AS old, value FROM json_each(?1)),
                  fresh AS MATERIALIZED (SELECT CAST(key AS INTEGER) AS old FROM json_each(?2))
             INSERT INTO main.{table} ({left}, {right}, decision_key)
             SELECT {order}, link.decision_key FROM import_source.{table} link
             JOIN ids l ON l.old = link.{left} JOIN ids r ON r.old = link.{right}
             WHERE l.value <> r.value
               AND (l.old IN (SELECT old FROM fresh) OR r.old IN (SELECT old FROM fresh))
             ON CONFLICT({left}, {right}) DO NOTHING",
        ), params![ids, fresh])?;
    }
    Ok(())
}
