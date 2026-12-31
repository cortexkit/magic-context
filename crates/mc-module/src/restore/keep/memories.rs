use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{params, Connection, OptionalExtension};

use crate::context_migrations::LIVE;
use crate::legacy_projects::memories::{merged_ids, ImportMemoryTable};

use super::records::{self, NumbersReceipt};
use super::{plan, Progress, Result};

#[cfg(test)]
#[path = "memory_lookup_tests.rs"]
mod lookup_tests;

pub(super) type Numbers = BTreeMap<i64, i64>;

pub(super) fn restore(
    conn: &mut Connection,
    undo: Option<&Connection>,
    key: &str,
    plan: &plan::Plan,
    progress: &Progress<'_>,
) -> Result<NumbersReceipt> {
    let key = format!("{key}:memories");
    if let Some(numbers) = plan::read(conn, &key)? {
        return Ok(numbers);
    }
    let mut numbers = NumbersReceipt::default();
    let mut copied = Numbers::new();
    let mut tx = conn.transaction()?;
    // Older versions could plan to copy observations already claimed by a
    // removal. Check the claims when copying, even after resuming a plan.
    let observations = if plan.observations.is_empty() {
        Vec::new()
    } else {
        let claimed = super::deleted::claimed_observations(&tx)?;
        plan.observations
            .iter()
            .copied()
            .filter(|id| !claimed.contains(id))
            .collect()
    };
    if !plan.memories.is_empty() {
        tx.execute("INSERT INTO replica_applying (applying) VALUES (1)", [])?;
        let writer = ImportMemoryTable::load(&tx)?;
        let mut lookup = Lookup::load(&tx)?;
        for (index, &old) in plan.memories.iter().enumerate() {
            let row = tx.savepoint()?;
            let result = (|| -> Result<Option<(i64, bool)>> {
                if let Some(local) = lookup.existing(&row, old)? {
                    super::context::origins(&row, "memories", old, local)?;
                    return Ok(Some((local, false)));
                }
                if super::sharing::deleted(&row, "memories", old)? {
                    return Ok(None);
                }
                records::validate_row(&row, "memories", old)?;
                let local = writer.restore(&row, old)?;
                children(&row, old, local)?;
                super::context::origins(&row, "memories", old, local)?;
                super::sharing::memory(&row, old, local, plan.now)?;
                Ok(Some((local, true)))
            })();
            match result {
                Ok(result) => {
                    row.commit()?;
                    if let Some((local, fresh)) = result {
                        numbers.map.insert(old, local);
                        if fresh {
                            lookup.add(&tx, local)?;
                            copied.insert(old, local);
                        }
                    }
                }
                Err(error) if records::bad_record(error.as_ref()) => {
                    row.finish()?;
                    records::skipped("memory", old, &error);
                    numbers.skipped += 1;
                }
                Err(error) => return Err(error),
            }
            progress.worked(
                index as u64 + 1,
                Some(plan.memories.len() as u64),
                cortexkit_restore::What::MEMORIES,
            );
        }
        let decisions = super::history::carry(&tx, &key, &copied)?;
        links(&tx, &numbers.map, &copied, &decisions)?;
        tx.execute("DELETE FROM replica_applying", [])?;
        super::sharing::finish_rows(
            &tx,
            undo,
            &crate::context_migrations::replica_schema::MEMORIES,
            copied.values().copied(),
            plan.now,
        )?;
    }
    numbers.skipped += super::context::project_rows(
        &mut tx,
        "memory_observations",
        &observations,
        "d.global_id = s.global_id OR (d.global_id IS NULL AND s.global_id IS NULL AND
         d.id = s.id AND d.created_at = s.created_at AND d.session_id = s.session_id AND d.content = s.content)",
        &super::sharing::ProjectCopy { undo, now: plan.now, progress },
    )?.skipped;
    if let Some(undo) = undo {
        super::sharing::pending_removals(&tx, undo)?;
    }
    plan::write(&tx, &key, &numbers)?;
    tx.commit()?;
    Ok(numbers)
}

fn same_identity(
    conn: &Connection,
    old: i64,
    backup_max: Option<i64>,
) -> rusqlite::Result<Option<i64>> {
    let matched = conn
        .prepare_cached(
            "SELECT m.level, m.owner_id, m.category, m.content, m.id
           FROM main.memories m JOIN import_source.memories s
          ON m.global_id = s.global_id OR (m.global_id IS NULL AND s.global_id IS NULL
             AND m.id = s.id AND m.id <= ?2 AND (m.level, m.owner_id) = (s.level, s.owner_id)
             AND (m.level = 'project' OR m.source_project_id IS s.source_project_id)
             AND m.created_at = s.created_at)
         WHERE s.id = ?1",
        )?
        .query_row(params![old, backup_max], lookup_entry);
    Ok(records::lookup(matched).transpose()?.map(|(_, id)| id))
}

