//! The person's own memory writes, made from the apps' commands: an edit, an
//! archive or restore, a permanent delete, undoing one history entry or a
//! whole dreamer run, and promoting an observation about the person to a
//! global memory. Each keeps the same records as the agent's and the
//! summarizer's writes (the row's revision, its undo history, the decision
//! receipt and the journal entry), with the writer `person`, so the apps'
//! history view shows it and an undo can take it back. A delete is the one
//! exception: it removes the memory with everything derived from its text
//! and keeps no history.
//!
//! Like every other memory write, none touches a session's prompt: each
//! session that shows a changed memory sees the change at its next rebuild.
//! Each write runs in one `BEGIN IMMEDIATE` transaction and checks, inside it,
//! that every target still has the revision the preview read.

use super::mapping::{
    mapping_json, mapping_of_json, mapping_rows, put_mapping, same_mapping, MappingRow,
};
use super::*;

#[cfg(test)]
#[path = "memory_writes_person_tests.rs"]
mod memory_writes_person_tests;

/// The writer name history and the journal record for the person.
pub(crate) const WRITER: &str = "person";

/// A person's change must beat ordinary changes made without seeing it.
/// Advance the high part so replicas can keep comparing one number, and
/// advance the low counter unless it is full. Ordinary `+ 1` can carry into
/// the high part when the low counter fills; that is fine.
/// Concurrent edits from the same person-edit count still tie on that count:
/// more ordinary changes, then the later message, decide. A later replication
/// engine can compare the person's edits themselves first.
pub fn next_person(revision: i64) -> i64 {
    (((revision >> 16) + 1) << 16) | ((revision & 0xFFFF) + 1).min(0xFFFF)
}

/// The memories a write may change: one level and its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerRef {
    pub level: String,
    pub owner_id: String,
}

/// A memory a write targets, at the revision the preview read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub id: i64,
    pub revision: i64,
}

/// A delete checks both the revision and the fields represented in the
/// preview. In particular, applying a replica link can change a memory's
/// successor without changing its local revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteTarget {
    target: Target,
    status: String,
    successor: Option<i64>,
    category: String,
    normalized_hash: String,
    content: String,
}

impl From<&MemoryRow> for DeleteTarget {
    fn from(row: &MemoryRow) -> Self {
        Self {
            target: Target {
                id: row.id,
                revision: row.revision,
            },
            status: row.status.clone(),
            successor: row.superseded_by_memory_id,
            category: row.category_id.clone(),
            normalized_hash: row.normalized_hash.clone(),
            content: row.content.clone(),
        }
    }
}

impl DeleteTarget {
    fn matches(&self, row: &MemoryRow) -> bool {
        self.status == row.status
            && self.successor == row.superseded_by_memory_id
            && self.category == row.category_id
            && self.normalized_hash == row.normalized_hash
            && self.content == row.content
    }
}

#[derive(Debug)]
pub enum PersonError {
    /// A target changed, left the owner or disappeared after the preview.
    Stale,
    /// The change would give the owner two live memories with one text in
    /// one category.
    Duplicate,
    /// The row holds a value the undo history can't record.
    Unrecordable,
    Store(String),
}

impl From<rusqlite::Error> for PersonError {
    fn from(error: rusqlite::Error) -> Self {
        PersonError::Store(error.to_string())
    }
}

/// The target as stored, when it is still the owner's at the revision read.
fn checked(tx: &Transaction, owner: &OwnerRef, target: Target) -> Result<MemoryRow, PersonError> {
    let memory = get_memory(tx, target.id)?.ok_or(PersonError::Stale)?;
    if memory.level != owner.level
        || memory.owner_id != owner.owner_id
        || memory.revision != target.revision
    {
        return Err(PersonError::Stale);
    }
    Ok(memory)
}

fn snapshot(tx: &Transaction, id: i64) -> Result<Value, PersonError> {
    history_snapshot(tx, id)?.ok_or(PersonError::Unrecordable)
}

/// Reserve the person's revision before updating any shared fields or child
/// rows. Capture records it as `raised` (reserved but not sent on its own),
/// or moves the pending outbox row to it. The shared changes then use the
/// reserved revision instead of raising it again.
fn bump(tx: &Transaction, target: Target) -> Result<i64, PersonError> {
    let revision = next_person(target.revision);
    let changed = tx.execute(
        "UPDATE memories SET revision = ?3 WHERE id = ?1 AND revision = ?2",
        params![target.id, target.revision, revision],
    )?;
    if changed != 1 {
        return Err(PersonError::Stale);
    }
    Ok(revision)
}

/// Another live memory of the owner that already holds this text in this
/// category. Live rows are unique per owner, category and text.
pub fn live_duplicate(
    conn: &Connection,
    owner: &OwnerRef,
    category_id: &str,
    hash: &str,
    except: i64,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM memories
          WHERE level = ?1 AND owner_id = ?2 AND category = ?3 AND normalized_hash = ?4
            AND id != ?5 AND (status IS NULL OR status IN ('active', 'permanent'))
          ORDER BY id LIMIT 1",
        params![owner.level, owner.owner_id, category_id, hash, except],
        |row| row.get(0),
    )
    .optional()
}

/// Clause evidence is kept per revision. When a write keeps the text, the
/// evidence for the text moves to the new revision with it.
pub fn carry_evidence(tx: &Transaction, id: i64, from: i64, to: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO memory_clause_evidence(memory_id, revision, clause_ordinal, text_hash, evidence_json)
         SELECT memory_id, ?3, clause_ordinal, text_hash, evidence_json
           FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = ?2",
        params![id, from, to],
    )
    .map(drop)
}

/// Record one decision of the person's: the history rows, the receipt and the
/// journal entry, the way the other writers record theirs.
#[allow(clippy::too_many_arguments)]
fn record(
    tx: &Transaction,
    owner: &OwnerRef,
    operation: &str,
    reason: &str,
    before: &[Option<Value>],
    after: &[Option<Value>],
    ids: &[i64],
    evidence: Value,
) -> Result<Value, PersonError> {
    let key = decision_key();
    let decision = record_history(
        tx,
        &History {
            key: &key,
            project: &owner.owner_id,
            writer: WRITER,
            operation,
            reason,
            now: now_ms(),
            before,
            after,
            source_ids: ids,
            survivor_id: None,
            evidence,
        },
    )?;
    record_receipt(
        tx,
        &key,
        &owner.owner_id,
        &format!("person_{operation}"),
        &json!({"state": "applied", "reason": operation, "memoryIds": ids}),
        true,
    )?;
    tx.execute(
        "UPDATE memory_journal SET before_json = ?2, after_json = ?2 WHERE decision_key = ?1",
        params![key, history_json(&decision)],
    )?;
    Ok(decision)
}

