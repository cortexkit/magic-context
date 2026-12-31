//! Project changed winners with capture suppressed until the entire batch is visible.

use std::{collections::BTreeSet, sync::Mutex};

use mc_share::{Content, Version};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Map, Value};

use crate::{
    context_db::{Change, ContextDb},
    context_migrations::replica_schema::{self, Table, MEMORIES, TABLES},
    memory_writes::{self, now_ms},
    replica_projection::{
        children, fact_of, insert_columns, keep_own_state, owner_change, record_journal,
        record_replacement, set_links, settle_fact, update_shared_columns, write_pending_link,
        Fact, Replacement,
    },
};

use super::WinnerHook;

mod shape;

/// Materialize shared versions for one computer, preserving its local state.
pub struct TableProjection {
    computer: String,
    batch: Mutex<Batch>,
}

#[derive(Default)]
struct Batch {
    facts: BTreeSet<Fact>,
    inserted_targets: Vec<(String, i64)>,
    history: Vec<History>,
    changed: Vec<Change>,
}

struct History {
    local: i64,
    key: String,
    /// None for a memory that arrives archived, never seen live here.
    before: Option<Value>,
    status_before_archive: Option<String>,
}

impl TableProjection {
    pub fn new(computer: String) -> Self {
        Self {
            computer,
            batch: Mutex::new(Batch::default()),
        }
    }