type TextKey = [String; 4];
const TEXT_KEY: &str = "level, owner_id, category, content";

fn text_key(row: &rusqlite::Row<'_>) -> rusqlite::Result<TextKey> {
    Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?])
}

fn lookup_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<(TextKey, i64)> {
    Ok((text_key(row)?, row.get(4)?))
}

struct Lookup {
    backup_max: Option<i64>,
    exact: HashMap<TextKey, i64>,
}

impl Lookup {
    fn load(conn: &Connection) -> rusqlite::Result<Self> {
        // A newly allocated id can be another source memory's id. Only ids
        // already in the backup can identify a memory by its creation time.
        let backup_max = conn.query_row("SELECT max(id) FROM memories", [], |row| row.get(0))?;
        let mut exact = HashMap::new();
        let mut statement = conn.prepare(&format!(
            "SELECT {TEXT_KEY}, id FROM main.memories WHERE {LIVE} ORDER BY id"
        ))?;
        for entry in statement
            .query_map([], lookup_entry)?
            .filter_map(records::lookup)
        {
            let (key, id) = entry?;
            exact.entry(key).or_insert(id);
        }
        Ok(Self { backup_max, exact })
    }

    fn add(&mut self, conn: &Connection, id: i64) -> rusqlite::Result<()> {
        let key = conn
            .prepare_cached(&format!(
                "SELECT {TEXT_KEY} FROM main.memories WHERE id = ?1 AND {LIVE}"
            ))?
            .query_row([id], text_key)
            .optional()?;
        if let Some(key) = key {
            self.exact.entry(key).or_insert(id);
        }
        Ok(())
    }

    fn existing(&self, conn: &Connection, old: i64) -> rusqlite::Result<Option<i64>> {
        if let Some(id) = same_identity(conn, old, self.backup_max)? {
            return Ok(Some(id));
        }
        let key = conn
            .prepare_cached(&format!(
                "SELECT {TEXT_KEY} FROM import_source.memories WHERE id = ?1"
            ))?
            .query_row([old], text_key)?;
        if let Some(&id) = self.exact.get(&key) {
            return Ok(Some(id));
        }
        same_live_hash(conn, old)
    }
}

fn same_live_hash(conn: &Connection, old: i64) -> rusqlite::Result<Option<i64>> {
    let matched = conn.prepare_cached(&format!(
        "SELECT {TEXT_KEY}, id FROM main.memories WHERE {LIVE}
           AND (level, owner_id, category, normalized_hash) =
               (SELECT level, owner_id, category, normalized_hash FROM import_source.memories WHERE id = ?1)",
    ))?
    .query_row([old], lookup_entry);
    Ok(records::lookup(matched).transpose()?.map(|(_, id)| id))
}

pub(super) const CHILDREN: &[&str] = &[
    "memory_history",
    "memory_clause_evidence",
    "memory_verifications",
];

fn children(conn: &Connection, old: i64, here: i64) -> Result<()> {
    for table in CHILDREN {
        records::validate_scope(conn, "import_source", table, "memory_id = ?1", [old])?;
        let columns = conn.prepare_cached(
            "SELECT name FROM pragma_table_info(?1) WHERE name NOT IN ('id', 'memory_id') ORDER BY cid",
        )?.query_map([table], |row| row.get::<_, String>(0))?
            .map(|column| column.map(|name| crate::agent_data::snapshot::quoted(&name)))
            .collect::<rusqlite::Result<Vec<_>>>()?.join(", ");
        conn.prepare_cached(&format!(
            "INSERT INTO main.{table} (memory_id, {columns})
               SELECT ?2, {columns} FROM import_source.{table} WHERE memory_id = ?1",
        ))?
        .execute(params![old, here])?;
    }
    Ok(())
}

fn links(
    conn: &Connection,
    numbers: &Numbers,
    copied: &Numbers,
    decisions: &BTreeMap<String, String>,
) -> Result<()> {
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
    let decisions = serde_json::to_string(decisions)?;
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
                  fresh AS MATERIALIZED (SELECT CAST(key AS INTEGER) AS old FROM json_each(?2)),
                  keys AS MATERIALIZED (SELECT key, value FROM json_each(?3))
             INSERT INTO main.{table} ({left}, {right}, decision_key)
              SELECT {order}, COALESCE(keys.value, link.decision_key) FROM import_source.{table} link
             JOIN ids l ON l.old = link.{left} JOIN ids r ON r.old = link.{right}
              LEFT JOIN keys ON keys.key = link.decision_key
             WHERE l.value <> r.value
               AND (l.old IN (SELECT old FROM fresh) OR r.old IN (SELECT old FROM fresh))
             ON CONFLICT({left}, {right}) DO NOTHING",
        ), params![ids, fresh, decisions])?;
    }
    Ok(())
}