/// What a person's edit changes. `None` keeps the field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    pub content: Option<String>,
    /// The profile category id and its tag.
    pub category: Option<(String, String)>,
    pub importance: Option<i64>,
}

/// The importance a write may give a memory: a safety-critical one never
/// drops below [`SAFETY_CRITICAL_MIN_IMPORTANCE`].
pub fn kept_importance(importance: i64, safety_critical: bool) -> i64 {
    if safety_critical {
        importance.max(SAFETY_CRITICAL_MIN_IMPORTANCE)
    } else {
        importance
    }
}

/// Edit one live memory's text, category or importance. A no-op returns null
/// instead of a history decision.
pub fn edit(
    conn: &mut Connection,
    owner: &OwnerRef,
    target: Target,
    change: &Edit,
) -> Result<Value, PersonError> {
    let tx = immediate(conn)?;
    let decision = edit_in(&tx, owner, target, change, None)?;
    tx.commit()?;
    Ok(decision)
}

/// Apply a legacy correction. Its caller records the new copy stamps in this
/// transaction, so retrying the import does not write the correction twice.
/// Unlike an interactive edit, a legacy correction may also change status.
pub fn edit_imported_in(
    tx: &Transaction<'_>,
    owner: &OwnerRef,
    target: Target,
    change: &Edit,
    status: (&str, Option<i64>),
) -> Result<Value, PersonError> {
    edit_in(tx, owner, target, change, Some(status))
}

fn edit_in(
    tx: &Transaction<'_>,
    owner: &OwnerRef,
    target: Target,
    change: &Edit,
    imported_state: Option<(&str, Option<i64>)>,
) -> Result<Value, PersonError> {
    let memory = checked(tx, owner, target)?;
    let imported_status = imported_state.map(|(status, _)| status);
    if !(memory.is_mutable()
        || imported_status.is_some() && memory.superseded_by_memory_id.is_none())
    {
        return Err(PersonError::Stale);
    }
    let before = snapshot(tx, target.id)?;
    let content = change.content.as_deref().unwrap_or(&memory.content);
    let category = change
        .category
        .as_ref()
        .map(|(id, tag)| (id.as_str(), tag.as_str()));
    let importance = change
        .importance
        .map(|value| kept_importance(value, before["safetyCritical"].as_i64() == Some(1)));
    // A legacy correction can change only the status or the end date.
    if imported_state.is_none()
        && content == memory.content
        && category.is_none_or(|(id, tag)| {
            (id, tag) == (memory.category_id.as_str(), memory.category.as_str())
        })
        && importance.is_none_or(|value| Some(value) == before["importance"].as_i64())
    {
        return Ok(Value::Null);
    }
    let hash = normalized_hash(content);
    let category_id = category.map_or(memory.category_id.as_str(), |(id, _)| id);
    if imported_status != Some("archived")
        && live_duplicate(tx, owner, category_id, &hash, target.id)?.is_some()
    {
        return Err(PersonError::Duplicate);
    }
    let revision = bump(tx, target)?;
    if imported_status != Some("archived") {
        super::archive_outdated_copies(tx, &memory, category_id, content, true)?;
    } else if memory.is_mutable() {
        super::archive_copies(tx, target.id, true, None)?;
    }
    if let Some(status) = imported_status.filter(|status| *status == "archived") {
        // Take an archive out of the live unique index before replacing its text.
        tx.execute(
            "UPDATE memories SET status=?2, updated_at=?3 WHERE id=?1",
            params![target.id, status, now_ms()],
        )?;
        clear_derived(tx, target.id)?;
    }
    if content != memory.content {
        update_text_and_category(tx, target.id, content, &hash, category)?;
    } else {
        carry_evidence(tx, target.id, target.revision, revision)?;
        if let Some((id, tag)) = category {
            tx.execute(
                "UPDATE memories SET category = ?2, origin_category = ?3, updated_at = ?4 WHERE id = ?1",
                params![target.id, id, tag, now_ms()],
            )?;
        }
    }
    if let Some(importance) = importance {
        tx.execute(
            "UPDATE memories SET importance = ?2, updated_at = ?3 WHERE id = ?1",
            params![target.id, importance, now_ms()],
        )?;
    }
    if let Some(status) =
        imported_status.filter(|status| *status != "archived" && *status != memory.status)
    {
        tx.execute(
            "UPDATE memories SET status=?2, updated_at=?3 WHERE id=?1",
            params![target.id, status, now_ms()],
        )?;
    }
    if let Some((_, expires_at)) = imported_state {
        tx.execute(
            "UPDATE memories SET expires_at=?2 WHERE id=?1 AND expires_at IS NOT ?2",
            params![target.id, expires_at],
        )?;
    }
    let after = snapshot(tx, target.id)?;
    record(
        tx,
        owner,
        "edit",
        if imported_status.is_some() {
            "offline_move_edit"
        } else {
            "person_edit"
        },
        &[Some(before)],
        &[Some(after)],
        &[target.id],
        json!([]),
    )
}

/// Archive a live memory, or restore an archived one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Archive,
    Restore,
}

impl Status {
    /// Whether the memory is one this change applies to: archiving takes a
    /// live memory, restoring an archived one that no merge replaced (that
    /// one comes back only through undoing the merge).
    pub fn applies(self, memory: &MemoryRow) -> bool {
        match self {
            Status::Archive => memory.is_mutable(),
            Status::Restore => {
                memory.status == "archived" && memory.superseded_by_memory_id.is_none()
            }
        }
    }
}

/// The status a restored memory takes: the one it had before it was last
/// archived, when its history says it was permanent; active otherwise.
pub fn restored_status(conn: &Connection, id: i64) -> rusqlite::Result<&'static str> {
    // Archive provenance follows the order of local writes, even when the clock goes back.
    let rows: Vec<(Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT before_json, after_json FROM memory_history
              WHERE memory_id = ?1 ORDER BY id DESC",
        )?
        .query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (before, after) in &rows {
        let parse = |text: &Option<String>| -> Option<Value> {
            serde_json::from_str(text.as_deref()?).ok()
        };
        let Some(after) = parse(after) else { continue };
        if after["snapshot"]["status"] != "archived" {
            continue;
        }
        // A shared archive can arrive before this store has ever seen the
        // memory live. Use the sender's previous status when it supplied one.
        match after["statusBeforeArchive"].as_str() {
            Some("permanent") => return Ok("permanent"),
            Some("active") => return Ok("active"),
            _ => {}
        }
        match parse(before)
            .as_ref()
            .and_then(|b| b["snapshot"]["status"].as_str())
        {
            Some("archived") => continue,
            Some("permanent") => return Ok("permanent"),
            _ => return Ok("active"),
        }
    }
    Ok("active")
}