    fn batch(&self) -> std::sync::MutexGuard<'_, Batch> {
        self.batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Batch {
    fn include(&mut self, mut row: Self) {
        self.facts.append(&mut row.facts);
        self.inserted_targets.append(&mut row.inserted_targets);
        self.history.append(&mut row.history);
        for change in row.changed {
            self.hint(Some(change));
        }
    }

    fn owner(&mut self, tx: &Connection, table: &Table, local: i64) -> rusqlite::Result<()> {
        self.hint(owner_change(tx, table, local)?);
        Ok(())
    }

    fn hint(&mut self, change: Option<Change>) {
        if let Some(change) = change.filter(|change| !self.changed.contains(change)) {
            self.changed.push(change);
        }
    }

    fn body(
        &mut self,
        tx: &Transaction<'_>,
        version: &Version,
        previous: Option<&Version>,
        fields: &Map<String, Value>,
    ) -> rusqlite::Result<()> {
        let kind = fields.get("row_kind").and_then(Value::as_str);
        let Some(table) = TABLES.into_iter().find(|table| Some(table.kind) == kind) else {
            // This build can relay a row kind it doesn't know how to display.
            return Ok(());
        };
        let global = version.id();
        let memory = table.kind == MEMORIES.kind;
        let existing = local_row(tx, table, global)?;
        let before_fields = previous.and_then(|version| match version.content() {
            Content::Body { fields } => Some(fields),
            _ => None,
        });
        let changed =
            |column| before_fields.is_none_or(|before| before.get(column) != fields.get(column));
        let rewrite_own_state = [
            "level",
            "owner_id",
            "category",
            "normalized_hash",
            "status",
            "superseded_by_memory_id",
            "overrides_memory_id",
            "merged_from",
        ]
        .into_iter()
        .any(changed);
        let status_before_archive = fields
            .get("status_before_archive")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let local = if let Some(local) = existing {
            self.owner(tx, table, local)?;
            if memory {
                self.facts.extend(fact_of(tx, local)?);
                if ["content", "status", "importance"].into_iter().any(changed) {
                    if let Some(before) = memory_writes::history_snapshot(tx, local)? {
                        self.history.push(History {
                            local,
                            key: rank_key(version),
                            before: Some(before),
                            status_before_archive: status_before_archive.clone(),
                        });
                    }
                }
            }
            let old = update_shared_columns(
                tx,
                table,
                local,
                fields,
                before_fields,
                memory && rewrite_own_state,
            )?;
            if memory && !old.text_changed {
                tx.prepare_cached(&replica_schema::carry_evidence(
                    "?1",
                    "?2",
                    "m.revision",
                    "1",
                ))?
                .execute(params![local, old.old_revision])?;
            } else if memory {
                tx.prepare_cached("DELETE FROM memory_embeddings WHERE memory_id = ?1")?
                    .execute([local])?;
            } else if table.kind == "primer"
                && fields
                    .get("question")
                    .and_then(Value::as_str)
                    .is_some_and(|question| Some(question) != old.old_question.as_deref())
            {
                tx.prepare_cached("UPDATE primers SET question_embedding = NULL, question_embedding_model_id = NULL WHERE id = ?1")?.execute([local])?;
            }
            local
        } else {
            insert_columns(tx, table, global, 1, fields)?
        };
        if existing.is_none() {
            tx.prepare_cached("INSERT INTO replica_ids(kind, global_id, local_id) VALUES (?1, ?2, ?3)
            ON CONFLICT(global_id) DO UPDATE SET kind = excluded.kind, local_id = excluded.local_id, deleted_at = NULL")?
            .execute(params![table.kind, global, local])?;
        }
        if memory {
            let children_change = ["files", "supersedes", "conflicts"]
                .into_iter()
                .any(changed);
            if existing.is_none() || rewrite_own_state || children_change {
                // set_links clears the whole waiting set before rebuilding it.
                // If only child links changed, the memory keeps its own
                // status in place and retains an already-derived successor.
                if existing.is_none() || rewrite_own_state {
                    set_links(tx, local, fields)?;
                    keep_own_state(tx, local, fields)?;
                } else {
                    tx.prepare_cached(
                        "DELETE FROM replica_pending_links WHERE kind = 'memory' AND local_id = ?1
                        AND field IN ('supersedes', 'conflicts')",
                    )?
                    .execute([local])?;
                }
                clear_conflicts(tx, global, local)?;
                children(tx, local, fields)?;
            }
            if (existing.is_none() || changed("person_edited"))
                && fields.get("person_edited").and_then(Value::as_bool) == Some(true)
            {
                let revision = tx
                    .prepare_cached("SELECT revision FROM memories WHERE id = ?1")?
                    .query_row([local], |r| r.get(0))?;
                crate::keeper_protect::record_replica_edit(tx, local, global, revision, "")?;
            }
            self.facts.extend(fact_of(tx, local)?);
            if existing.is_none() {
                self.inserted_targets.push((global.to_owned(), local));
                if fields.get("status").and_then(Value::as_str) == Some("archived")
                    && status_before_archive.is_some()
                {
                    // Restoring it here has to find the status it had.
                    self.history.push(History {
                        local,
                        key: rank_key(version),
                        before: None,
                        status_before_archive,
                    });
                }
            }
        }
        self.owner(tx, table, local)
    }

    fn remove(&mut self, tx: &Transaction<'_>, version: &Version) -> rusqlite::Result<()> {
        for table in TABLES {
            let Some(local) = local_row(tx, table, version.id())? else {
                continue;
            };
            let mut purge = || -> rusqlite::Result<()> {
                self.owner(tx, table, local)?;
                if table.kind == MEMORIES.kind {
                    self.facts.extend(fact_of(tx, local)?);
                    hide_target(tx, local, version.id())?;
                    memory_writes::person::purge_replica_tombstone(tx, local)?;
                    tx.prepare_cached("DELETE FROM replica_derived WHERE local_id = ?1")?
                        .execute([local])?;
                } else {
                    tx.prepare_cached(&format!("DELETE FROM {} WHERE id = ?1", table.name))?
                        .execute([local])?;
                }
                Ok(())
            };
            if version.content().is_deleted() {
                super::overwriting(tx, purge)?;
            } else {
                purge()?;
            }
            tx.prepare_cached(
                "DELETE FROM replica_pending_links WHERE kind = ?1 AND local_id = ?2",
            )?
            .execute(params![table.kind, local])?;
            tx.prepare_cached("DELETE FROM replica_outbox WHERE kind = ?1 AND local_id = ?2 AND state NOT IN ('sending', 'published')")?.execute(params![table.kind, local])?;
            break;
        }
        let deleted_at = version.content().is_deleted().then(now_ms);
        tx.prepare_cached(
            "UPDATE replica_ids SET local_id = NULL, deleted_at = ?2 WHERE global_id = ?1",
        )?
        .execute(params![version.id(), deleted_at])?;
        for table in ["replica_restore", "replica_passed"] {
            tx.prepare_cached(&format!("DELETE FROM {table} WHERE global_id = ?1"))?
                .execute([version.id()])?;
        }
        Ok(())
    }
}

impl WinnerHook for TableProjection {
    fn undisplayable_reason(&self, version: &Version) -> Option<&'static str> {
        shape::reason(version)
    }

    fn row_constraint(&self, error: &rusqlite::Error) -> Option<&'static str> {
        (error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation))
            .then_some("local table constraint")
    }

    fn begin(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        *self.batch() = Batch::default();
        tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])?;
        Ok(())
    }

    fn changed(
        &self,
        tx: &Transaction<'_>,
        old: Option<&Version>,
        new: Option<&Version>,
    ) -> rusqlite::Result<()> {
        let Some(new) = new else { return Ok(()) };
        // A row that fails can roll back its SQL savepoint without leaving
        // facts, pending notices or history work in the rest of the batch.
        let mut row = Batch::default();
        match new.content() {
            Content::Body { fields } => row.body(tx, new, old, fields),
            Content::Removed { computers, .. } if !computers.contains(&self.computer) => Ok(()),
            Content::Removed { extra, .. } => {
                if let Some(removal_id) =
                    extra
                        .get("removal_id")
                        .and_then(Value::as_str)
                        .filter(|id| {
                            id.len() == 32
                                && id
                                    .bytes()
                                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        })
                {
                    tx.prepare_cached(
                        "INSERT INTO project_removal_tombstones
                             (removal_id, computer, global_id, row_kind, subject, state)
                         SELECT ?1, ?2, global_id, kind, COALESCE(subject, ''), 'applied'
                         FROM replica_ids WHERE global_id = ?3
                         ON CONFLICT(removal_id, computer, global_id) DO NOTHING",
                    )?
                    .execute(params![removal_id, self.computer, new.id()])?;
                }
                row.remove(tx, new)
            }
            Content::Deleted { .. } => row.remove(tx, new),
        }?;
        self.batch().include(row);
        Ok(())
    }

    fn clear_unreadable(&self, tx: &Transaction<'_>, new: &Version) -> rusqlite::Result<()> {
        // Archived while it is empty, so it cannot clash with a live fact.
        for sql in [
            "UPDATE memories SET content = '', metadata_json = NULL, merged_from = NULL,
                 status = 'archived' WHERE global_id = ?1",
            "UPDATE memory_observations SET content = '' WHERE global_id = ?1",
            "UPDATE primers SET question = '', answer = '' WHERE global_id = ?1",
        ] {
            tx.prepare_cached(sql)?.execute([new.id()])?;
        }
        Ok(())
    }

    fn placement_changed(&self, tx: &Transaction<'_>, version: &Version) -> rusqlite::Result<()> {
        if let Some(local) = local_row(tx, &MEMORIES, version.id())? {
            self.batch().facts.extend(fact_of(tx, local)?);
        }
        Ok(())
    }

    fn finish(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        let mut batch = self.batch();
        for (global, local) in std::mem::take(&mut batch.inserted_targets) {
            for source in resolve_waiting(tx, &global, local)? {
                batch.owner(tx, &MEMORIES, source)?;
            }
        }
        for fact in std::mem::take(&mut batch.facts) {
            if settle_fact(tx, &fact, true)? {
                batch.hint(Some(fact.change()));
            }
        }
        for history in std::mem::take(&mut batch.history) {
            history.record(tx)?;
        }
        tx.execute("DELETE FROM replica_applying", [])?;
        Ok(())
    }

    fn committed(&self, db: &ContextDb) {
        for change in std::mem::take(&mut self.batch().changed) {
            db.changed(change);
        }
    }
}

