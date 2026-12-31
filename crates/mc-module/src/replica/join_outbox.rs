//! Old fleet addresses must not be sent to a different fleet, even when a
//! message was frozen before the project changed identity.

use std::collections::BTreeSet;

use rusqlite::{params, Connection, OptionalExtension};

use super::{publish, wire};
use crate::replica::{join_history::FinishedJoin, join_status::Kind};

#[derive(Default)]
pub(crate) struct OldProjects {
    ids: BTreeSet<String>,
    json: String,
    /// The joins the ids were found in, so a later check can add the joins
    /// this computer has recorded since.
    joins: Vec<FinishedJoin>,
}

impl OldProjects {
    pub(super) fn from_joins(joins: impl IntoIterator<Item = FinishedJoin>) -> Self {
        let joins: Vec<FinishedJoin> = joins.into_iter().collect();
        // The old ids are the ones the joins, composed in order, place
        // elsewhere: an id a later join brings back is not old. A history
        // with a malformed entry is never applied, so sharing waits anyway;
        // until then every id any entry gave up counts as old.
        let ids: BTreeSet<_> = match super::join_ids::changes(&joins) {
            Ok(changes) => changes
                .into_iter()
                .filter(|pair| pair.kind == Kind::Project)
                .map(|pair| pair.old_id)
                .collect(),
            Err(_) => joins
                .iter()
                .flat_map(|join| &join.id_changes)
                .filter(|pair| pair.kind == Kind::Project)
                .map(|pair| pair.old_id.clone())
                .collect(),
        };
        let json = serde_json::to_string(&ids).expect("ids serialize");
        Self { ids, json, joins }
    }

    /// These ids and the ones the joins recorded in the store now add.
    pub(super) fn with_recorded(&self, conn: &Connection) -> rusqlite::Result<Self> {
        let recorded = crate::legacy_projects::joins::recorded(conn)?;
        Ok(Self::from_joins(self.joins.iter().cloned().chain(recorded)))
    }

    pub(super) fn json(&self) -> Option<&str> {
        (!self.ids.is_empty()).then_some(&self.json)
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }
}

// The observation subject is `all`, but its frozen snapshot also carries
// project ownership, unlike the historical agent stamp on the same row.
const FIXED_PROJECT: &str = "CASE
    WHEN o.kind = 'memory' AND o.level = 'project' THEN o.owner
    WHEN o.kind = 'primer' THEN o.owner
    WHEN o.kind = 'observation' AND json_valid(o.frozen) THEN json_extract(o.frozen, '$.project_id')
END";

pub(crate) fn fixed_project() -> &'static str {
    FIXED_PROJECT
}

/// A move's capture runs first, preserving the revision ordering. Removing
/// the old snapshot inside the same transaction cannot lose the new change.
pub(crate) fn retire_replaced(
    tx: &Connection,
    kind: &str,
    local_id: i64,
    old: &str,
) -> rusqlite::Result<()> {
    tx.prepare_cached(&format!(
        "DELETE FROM replica_outbox AS o
          WHERE o.kind = ?1 AND o.local_id = ?2 AND {FIXED_PROJECT} = ?3 AND o.change <> 'delete'
            AND EXISTS (SELECT 1 FROM replica_outbox n WHERE n.kind = ?1 AND n.local_id = ?2
                          AND (n.change = 'delete' OR (n.frozen IS NULL AND n.state = 'pending')))"
    ))?
    .execute(params![kind, local_id, old])?;
    Ok(())
}

/// Finish addresses that can outlive their source row: sent bookkeeping,
/// tombstones, and old snapshots of rows already moved before this round.
pub(crate) struct Cleaned {
    pub table: &'static str,
    pub count: usize,
    pub restored: Vec<crate::app_read::Change>,
}

pub(crate) fn clean_step(
    tx: &Connection,
    old: &str,
    new: &str,
    limit: usize,
) -> rusqlite::Result<Option<Cleaned>> {
    // At begin, row edits start leaving version notes instead of outbox
    // entries. A join must then leave the old evidence alone for conversion.
    if mc_db::shared_store::change_over::started(tx)? {
        return Ok(None);
    }
    let ids: Vec<(String, String, Option<String>)> = tx.prepare_cached(
        "SELECT global_id, kind, level FROM replica_ids
          WHERE owner = ?1 AND subject IS NOT NULL AND (kind = 'primer' OR (kind = 'memory' AND level = 'project'))
          LIMIT ?2",
    )?.query_map(params![old, limit as i64], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
      .collect::<rusqlite::Result<_>>()?;
    if !ids.is_empty() {
        let count = ids.len();
        for (global, kind, level) in ids {
            let subject = wire::subject(&kind, level.as_deref(), new)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
            tx.prepare_cached(
                "UPDATE replica_ids SET owner = ?2, subject = ?3 WHERE global_id = ?1",
            )?
            .execute(params![global, new, subject])?;
        }
        return Ok(Some(Cleaned {
            table: "replica_ids",
            count,
            restored: Vec::new(),
        }));
    }

    type Entry = (i64, String, i64, Option<String>, bool);
    let entries: Vec<Entry> = tx.prepare_cached(&format!(
        "SELECT id, kind, local_id, global_id, change = 'delete'
           FROM replica_outbox o WHERE {FIXED_PROJECT} = ?1 ORDER BY change = 'delete' DESC, id LIMIT ?2",
    ))?.query_map(params![old, limit as i64], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
    })?.collect::<rusqlite::Result<_>>()?;
    let mut restored = Vec::new();
    for (id, kind, local, global, delete) in &entries {
        if *delete {
            restored.extend(replace_delete(
                tx,
                *id,
                kind,
                *local,
                global.as_deref(),
                new,
            )?);
        } else {
            // A live row whose owner had already changed may not have a
            // waiting canonical send, for example after applying an arrival.
            // Give its current snapshot a fresh revision before retiring one
            // that may have left for the previous hub.
            publish::requeue_join(tx, *id, kind, *local, old)?;
            tx.prepare_cached("DELETE FROM replica_outbox WHERE id = ?1")?
                .execute([id])?;
        }
    }
    Ok((!entries.is_empty()).then_some(Cleaned {
        table: "replica_outbox",
        count: entries.len(),
        restored,
    }))
}

fn replace_delete(
    tx: &Connection,
    id: i64,
    kind: &str,
    local: i64,
    global: Option<&str>,
    new: &str,
) -> rusqlite::Result<Vec<crate::app_read::Change>> {
    let sent = tx.prepare_cached(
        "SELECT COALESCE(revision, 0) FROM replica_ids WHERE global_id = ?1 AND subject IS NOT NULL",
    )?.query_row([global], |row| row.get::<_, i64>(0)).optional()?;
    let Some(sent) = sent else {
        return publish::discard_unsent_delete(tx, id, kind, local);
    };
    tx.prepare_cached(
        "UPDATE replica_outbox SET owner = ?2, sender = NULL, stream_seq = NULL, state = 'pending',
             revision = MAX(?3, (SELECT MAX(revision) FROM replica_outbox WHERE global_id = ?4)) + 1,
             base_revision = revision, actor = 'ck-mc', epoch = NULL, run_id = NULL
           WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM replica_outbox r
             WHERE r.global_id = ?4 AND r.change = 'delete' AND r.owner = ?2)",
    )?.execute(params![id, new, sent, global])?;
    // Only the canonical delete should remain if there were several retries.
    tx.prepare_cached("DELETE FROM replica_outbox WHERE id = ?1 AND owner <> ?2")?
        .execute(params![id, new])?;
    Ok(Vec::new())
}