/// Archive or restore every target, as one decision.
pub fn set_status(
    conn: &mut Connection,
    owner: &OwnerRef,
    targets: &[Target],
    change: Status,
) -> Result<Value, PersonError> {
    if targets.is_empty() {
        return Ok(Value::Null);
    }
    let tx = immediate(conn)?;
    let (mut before, mut after, mut ids) = (Vec::new(), Vec::new(), Vec::new());
    for target in targets {
        let memory = checked(&tx, owner, *target)?;
        if !change.applies(&memory) {
            return Err(PersonError::Stale);
        }
        before.push(Some(snapshot(&tx, target.id)?));
        let revision = bump(&tx, *target)?;
        carry_evidence(&tx, target.id, target.revision, revision)?;
        match change {
            Status::Archive => {
                archive(&tx, &memory, None)?;
                clear_derived(&tx, target.id)?;
                super::archive_copies(&tx, target.id, true, None)?;
            }
            Status::Restore => {
                if live_duplicate(
                    &tx,
                    owner,
                    &memory.category_id,
                    &memory.normalized_hash,
                    target.id,
                )?
                .is_some()
                {
                    return Err(PersonError::Duplicate);
                }
                // A restore also lifts the memory's expiry: a restored memory
                // whose expiry has passed would otherwise be live but hidden
                // from every read. Undo puts the old expiry back from the
                // snapshot taken above.
                tx.execute(
                    "UPDATE memories SET status = ?2, updated_at = ?3 WHERE id = ?1",
                    params![target.id, restored_status(&tx, target.id)?, now_ms()],
                )?;
                renew_end(&tx, target.id, crate::memory_levels::Expiry::Never)?;
            }
        }
        after.push(Some(snapshot(&tx, target.id)?));
        ids.push(target.id);
    }
    let operation = match change {
        Status::Archive => "archive",
        Status::Restore => "restore",
    };
    let decision = record(
        &tx,
        owner,
        operation,
        &format!("person_{operation}"),
        &before,
        &after,
        &ids,
        json!([]),
    )?;
    tx.commit()?;
    Ok(decision)
}

/// A history snapshot with everything derived from the memory's text taken
/// out: what a deleted memory's journal rows keep, so a dreamer run that
/// changed it still counts the change and names the id.
fn without_text(snapshot: &Value) -> Value {
    if snapshot.is_null() {
        return Value::Null;
    }
    json!({
        "id": snapshot["id"],
        "revision": snapshot["revision"],
        "status": snapshot["status"],
        "supersededByMemoryId": snapshot["supersededByMemoryId"],
        "deleted": true,
    })
}

/// Remove a memory and everything derived from its text: its history and
/// its rows' text in the journal, its embeddings, verifications, clause
/// evidence, classification excerpts, the standalone plugin's applied-row and
/// fragment records, its links to other memories, and (through the
/// `memories_ad` trigger) its search entry.
fn purge(tx: &Transaction, id: i64) -> rusqlite::Result<()> {
    crate::keeper_protect::forget_replica_edit(tx, id)?;
    let mut keys: std::collections::BTreeMap<String, Option<i64>> = tx
        .prepare("SELECT DISTINCT decision_key FROM memory_history WHERE memory_id = ?1")?
        .query_map(params![id], |row| Ok((row.get(0)?, None)))?
        .collect::<rusqlite::Result<_>>()?;
    if table_exists(tx, "mc_import_origins")? {
        // Earlier imports left the history key and the journal's memory ids
        // unchanged. Follow the origins of the actual copied memory and
        // journal; a matching legacy number alone could name another memory.
        let mut imports = tx.prepare_cached(
            "SELECT DISTINCT journal.destination_key, CAST(memory.source_key AS INTEGER)
               FROM memory_history h
               JOIN mc_import_origins memory ON memory.source_table = 'memories'
                    AND memory.destination_key = CAST(h.memory_id AS TEXT)
               JOIN mc_import_origins journal ON journal.source_table = 'memory_journal'
                    AND journal.namespace = memory.namespace
                    AND (journal.source_key = h.decision_key OR journal.destination_key = h.decision_key)
              WHERE h.memory_id = ?1",
        )?;
        for found in imports.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))? {
            let (key, old_id) = found?;
            keys.insert(key, Some(old_id));
        }
    }
    for (key, old_id) in keys {
        purge_journal_text(tx, &key, id, old_id)?;
    }
    let mut quiet = false;
    if crate::shared_changes::installed(tx)?
        && !tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM replica_applying)")?
            .query_row([], |r| r.get::<_, bool>(0))?
    {
        let global: Option<String> = tx
            .prepare_cached("SELECT global_id FROM memories WHERE id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?
            .flatten();
        if let Some(global) = global {
            // The row's tombstone is a local change, but making its links
            // invisible here must not mint versions of the other rows.
            tx.execute("INSERT INTO replica_applying(applying) VALUES (1)", [])?;
            crate::shared_store::hide_target(tx, id, &global)?;
            tx.prepare_cached(
                "DELETE FROM replica_pending_links WHERE kind = 'memory' AND local_id = ?1",
            )?
            .execute([id])?;
            quiet = true;
        }
    }
    for sql in [
        "DELETE FROM memory_history WHERE memory_id = ?1",
        "DELETE FROM memory_embeddings WHERE memory_id = ?1",
        "DELETE FROM memory_clause_evidence WHERE memory_id = ?1",
        "DELETE FROM memory_classification_items WHERE memory_id = ?1",
        "DELETE FROM memory_applied_rows WHERE memory_id = ?1",
        "DELETE FROM memory_successor_links WHERE source_id = ?1 OR successor_id = ?1",
        "DELETE FROM memory_conflict_links WHERE left_id = ?1 OR right_id = ?1",
        "DELETE FROM memory_agent_fragments
          WHERE current_id = ?1
             OR EXISTS(SELECT 1 FROM json_each(memory_ids_json) WHERE value = ?1)",
    ] {
        tx.execute(sql, params![id])?;
    }
    if table_exists(tx, "memory_verifications")? {
        tx.execute(
            "DELETE FROM memory_verifications WHERE memory_id = ?1",
            params![id],
        )?;
    }
    if quiet {
        tx.execute("DELETE FROM replica_applying", [])?;
    }
    tx.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
    Ok(())
}