fn rank_key(version: &Version) -> String {
    use std::fmt::Write as _;
    let mut key = format!("shared:{}@", version.id());
    for byte in version.rank().to_sortable() {
        write!(&mut key, "{byte:02x}").expect("string format");
    }
    key
}

fn local_row(tx: &Connection, table: &Table, global: &str) -> rusqlite::Result<Option<i64>> {
    tx.prepare_cached(&format!(
        "SELECT id FROM {} WHERE global_id = ?1",
        table.name
    ))?
    .query_row([global], |r| r.get(0))
    .optional()
}

fn clear_conflicts(tx: &Connection, global: &str, local: i64) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM memory_conflict_links WHERE
        (left_id = ?1 AND EXISTS (SELECT 1 FROM memories m WHERE m.id = right_id AND m.global_id > ?2)) OR
        (right_id = ?1 AND EXISTS (SELECT 1 FROM memories m WHERE m.id = left_id AND m.global_id > ?2))")?
        .execute(params![local, global])?;
    Ok(())
}

fn resolve_waiting(tx: &Connection, global: &str, target: i64) -> rusqlite::Result<BTreeSet<i64>> {
    let waiting = tx
        .prepare_cached(
            "SELECT local_id, field, detail FROM replica_pending_links
        WHERE target_global_id = ?1 AND kind = 'memory' ORDER BY local_id, field",
        )?
        .query_map([global], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut sources = BTreeSet::new();
    for (local, field, detail) in waiting {
        write_pending_link(tx, local, target, &field, detail.as_deref())?;
        sources.insert(local);
    }
    tx.prepare_cached(
        "DELETE FROM replica_pending_links WHERE target_global_id = ?1 AND kind = 'memory'",
    )?
    .execute([global])?;
    Ok(sources)
}

// Derived disappearance must not erase the other rows' own links. Their
// targets cease to be visible here, but may be present on an unlisted peer.
pub fn hide_target(tx: &Connection, local: i64, global: &str) -> rusqlite::Result<()> {
    for (field, select) in [
        ("superseded_by_memory_id", "SELECT m.id, NULL FROM memories m LEFT JOIN replica_derived d ON d.local_id = m.id
            WHERE m.id <> ?1 AND CASE WHEN d.local_id IS NULL THEN m.superseded_by_memory_id ELSE d.superseded_by END = ?1"),
        ("overrides_memory_id", "SELECT id, NULL FROM memories WHERE overrides_memory_id = ?1 AND id <> ?1"),
        ("merged_from", "SELECT id, NULL FROM memories m WHERE id <> ?1 AND EXISTS
            (SELECT 1 FROM json_each(CASE WHEN json_valid(m.merged_from) THEN m.merged_from END) WHERE value = ?1)"),
        ("supersedes", "SELECT successor_id, decision_key FROM memory_successor_links WHERE source_id = ?1"),
        ("conflicts", "SELECT other, decision_key FROM (
            SELECT right_id AS other, decision_key FROM memory_conflict_links WHERE left_id = ?1
            UNION ALL SELECT left_id AS other, decision_key FROM memory_conflict_links WHERE right_id = ?1
            ) JOIN memories m ON m.id = other WHERE m.global_id < ?2"),
    ] {
        let sql = format!("WITH links(id, detail) AS ({select})
            INSERT OR IGNORE INTO replica_pending_links (kind, local_id, field, target_global_id, detail)
            SELECT 'memory', id, '{field}', ?2, detail FROM links");
        tx.prepare_cached(&sql)?.execute(params![local, global])?;
    }
    for sql in [
        "UPDATE replica_derived SET superseded_by = NULL WHERE superseded_by = ?1",
        "UPDATE memories SET superseded_by_memory_id = NULL WHERE superseded_by_memory_id = ?1",
        "UPDATE memories SET overrides_memory_id = NULL WHERE overrides_memory_id = ?1",
        "UPDATE memories SET merged_from = (SELECT json_group_array(value) FROM json_each(memories.merged_from) WHERE value <> ?1)
           WHERE id IN (SELECT local_id FROM replica_pending_links WHERE target_global_id = ?2 AND field = 'merged_from')
             AND json_valid(merged_from)",
    ] {
        let mut statement = tx.prepare_cached(sql)?;
        if statement.parameter_count() == 1 { statement.execute([local])?; }
        else { statement.execute(params![local, global])?; }
    }
    Ok(())
}

impl History {
    fn record(self, tx: &Connection) -> rusqlite::Result<()> {
        let Some(after) = memory_writes::history_snapshot(tx, self.local)? else {
            return Ok(());
        };
        if self.before.as_ref().is_some_and(|before| {
            ["content", "status", "importance"]
                .iter()
                .all(|key| before[*key] == after[*key])
        }) {
            return Ok(());
        }
        record_replacement(
            tx,
            Replacement {
                local: self.local,
                key: &self.key,
                before: self.before.as_ref(),
                after: Some(&after),
                previous_text: self
                    .before
                    .as_ref()
                    .and_then(|before| before["content"].as_str())
                    .unwrap_or_default(),
                status_before_archive: self.status_before_archive.as_deref(),
                reason: "superseded by a change from another computer",
                evidence: json!({}),
            },
        )?;
        record_journal(
            tx,
            after["projectPath"].as_str().unwrap_or_default(),
            &self.key,
            "replica_update",
            json!({"state": "applied", "from": "another computer", "memoryId": self.local}),
        )
    }
}