fn purge_journal_text(
    tx: &Transaction<'_>,
    key: &str,
    id: i64,
    old_id: Option<i64>,
) -> rusqlite::Result<()> {
    let snapshots: Option<(Option<String>, Option<String>)> = tx
        .prepare_cached(
            "SELECT before_json, after_json FROM memory_journal WHERE decision_key = ?1",
        )?
        .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((before, after)) = snapshots else {
        return Ok(());
    };
    let scrub = |text: Option<String>| {
        let Some(mut decision) = text
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
        else {
            return text;
        };
        let row_id = match old_id {
            Some(source) if decision["decisionKey"].as_str() != Some(key) => source,
            _ => id,
        };
        for row in decision
            .get_mut("rows")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if row["memoryId"].as_i64() == Some(row_id) {
                row["before"] = without_text(&row["before"]);
                row["after"] = without_text(&row["after"]);
            }
        }
        Some(history_json(&decision))
    };
    tx.prepare_cached(
        "UPDATE memory_journal SET before_json = ?2, after_json = ?3 WHERE decision_key = ?1",
    )?
    .execute(params![key, scrub(before), scrub(after)])?;
    Ok(())
}

pub fn purge_replica_tombstone(tx: &Transaction, id: i64) -> rusqlite::Result<()> {
    purge(tx, id)
}

/// A yes may be used only for the memory owner, rows, and request id it named.
pub struct Approval<'a> {
    owner: &'a OwnerRef,
    request_id: &'a str,
    rows: &'a [DeleteTarget],
}

impl<'a> Approval<'a> {
    /// Call only after `operator.confirm` approves the delete for the owner's level.
    pub fn approved_by_operator_confirm(
        owner: &'a OwnerRef,
        request_id: &'a str,
        rows: &'a [DeleteTarget],
    ) -> Self {
        Self {
            owner,
            request_id,
            rows,
        }
    }

    fn matches_memories(&self, request_id: &str, owner: &OwnerRef, rows: &[DeleteTarget]) -> bool {
        self.owner == owner && self.request_id == request_id && self.rows == rows
    }
}

/// A batch of memory IDs that still match a durable owner-approved review.
pub struct ReviewedDelete<'a> {
    project: &'a str,
    ids: &'a [i64],
}

impl<'a> ReviewedDelete<'a> {
    /// Call in the transaction that matched these IDs to the approved review.
    pub fn from_approved_review(project: &'a str, ids: &'a [i64]) -> Self {
        Self { project, ids }
    }
}

/// Purge the approved project memories and leave only their IDs in the journal.
pub fn purge_approved(tx: &Transaction<'_>, approval: ReviewedDelete<'_>) -> rusqlite::Result<()> {
    for id in approval.ids {
        tx.query_row(
            "SELECT id FROM memories WHERE id = ?1 AND level = 'project' AND owner_id = ?2",
            params![id, approval.project],
            |_| Ok(()),
        )?;
    }
    purge_and_record(tx, approval.project, approval.ids, &[])
}

/// `copies` go with the memories the person chose. Only those are reported.
fn purge_and_record(
    tx: &Transaction<'_>,
    owner: &str,
    ids: &[i64],
    copies: &[i64],
) -> rusqlite::Result<()> {
    crate::shared_store::overwriting(tx, || {
        for id in ids.iter().chain(copies) {
            let global = if crate::shared_store::change_over::started(tx)? {
                tx.prepare_cached("SELECT global_id FROM memories WHERE id = ?1")?
                    .query_row([id], |r| r.get::<_, Option<String>>(0))
                    .optional()?
                    .flatten()
            } else {
                None
            };
            purge(tx, *id)?;
            if let Some(global) = global {
                crate::shared_store::erase(tx, &global)?;
            }
        }
        Ok(())
    })?;
    record_receipt(
        tx,
        &decision_key(),
        owner,
        "person_delete",
        &json!({"state": "applied", "reason": "delete", "memoryIds": ids}),
        true,
    )
}

/// Delete every target for good. The journal keeps one entry naming the ids,
/// with no text, so the delete itself stays on record.
pub fn delete(
    conn: &mut Connection,
    owner: &OwnerRef,
    targets: &[DeleteTarget],
    approval: Approval<'_>,
    request_id: &str,
) -> Result<(), PersonError> {
    if !approval.matches_memories(request_id, owner, targets) {
        return Err(PersonError::Stale);
    }
    let tx = immediate(conn)?;
    for target in targets {
        if !target.matches(&checked(&tx, owner, target.target)?) {
            return Err(PersonError::Stale);
        }
    }
    let ids: Vec<_> = approval.rows.iter().map(|row| row.target.id).collect();
    let mut copies = Vec::new();
    for id in &ids {
        for (copy, _) in super::hidden_copies(&tx, *id)? {
            if !ids.contains(&copy) {
                copies.push(copy);
            }
        }
    }
    purge_and_record(&tx, &owner.owner_id, &ids, &copies)?;
    if !ids.is_empty() {
        crate::side_chats::deleted(
            &tx,
            &[crate::side_chats::Scope::MemoryOwner {
                level: &owner.level,
                id: &owner.owner_id,
            }],
            super::now_ms(),
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// One entry of a memory's history: the row before and after it, and the
/// decision it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// `None` when the decision created the memory.
    pub before: Option<Value>,
    pub after: Value,
    pub key: String,
}

/// The history entry that produced `revision` of the memory: the one whose
/// row after the change has that revision. `None` when there is none, or it
/// was written before history kept whole rows.
pub fn entry(conn: &Connection, id: i64, revision: i64) -> rusqlite::Result<Option<Entry>> {
    let rows: Vec<(Option<String>, Option<String>, String)> = conn
        .prepare(
            "SELECT before_json, after_json, decision_key FROM memory_history
              WHERE memory_id = ?1 ORDER BY applied_at DESC, id DESC",
        )?
        .query_map(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let snapshot = |json: &Option<String>| -> Option<Value> {
        let value: Value = serde_json::from_str(json.as_deref()?).ok()?;
        let snapshot = value["snapshot"].clone();
        (!snapshot.is_null()).then_some(snapshot)
    };
    for (before, after, key) in rows {
        let Some(after) = snapshot(&after) else {
            continue;
        };
        if after["revision"].as_i64() == Some(revision) && after["deleted"].is_null() {
            return Ok(Some(Entry {
                before: snapshot(&before),
                after,
                key,
            }));
        }
    }
    Ok(None)
}

/// What restoring `to` would make of the memory: its category id and text
/// hash, and whether it would be live. `to` is `None` for a memory a decision
/// created; restoring that archives it.
pub struct Restored {
    pub category_id: String,
    pub hash: String,
    pub live: bool,
}

pub fn restored(memory: &MemoryRow, to: Option<&Value>) -> Restored {
    match to {
        None => Restored {
            category_id: memory.category_id.clone(),
            hash: memory.normalized_hash.clone(),
            live: false,
        },
        Some(to) => Restored {
            category_id: to["categoryId"]
                .as_str()
                .unwrap_or(&memory.category_id)
                .to_owned(),
            hash: normalized_hash(to["content"].as_str().unwrap_or(&memory.content)),
            live: matches!(to["status"].as_str(), Some("active" | "permanent"))
                && to["supersededByMemoryId"].is_null(),
        },
    }
}

/// The safety flag and importance restoring `to` gives a memory whose flag is
/// `flag` now. A snapshot taken before history recorded the flag leaves it as
/// it is, and a memory that is safety-critical afterwards never drops below
/// [`SAFETY_CRITICAL_MIN_IMPORTANCE`].
pub fn restored_scores(to: &Value, flag: Option<i64>) -> (Option<i64>, Option<i64>) {
    let flag = match to.get("safetyCritical") {
        Some(recorded) => recorded.as_i64(),
        None => flag,
    };
    let importance = to["importance"].as_i64();
    if flag == Some(1) {
        return (flag, Some(kept_importance(importance.unwrap_or(50), true)));
    }
    (flag, importance)
}

/// Whether `to` can be restored onto the memory in place: it belongs to the
/// same level and owner, and holds the fields a restore writes.
pub fn restorable(memory: &MemoryRow, to: Option<&Value>) -> bool {
    let Some(to) = to else { return true };
    to["level"].as_str() == Some(memory.level.as_str())
        && to["projectPath"].as_str() == Some(memory.owner_id.as_str())
        && restorable_fields(to)
}

/// Whether `to` holds the fields a restore writes.
fn restorable_fields(to: &Value) -> bool {
    to["content"]
        .as_str()
        .is_some_and(|text| !text.trim().is_empty())
        && to["category"].is_string()
        && to["categoryId"].is_string()
        && to["status"].is_string()
}

/// Whether restoring `to` brings the memory back to `owner` from another
/// level: the row before a dreamer run moved it (the workspace lift moves a
/// project's memory to its workspace), while the memory sits elsewhere now.
fn returns_to(memory: &MemoryRow, to: Option<&Value>, owner: &OwnerRef) -> bool {
    to.is_some_and(|to| {
        to["level"].as_str() == Some(owner.level.as_str())
            && to["projectPath"].as_str() == Some(owner.owner_id.as_str())
    }) && (memory.level != owner.level || memory.owner_id != owner.owner_id)
}

/// Whether undoing a run can restore `to` onto the memory: in place, or, for
/// a memory the run moved away from `owner`, back to `owner`.
fn run_restorable(memory: &MemoryRow, to: Option<&Value>, owner: &OwnerRef) -> bool {
    match to {
        Some(row) if returns_to(memory, to, owner) => restorable_fields(row),
        _ => restorable(memory, to),
    }
}

type RestoreColumns = Vec<(&'static str, rusqlite::types::Value)>;

/// Use the same values to test for a change and to write the restored row.
fn restore_columns(before: &Value, to: &Value) -> RestoreColumns {
    use rusqlite::types::Value as Sql;
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::to_owned)
            .map_or(Sql::Null, Sql::Text)
    };
    let number = |value: Option<i64>| value.map_or(Sql::Null, Sql::Integer);
    let (flag, importance) = restored_scores(to, before["safetyCritical"].as_i64());
    let mut columns = vec![
        ("origin_category", text(&to["category"])),
        ("category", text(&to["categoryId"])),
        ("importance", number(importance)),
        (
            "scope",
            Sql::Text(to["scope"].as_str().unwrap_or("project").to_owned()),
        ),
        ("status", text(&to["status"])),
        ("expires_at", number(to["expiresAt"].as_i64())),
        (
            "superseded_by_memory_id",
            number(to["supersededByMemoryId"].as_i64()),
        ),
        ("merged_from", text(&to["mergedFrom"])),
        ("metadata_json", text(&to["metadataJson"])),
        ("source_session_id", text(&to["sourceSessionId"])),
        ("source_type", text(&to["sourceType"])),
        ("safety_critical", number(flag)),
    ];
    // Older history can omit fields it did not record; leave them as they are.
    for (column, field) in [("level", "level"), ("owner_id", "projectPath")] {
        if to[field].is_string() {
            columns.push((column, text(&to[field])));
        }
    }
    if let Some(classified) = to.get("classifiedAt") {
        columns.push(("classified_at", number(classified.as_i64())));
    }
    // What was found out about a text comes back with that text. If the text
    // stays the same, a check made since the change still holds.
    if to["content"].is_string() && to["content"] != before["content"] {
        if let Some(shareable) = to["shareable"].as_i64() {
            columns.push(("shareable", Sql::Integer(shareable)));
        }
        if to["verificationStatus"].is_string() {
            columns.push(("verification_status", text(&to["verificationStatus"])));
            columns.push(("verified_at", number(to["verifiedAt"].as_i64())));
        }
    }
    columns
}

fn restore_changes_row(
    conn: &Connection,
    memory: &MemoryRow,
    to: Option<&Value>,
    columns: &RestoreColumns,
) -> rusqlite::Result<bool> {
    use crate::context_migrations::replica_schema::{shared_metadata, MEMORIES};
    let Some(to) = to else {
        return Ok(memory.status != "archived" || memory.superseded_by_memory_id.is_some());
    };
    if to["content"]
        .as_str()
        .is_some_and(|text| text != memory.content)
    {
        return Ok(true);
    }
    let changed = columns
        .iter()
        .enumerate()
        .filter(|(_, (column, _))| MEMORIES.replicated.contains(column))
        .map(|(index, (column, _))| {
            let param = format!("?{}", index + 2);
            if *column == "metadata_json" {
                format!(
                    "{} IS NOT {}",
                    shared_metadata(column),
                    shared_metadata(&param)
                )
            } else {
                format!("{column} IS NOT {param}")
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    conn.query_row(
        &format!("SELECT {changed} FROM memories WHERE id = ?1"),
        rusqlite::params_from_iter(
            std::iter::once(&rusqlite::types::Value::Integer(memory.id))
                .chain(columns.iter().map(|(_, value)| value)),
        ),
        |r| r.get(0),
    )
}

/// Predict the revision an undo preview displays; a valid no-op keeps its revision.
pub fn undo_revision(
    conn: &Connection,
    memory: &MemoryRow,
    to: Option<&Value>,
) -> rusqlite::Result<i64> {
    let Some(before) = history_snapshot(conn, memory.id)? else {
        return Ok(memory.revision);
    };
    let columns = to.map_or_else(Vec::new, |to| restore_columns(&before, to));
    Ok(if restore_changes_row(conn, memory, to, &columns)? {
        next_person(memory.revision)
    } else {
        memory.revision
    })
}

/// Write `to` back onto the memory: the row as it was before a change, or,
/// for a memory the change created, the memory archived. The revision is
/// advanced by the caller. Successor links follow the restored row.
fn restore_row(
    tx: &Transaction,
    memory: &MemoryRow,
    to: Option<&Value>,
    new_revision: i64,
    mut columns: RestoreColumns,
) -> Result<(), PersonError> {
    let now = now_ms();
    let Some(to) = to else {
        carry_evidence(tx, memory.id, memory.revision, new_revision)?;
        tx.execute(
            "UPDATE memories SET status = 'archived', superseded_by_memory_id = NULL, updated_at = ?2
              WHERE id = ?1",
            params![memory.id, now],
        )?;
        tx.execute(
            "DELETE FROM memory_successor_links WHERE source_id = ?1",
            params![memory.id],
        )?;
        clear_derived(tx, memory.id)?;
        return Ok(());
    };
    let content = to["content"].as_str().unwrap_or(&memory.content);
    let hash = normalized_hash(content);
    if content != memory.content {
        // The old text goes back together with its category: another live
        // memory may hold the old text in the category this one has now,
        // and live rows are unique per category and text on every write.
        let category = to["categoryId"].as_str().zip(to["category"].as_str());
        update_text_and_category(tx, memory.id, content, &hash, category)?;
    }
    if let Some(from) = to["revision"].as_i64() {
        // Evidence is kept per revision: restoring a text brings back the
        // evidence recorded for it, now at the new revision.
        carry_evidence(tx, memory.id, from, new_revision)?;
    }
    let superseded = to["supersededByMemoryId"].as_i64();
    columns.push(("updated_at", now.into()));
    let sets = columns
        .iter()
        .enumerate()
        .map(|(index, (column, _))| format!("{column} = ?{}", index + 2))
        .collect::<Vec<_>>()
        .join(", ");
    tx.execute(
        &format!("UPDATE memories SET {sets} WHERE id = ?1"),
        rusqlite::params_from_iter(
            std::iter::once(memory.id.into()).chain(columns.into_iter().map(|(_, value)| value)),
        ),
    )?;
    if superseded == memory.superseded_by_memory_id {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM memory_successor_links WHERE source_id = ?1",
        params![memory.id],
    )?;
    if let Some(successor) = superseded {
        tx.execute(
            "INSERT OR IGNORE INTO memory_successor_links(source_id, successor_id, decision_key)
             VALUES (?1, ?2, ?3)",
            params![
                memory.id,
                successor,
                format!("person-restore:{}", memory.id)
            ],
        )?;
    }
    Ok(())
}

/// The rows a restore changed, before and after, index for index, and their
/// ids: what its history decision records.
type RestoredRows = (Vec<Option<Value>>, Vec<Option<Value>>, Vec<i64>);

struct RestoreRow<'a> {
    memory: MemoryRow,
    before: Value,
    to: Option<&'a Value>,
    columns: RestoreColumns,
}

/// Prepare the targets that will actually change. With `run`, a target a
/// dreamer run moved away from `owner` may come back to it
/// ([`run_restorable`]); without it every target must be the owner's.
fn prepare_restores<'a>(
    tx: &Transaction,
    owner: &OwnerRef,
    targets: &'a [(Target, Option<Value>)],
    run: bool,
) -> Result<Vec<RestoreRow<'a>>, PersonError> {
    let mut rows = Vec::new();
    for (target, to) in targets {
        let memory = if run {
            let memory = get_memory(tx, target.id)?.ok_or(PersonError::Stale)?;
            let at_owner = memory.level == owner.level && memory.owner_id == owner.owner_id;
            if memory.revision != target.revision
                || !(at_owner || returns_to(&memory, to.as_ref(), owner))
                || !run_restorable(&memory, to.as_ref(), owner)
            {
                return Err(PersonError::Stale);
            }
            memory
        } else {
            let memory = checked(tx, owner, *target)?;
            if !restorable(&memory, to.as_ref()) {
                return Err(PersonError::Stale);
            }
            memory
        };
        let before = snapshot(tx, target.id)?;
        let to = to.as_ref();
        let columns = to.map_or_else(Vec::new, |to| restore_columns(&before, to));
        if restore_changes_row(tx, &memory, to, &columns)? {
            rows.push(RestoreRow {
                memory,
                before,
                to,
                columns,
            });
        }
    }
    Ok(rows)
}

fn restore_all(
    tx: &Transaction,
    owner: &OwnerRef,
    targets: Vec<RestoreRow<'_>>,
) -> Result<RestoredRows, PersonError> {
    // A successor link is captured on the successor, not its source. Reserve
    // every target before restoring any links, so one restored row can't
    // change another target's revision ahead of its own restore.
    let revisions = targets
        .iter()
        .map(|row| {
            bump(
                tx,
                Target {
                    id: row.memory.id,
                    revision: row.memory.revision,
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (mut before, mut after, mut ids) = (Vec::new(), Vec::new(), Vec::new());
    for (
        RestoreRow {
            memory,
            before: old,
            to,
            columns,
        },
        revision,
    ) in targets.into_iter().zip(revisions)
    {
        let plan = restored(&memory, to);
        if plan.live
            && live_duplicate(tx, owner, &plan.category_id, &plan.hash, memory.id)?.is_some()
        {
            return Err(PersonError::Duplicate);
        }
        // The shown text goes away from here, or the memory itself does.
        let stays = plan.live
            && to.is_none_or(|to| {
                let same = |field: &str, now: &str| to[field].as_str().is_none_or(|to| to == now);
                (same("content", &memory.content) || plan.hash == memory.normalized_hash)
                    && same("categoryId", &memory.category_id)
                    && same("level", &memory.level)
                    && same("projectPath", &memory.owner_id)
            });
        if memory.is_mutable() && !stays {
            let successor = if plan.live {
                Some(memory.id)
            } else {
                to.and_then(|to| to["supersededByMemoryId"].as_i64())
            };
            super::archive_copies(tx, memory.id, true, successor)?;
        }
        restore_row(tx, &memory, to, revision, columns)?;
        before.push(Some(old));
        after.push(Some(snapshot(tx, memory.id)?));
        ids.push(memory.id);
    }
    Ok((before, after, ids))
}

/// Undo one history entry of a memory: put back the row as it was before
/// `entry`. A no-op returns null instead of a history decision.
pub fn undo(
    conn: &mut Connection,
    owner: &OwnerRef,
    target: Target,
    entry: &Entry,
) -> Result<Value, PersonError> {
    let tx = immediate(conn)?;
    let targets = [(target, entry.before.clone())];
    let rows = prepare_restores(&tx, owner, &targets, false)?;
    if rows.is_empty() {
        return Ok(Value::Null);
    }
    let (before, after, ids) = restore_all(&tx, owner, rows)?;
    let decision = record(
        &tx,
        owner,
        "undo",
        &format!("undo:{}", entry.key),
        &before,
        &after,
        &ids,
        json!({"restoredDecisionKey": entry.key, "revision": entry.after["revision"]}),
    )?;
    tx.commit()?;
    Ok(decision)
}

/// Why undoing a dreamer run leaves a memory as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftAlone {
    /// Something changed the memory again after the run.
    ChangedAfter,
    /// The memory was deleted.
    Deleted,
    /// It belongs to another owner now.
    Moved,
    /// Its row before the run would repeat a live memory of the owner.
    Duplicate,
}

/// What undoing a run does: the memories it puts back, each at its current
/// revision with the row it held before the run, the mappings it puts back,
/// and the memories it leaves.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunUndo {
    pub restore: Vec<(Target, Option<Value>)>,
    pub mappings: Vec<MappingUndo>,
    pub left: Vec<(i64, LeftAlone)>,
}

/// A memory's mapping that undoing a run puts back. A mapping is not part of
/// the memory's row, so it keeps no history entry of its own: the run's
/// journal holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappingUndo {
    pub id: i64,
    /// The mapping the run left, which must still be in place.
    pub from: Vec<MappingRow>,
    /// The mapping before the run; empty when the memory had none.
    pub to: Vec<MappingRow>,
}

/// Plan undoing every memory change dreamer run `run` made. A memory the
/// run changed several times goes back to its row before the first change,
/// and only while it still holds what the last change wrote.
pub fn plan_run_undo(conn: &Connection, owner: &OwnerRef, run: i64) -> rusqlite::Result<RunUndo> {
    let decisions: Vec<Option<String>> = conn
        .prepare(
            "SELECT before_json FROM memory_journal
              WHERE decision_key >= ?1 AND decision_key < ?2 ORDER BY applied_at, id",
        )?
        .query_map(
            params![format!("dream-run:{run}:"), format!("dream-run:{run};")],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    // Each memory's row before the run's first change and after its last,
    // and the same for its mapping.
    let mut changed: std::collections::BTreeMap<i64, (Value, Value)> = Default::default();
    let mut mapped: std::collections::BTreeMap<i64, (Vec<MappingRow>, Vec<MappingRow>)> =
        Default::default();
    for decision in decisions.iter().flatten() {
        let Ok(decision) = serde_json::from_str::<Value>(decision) else {
            continue;
        };
        for mapping in decision["mappings"].as_array().into_iter().flatten() {
            let (Some(id), Some(before), Some(after)) = (
                mapping["memoryId"].as_i64(),
                mapping_of_json(&mapping["before"]),
                mapping_of_json(&mapping["after"]),
            ) else {
                continue;
            };
            mapped
                .entry(id)
                .and_modify(|(_, last)| *last = after.clone())
                .or_insert((before, after));
        }
        for row in decision["rows"].as_array().into_iter().flatten() {
            let (before, after) = (&row["before"], &row["after"]);
            let Some(id) = row["memoryId"].as_i64() else {
                continue;
            };
            if after.is_null() || before == after {
                continue;
            }
            changed
                .entry(id)
                .and_modify(|(_, last)| *last = after.clone())
                .or_insert_with(|| (before.clone(), after.clone()));
        }
    }
    let mut plan = RunUndo::default();
    for (id, (first, last)) in changed {
        let memory = get_memory(conn, id)?;
        let Some(memory) = memory.filter(|_| last["deleted"].is_null()) else {
            plan.left.push((id, LeftAlone::Deleted));
            continue;
        };
        // The memory must still be where the run left it: with the owner,
        // or, for a run that moved it, at the level and owner its last
        // change gave it.
        let left_level = last["level"].as_str().unwrap_or(&owner.level);
        let left_owner = last["projectPath"].as_str().unwrap_or(&owner.owner_id);
        if memory.level != left_level || memory.owner_id != left_owner {
            plan.left.push((id, LeftAlone::Moved));
            continue;
        }
        let to = (!first.is_null()).then_some(first);
        if last["revision"].as_i64() != Some(memory.revision)
            || !run_restorable(&memory, to.as_ref(), owner)
        {
            plan.left.push((id, LeftAlone::ChangedAfter));
            continue;
        }
        let restored = restored(&memory, to.as_ref());
        if restored.live
            && live_duplicate(conn, owner, &restored.category_id, &restored.hash, id)?.is_some()
        {
            plan.left.push((id, LeftAlone::Duplicate));
            continue;
        }
        plan.restore.push((
            Target {
                id,
                revision: memory.revision,
            },
            to,
        ));
    }
    for (id, (first, last)) in mapped {
        let Some(memory) = get_memory(conn, id)? else {
            plan.left.push((id, LeftAlone::Deleted));
            continue;
        };
        if memory.level != owner.level || memory.owner_id != owner.owner_id {
            plan.left.push((id, LeftAlone::Moved));
            continue;
        }
        // Verify checking the files later is not a change; a different
        // file or origin, or a text edit that cleared the mapping, is.
        if !same_mapping(&mapping_rows(conn, id)?, &last) {
            plan.left.push((id, LeftAlone::ChangedAfter));
            continue;
        }
        plan.mappings.push(MappingUndo {
            id,
            from: last,
            to: first,
        });
    }
    Ok(plan)
}

/// Undo a dreamer run's changes as `plan` lists them, as one decision. A no-op
/// returns null instead of a history decision.
pub fn undo_run(
    conn: &mut Connection,
    owner: &OwnerRef,
    run: i64,
    plan: &RunUndo,
) -> Result<Value, PersonError> {
    let tx = immediate(conn)?;
    let rows = prepare_restores(&tx, owner, &plan.restore, true)?;
    let row_targets: std::collections::BTreeSet<_> = rows.iter().map(|row| row.memory.id).collect();
    // Reserve mapping-only revisions before restoring rows: a row restore
    // can capture a link change on one of these memories too.
    let mut mappings = Vec::new();
    for mapping in &plan.mappings {
        let memory = get_memory(&tx, mapping.id)?.ok_or(PersonError::Stale)?;
        let current = mapping_rows(&tx, mapping.id)?;
        if memory.level != owner.level
            || memory.owner_id != owner.owner_id
            || !same_mapping(&current, &mapping.from)
        {
            return Err(PersonError::Stale);
        }
        if current == mapping.to {
            continue;
        }
        if !row_targets.contains(&mapping.id) {
            let revision = bump(
                &tx,
                Target {
                    id: memory.id,
                    revision: memory.revision,
                },
            )?;
            carry_evidence(&tx, memory.id, memory.revision, revision)?;
        }
        mappings.push((mapping, current));
    }
    if rows.is_empty() && mappings.is_empty() {
        return Ok(Value::Null);
    }
    let (before, after, ids) = restore_all(&tx, owner, rows)?;
    let mut evidence = json!({"runId": run});
    if !mappings.is_empty() {
        let mut restored = Vec::new();
        for (mapping, undone) in mappings {
            put_mapping(&tx, mapping.id, &mapping.to)?;
            restored.push(json!({
                "memoryId": mapping.id,
                "before": mapping_json(&undone),
                "after": mapping_json(&mapping.to),
            }));
        }
        evidence["mappings"] = Value::Array(restored);
    }
    let decision = record(
        &tx,
        owner,
        "undo_run",
        &format!("undo:dream-run:{run}"),
        &before,
        &after,
        &ids,
        evidence,
    )?;
    tx.commit()?;
    Ok(decision)
}

/// A pending observation about the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    pub id: i64,
    pub content: String,
    pub session: String,
    pub project: Option<String>,
}

/// The observations among `ids` no review has taken yet.
pub fn pending_observations(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Vec<Observation>> {
    let mut found = Vec::new();
    for id in ids {
        let row = conn
            .query_row(
                "SELECT id, content, session_id, project_id FROM memory_observations
                  WHERE id = ?1 AND consumed_at IS NULL",
                params![id],
                |row| {
                    Ok(Observation {
                        id: row.get(0)?,
                        content: row.get(1)?,
                        session: row.get(2)?,
                        project: row.get(3)?,
                    })
                },
            )
            .optional()?;
        found.extend(row);
    }
    Ok(found)
}

/// The global level: the person's own memories, owned by `self`.
pub fn global() -> OwnerRef {
    OwnerRef {
        level: "global".into(),
        owner_id: "self".into(),
    }
}

/// Promote a pending observation to a global memory under `category` (the
/// profile category id and its tag). The observation leaves the review queue
/// in the same transaction. Returns the new memory's id.
pub fn promote(
    conn: &mut Connection,
    observation: i64,
    category: (&str, &str),
) -> Result<i64, PersonError> {
    let tx = immediate(conn)?;
    let found = pending_observations(&tx, &[observation])?;
    let Some(observation) = found.into_iter().next() else {
        return Err(PersonError::Stale);
    };
    let owner = global();
    let (category_id, tag) = category;
    let hash = normalized_hash(&observation.content);
    if live_duplicate(&tx, &owner, category_id, &hash, 0)?.is_some() {
        return Err(PersonError::Duplicate);
    }
    let row = crate::memory_levels::NewRow {
        level: owner.level.clone(),
        owner_id: owner.owner_id.clone(),
        category_id: category_id.to_owned(),
        origin_profile: None,
        source_ordinals_json: None,
        // The person's own promotion from the apps names a category but no
        // profile, so there is no category default to take.
        expiry: crate::memory_levels::Expiry::Never,
    };
    let memory = insert_memory(
        &tx,
        &row,
        observation.project.as_deref().unwrap_or(""),
        tag,
        &observation.content,
        &observation.session,
        WRITER,
        None,
    )?;
    let shared = crate::shared_changes::installed(&tx)?;
    tx.execute(
        "UPDATE memory_observations SET consumed_at = ?2,
          revision = CASE WHEN ?3 THEN (((revision >> 16) + 1) << 16) | MIN((revision & 65535) + 1, 65535)
                     ELSE revision END WHERE id = ?1",
        params![observation.id, now_ms(), shared],
    )?;
    let after = snapshot(&tx, memory.id)?;
    record(
        &tx,
        &owner,
        "promote",
        "person_promote",
        &[None],
        &[Some(after)],
        &[memory.id],
        json!({"observationId": observation.id}),
    )?;
    tx.commit()?;
    Ok(memory.id)
}

/// Take pending observations out of the review queue without a memory.
/// Returns how many left it.
pub fn dismiss_observations(conn: &mut Connection, ids: &[i64]) -> rusqlite::Result<usize> {
    let tx = immediate(conn)?;
    let now = now_ms();
    let shared = crate::shared_changes::installed(&tx)?;
    let mut dismissed = 0;
    for id in ids {
        dismissed += tx.execute(
            "UPDATE memory_observations SET consumed_at = ?2,
              revision = CASE WHEN ?3 THEN (((revision >> 16) + 1) << 16) | MIN((revision & 65535) + 1, 65535)
                         ELSE revision END WHERE id = ?1 AND consumed_at IS NULL",
            params![id, now, shared],
        )?;
    }
    tx.commit()?;
    Ok(dismissed)
}
