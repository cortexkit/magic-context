//! Agent memory writes on `mc.db`: a save, and an update, archive or
//! merge. They began as the TypeScript applier's agent path
//! (`features/magic-context/memory/lifecycle-applier.ts`): each write keeps
//! the memory's revision, its undo history, the decision receipt and the
//! journal entry. Writes don't touch any session's prompt: every session that
//! shows the memory sees the change on its next prompt rebuild. Each runs in
//! one `BEGIN IMMEDIATE`
//! transaction, so it lands whole or not at all.
//!
//! A memory row carries its level and owner, the profile category id it is
//! filed under (`category`), and the tag it was written under
//! (`origin_category`). Writers name memories by tag, as the tools and the
//! summarizer do; duplicates are found by category id, so two tags that map
//! to one category share their texts.
//!
//! Embeddings are not computed here: a changed memory's vector is deleted,
//! and the embedding upkeep computes the new one.

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde_json::{json, Map, Value};

use crate::memory_levels::Owner;

/// The metadata key holding the revision a verify run last decided.
pub const CHECKED_REVISION_KEY: &str = "dreamerCheckedRevision";
/// The metadata key holding the revision a model called no code fact.
pub const NOT_CODE_KEY: &str = "dreamerNotCode";

/// The metadata key that holds a confirmation's evidence.
pub const STORED_KEY: &str = "dreamerVerifiedSpans";

/// The metadata key that keeps the end a memory had before the keeper gave it
/// a dated one, so that a later condition without a date can put it back.
pub const PRIOR_EXPIRY: &str = "until_prior_expires_at";

#[path = "memory_writes_person.rs"]
pub mod person;
#[path = "memory_restore.rs"]
pub mod restore;

/// Whether JavaScript's `\s` matches `ch`. It differs from
/// `char::is_whitespace` in two code points: U+FEFF counts here and U+0085
/// does not.
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// The duplicate key of a memory's text: MD5 of the lowercased text with
/// whitespace runs collapsed, as the TypeScript plugin computes it.
pub fn normalized_hash(content: &str) -> String {
    let normalized = content
        .to_lowercase()
        .split(is_js_whitespace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!("{:032x}", md5::compute(normalized.as_bytes()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRow {
    pub id: i64,
    pub level: String,
    pub owner_id: String,
    /// The profile category id the memory is filed under.
    pub category_id: String,
    /// The tag the memory was written under.
    pub category: String,
    pub content: String,
    pub normalized_hash: String,
    pub status: String,
    pub verification_status: String,
    pub superseded_by_memory_id: Option<i64>,
    pub revision: i64,
    pub seen_count: i64,
    pub retrieval_count: i64,
    pub merged_from: Option<String>,
    pub metadata_json: Option<String>,
    pub updated_at: i64,
}

impl MemoryRow {
    /// A project memory of `project`.
    pub fn is_project_owned_by(&self, project: &str) -> bool {
        self.level == "project" && self.owner_id == project
    }

    /// Active or permanent, and not replaced by another memory.
    pub fn is_mutable(&self) -> bool {
        matches!(self.status.as_str(), "active" | "permanent")
            && self.superseded_by_memory_id.is_none()
    }
}

const ROW_COLUMNS: &str = "id, level, owner_id, category, origin_category, content, normalized_hash,
    COALESCE(status, 'active'), COALESCE(verification_status, 'unverified'), superseded_by_memory_id,
    revision, COALESCE(seen_count, 1), COALESCE(retrieval_count, 0), merged_from, metadata_json, updated_at";

fn row(row: &Row) -> rusqlite::Result<MemoryRow> {
    Ok(MemoryRow {
        id: row.get(0)?,
        level: row.get(1)?,
        owner_id: row.get(2)?,
        category_id: row.get(3)?,
        category: row.get(4)?,
        content: row.get(5)?,
        normalized_hash: row.get(6)?,
        status: row.get(7)?,
        verification_status: row.get(8)?,
        superseded_by_memory_id: row.get(9)?,
        revision: row.get(10)?,
        seen_count: row.get(11)?,
        retrieval_count: row.get(12)?,
        merged_from: row.get(13)?,
        metadata_json: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

pub fn get_memory(conn: &Connection, id: i64) -> rusqlite::Result<Option<MemoryRow>> {
    conn.query_row(
        &format!("SELECT {ROW_COLUMNS} FROM memories WHERE id = ?1"),
        params![id],
        row,
    )
    .optional()
}

/// A tool lookup sees a private id in the same way it sees a missing id.
pub fn get_agent_memory(
    conn: &Connection,
    id: i64,
    reader: &crate::memory_profile::visibility::Reader,
) -> rusqlite::Result<Option<MemoryRow>> {
    conn.prepare_cached(&format!(
        "SELECT {ROW_COLUMNS} FROM memories WHERE id = ?1
           AND mc_memory_visible(category, sensitive, ?2)"
    ))?
    .query_row(params![id, reader.sql_arg()], row)
    .optional()
}

/// The lowest importance a safety-critical memory may hold. These are rules
/// whose violation can't be taken back, and they work only while they stay
/// in the memory block, which drops low importance first when it is over
/// budget. Every writer that sets importance keeps a safety-critical memory
/// at or above this.
pub const SAFETY_CRITICAL_MIN_IMPORTANCE: i64 = 80;

/// The SQL text of [`PERSON_WRITTEN`], in a macro so that [`PROTECTED`] is
/// built from the same text.
macro_rules! person_written {
    () => {
        concat!("m.source_type = 'person' OR ", crate::keeper_protect::person_edit!(),
        // Verify and curate also protect a row the person explicitly undid.
        "
    OR EXISTS(SELECT 1 FROM memory_history h JOIN memory_journal j ON j.decision_key = h.decision_key
               WHERE h.memory_id = m.id AND j.operation IN ('person_undo', 'person_undo_run'))")
    };
}

/// Whether the person wrote or edited a memory row, as SQL over `memories m`.
/// The person's own writes record their journal operation as
/// `person_<what>`, and a memory the person created from the apps names
/// `person` as its source.
pub const PERSON_WRITTEN: &str = concat!("(", person_written!(), ")");

/// Whether a memory row is protected from the dreamer's archives and merges,
/// as SQL over `memories m`: safety-critical, permanent, a policy, or written
/// or edited by the person ([`PERSON_WRITTEN`]).
pub const PROTECTED: &str = concat!(
    "(COALESCE(m.safety_critical, 0) = 1 OR m.status = 'permanent'
    OR m.authority = 'policy' OR ",
    person_written!(),
    ")"
);

/// The memory of `owner` filed under `category_id` with this text. A live
/// row comes first: archived history rows may repeat a text, live ones never
/// do.
pub fn memory_by_hash_at(
    conn: &Connection,
    owner: &Owner,
    category_id: &str,
    hash: &str,
) -> rusqlite::Result<Option<MemoryRow>> {
    memory_by_hash_as(conn, owner, category_id, hash, None)
}

pub fn memory_by_hash_as(
    conn: &Connection,
    owner: &Owner,
    category_id: &str,
    hash: &str,
    reader: Option<&crate::memory_profile::visibility::Reader>,
) -> rusqlite::Result<Option<MemoryRow>> {
    let visibility = reader.map_or("", |_| "AND mc_memory_visible(category, sensitive, ?5)");
    let chain = reader.map(crate::memory_profile::visibility::Reader::sql_arg);
    let binds: [&dyn rusqlite::ToSql; 5] = [&owner.kind, &owner.id, &category_id, &hash, &chain];
    conn.prepare_cached(&format!(
        "SELECT {ROW_COLUMNS} FROM memories
          WHERE level = ?1 AND owner_id = ?2 AND category = ?3 AND normalized_hash = ?4 {visibility}
          ORDER BY COALESCE(status, 'active') NOT IN ('active', 'permanent'), id LIMIT 1"
    ))?
    .query_row(&binds[..if chain.is_some() { 5 } else { 4 }], row)
    .optional()
}

// The fact index puts category before hash. Seek to the next category at
// each step, then probe its full key instead of walking every memory row.
const CROSS_CATEGORY_LOOKUP: &str = "WITH RECURSIVE categories(category) AS (
    SELECT (SELECT MIN(category) FROM memories INDEXED BY idx_memories_fact WHERE level = ?1 AND owner_id = ?2)
    UNION ALL
    SELECT (SELECT MIN(category) FROM memories INDEXED BY idx_memories_fact
             WHERE level = ?1 AND owner_id = ?2 AND category > categories.category)
      FROM categories WHERE category IS NOT NULL
)
SELECT m.id FROM categories c CROSS JOIN memories m INDEXED BY idx_memories_fact
 WHERE m.level = ?1 AND m.owner_id = ?2 AND m.category = c.category AND c.category <> ?3
   AND m.normalized_hash = ?4 AND m.content = ?5 AND m.status != 'archived' ORDER BY m.id LIMIT 1";

/// A live memory of `owner` in another category with exactly this text.
fn cross_category_match(
    tx: &Transaction,
    owner: &Owner,
    category_id: &str,
    hash: &str,
    content: &str,
    reader: Option<&crate::memory_profile::visibility::Reader>,
) -> rusqlite::Result<Option<i64>> {
    if let Some(reader) = reader {
        let query = CROSS_CATEGORY_LOOKUP.replace(
            " ORDER BY m.id",
            " AND mc_memory_visible(m.category, m.sensitive, ?6) ORDER BY m.id",
        );
        return tx
            .query_row(
                &query,
                params![
                    owner.kind,
                    owner.id,
                    category_id,
                    hash,
                    content,
                    reader.sql_arg()
                ],
                |row| row.get(0),
            )
            .optional();
    }
    tx.query_row(
        CROSS_CATEGORY_LOOKUP,
        params![owner.kind, owner.id, category_id, hash, content],
        |row| row.get(0),
    )
    .optional()
}

pub(crate) const TEXT_ALREADY_STORED: &str = "not saved: this text is already stored";

fn agent_key_conflict(error: rusqlite::Error, has_reader: bool) -> rusqlite::Error {
    if has_reader
        && matches!(&error, rusqlite::Error::SqliteFailure(code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
    {
        // A readable collision has already been checked. The unique index
        // can still refuse a collision the caller could not look up.
        crate::memory_levels::refuse(TEXT_ALREADY_STORED)
    } else {
        error
    }
}

/// A derived row keeps every source's sensitivity, including when a source
/// survives the rewrite. Run before recording the new row in undo history.
pub fn inherit_sensitivity(
    tx: &Transaction<'_>,
    target: i64,
    sources: &[i64],
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE memories SET sensitive = 1 WHERE id = ?1 AND sensitive = 0 AND EXISTS (
           SELECT 1 FROM memories WHERE id IN (SELECT value FROM json_each(?2)) AND sensitive = 1
         )",
        params![
            target,
            serde_json::to_string(sources).expect("ids serialize")
        ],
    )?;
    Ok(())
}

/// Give `target`, the memory that merging or replacing `sources` leaves, the
/// safety assessment it inherits: safety-critical when any source is, not
/// critical only when every source was assessed so, and unknown otherwise. A
/// safety-critical one keeps at least [`SAFETY_CRITICAL_MIN_IMPORTANCE`]; any
/// other keeps its own importance. `target` may be one of `sources`. Run
/// before recording it in undo history.
pub fn inherit_safety(tx: &Transaction<'_>, target: i64, sources: &[i64]) -> rusqlite::Result<()> {
    let mut flags: Vec<Option<i64>> = Vec::new();
    for id in sources {
        flags.push(tx.query_row(
            "SELECT safety_critical FROM memories WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?);
    }
    let flag = if flags.contains(&Some(1)) {
        Some(1)
    } else if !flags.is_empty() && flags.iter().all(|flag| *flag == Some(0)) {
        Some(0)
    } else {
        None
    };
    tx.execute(
        "UPDATE memories SET safety_critical = ?2,
                importance = CASE WHEN ?2 = 1 THEN MAX(COALESCE(importance, 50), ?3) ELSE importance END
          WHERE id = ?1",
        params![target, flag, SAFETY_CRITICAL_MIN_IMPORTANCE],
    )?;
    Ok(())
}

pub fn background_category_allowed(
    tx: &Transaction<'_>,
    sources: &[i64],
    category: &str,
) -> rusqlite::Result<bool> {
    let mut statement = tx.prepare_cached(
        "SELECT category, sensitive FROM memories WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = statement.query([serde_json::to_string(sources).expect("ids serialize")])?;
    while let Some(row) = rows.next()? {
        let prior: String = row.get(0)?;
        if !crate::memory_profile::visibility::background_move_allowed(
            &prior,
            row.get(1)?,
            category,
        ) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
#[test]
fn a_missing_cross_category_hash_does_not_scan_the_owners_memories() {
    use rusqlite::StatementStatus;

    let conn = crate::context_db::ContextDb::fresh_in_memory();
    conn.execute_batch("WITH RECURSIVE numbers(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM numbers WHERE n < 48000)
        INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
                              first_seen_at, created_at, updated_at, last_seen_at)
        SELECT 'project', 'p', 'test:' || (n % 5), 'NAMING', 'text-' || n, 'hash-' || n, 1, 1, 1, 1 FROM numbers").unwrap();
    let bindings = params!["project", "p", "test:0", "missing-hash", "missing text"];
    let plan: Vec<String> = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {CROSS_CATEGORY_LOOKUP}"))
        .unwrap()
        .query_map(bindings, |row| row.get(3))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut query = conn.prepare(CROSS_CATEGORY_LOOKUP).unwrap();
    assert_eq!(
        query
            .query_row(bindings, |row| row.get::<_, i64>(0))
            .optional()
            .unwrap(),
        None
    );
    let work = query.get_status(StatementStatus::VmStep);
    assert!(
        work < 1_000,
        "{work} VM steps for a missing hash; {plan:#?}"
    );
    assert!(
        plan.iter()
            .any(|line| line.contains("category=? AND normalized_hash=?")),
        "{plan:#?}"
    );
}

fn project_owner(project: &str) -> Owner {
    Owner {
        kind: "project".into(),
        id: project.to_owned(),
    }
}

/// The memory row as undo history stores it: the shared field set, or
/// nothing when the row holds a value history cannot restore.
pub fn history_snapshot(conn: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    const TEXT: [&str; 12] = [
        "projectPath",
        "level",
        "category",
        "categoryId",
        "content",
        "normalizedHash",
        "scope",
        "sourceSessionId",
        "sourceType",
        "status",
        "verificationStatus",
        "mergedFrom",
    ];
    const NULLABLE: [&str; 11] = [
        "importance",
        "safetyCritical",
        "classifiedAt",
        "sourceSessionId",
        "sourceType",
        "lastRetrievedAt",
        "expiresAt",
        "verifiedAt",
        "supersededByMemoryId",
        "mergedFrom",
        "metadataJson",
    ];
    // `projectPath` and `category` keep the names the plugin's history used:
    // the owner and the tag the memory was written under. `level` and
    // `categoryId` name the rest of where the row sits. `safetyCritical` and
    // `classifiedAt` were added later: a snapshot without them says nothing
    // about the row's classification.
    const FIELDS: [&str; 29] = [
        "id",
        "projectPath",
        "level",
        "revision",
        "category",
        "categoryId",
        "content",
        "normalizedHash",
        "importance",
        "safetyCritical",
        "classifiedAt",
        "scope",
        "shareable",
        "sourceSessionId",
        "sourceType",
        "seenCount",
        "retrievalCount",
        "firstSeenAt",
        "createdAt",
        "updatedAt",
        "lastSeenAt",
        "lastRetrievedAt",
        "status",
        "expiresAt",
        "verificationStatus",
        "verifiedAt",
        "supersededByMemoryId",
        "mergedFrom",
        "metadataJson",
    ];
    let snake = |field: &str| match field {
        "projectPath" => "owner_id".to_owned(),
        "category" => "origin_category".to_owned(),
        "categoryId" => "category".to_owned(),
        _ => field
            .chars()
            .flat_map(|ch| {
                if ch.is_ascii_uppercase() {
                    vec!['_', ch.to_ascii_lowercase()]
                } else {
                    vec![ch]
                }
            })
            .collect::<String>(),
    };
    let mut statement = conn.prepare_cached("SELECT * FROM memories WHERE id = ?1")?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let values: Option<Vec<rusqlite::types::Value>> = statement
        .query_row(params![id], |row| {
            (0..names.len()).map(|index| row.get(index)).collect()
        })
        .optional()?;
    let Some(values) = values else {
        return Ok(None);
    };
    let mut snapshot = Map::new();
    for field in FIELDS {
        let column = snake(field);
        let value = names
            .iter()
            .position(|name| *name == column)
            .map(|index| &values[index]);
        let json = match value {
            Some(rusqlite::types::Value::Null) if field == "status" => json!("active"),
            None | Some(rusqlite::types::Value::Null) if NULLABLE.contains(&field) => Value::Null,
            Some(rusqlite::types::Value::Integer(number)) if !TEXT.contains(&field) => {
                json!(number)
            }
            Some(rusqlite::types::Value::Text(text))
                if TEXT.contains(&field) || field == "metadataJson" =>
            {
                json!(text)
            }
            _ => return Ok(None),
        };
        snapshot.insert(field.to_owned(), json);
    }
    let valid = snapshot["id"].as_i64() > Some(0)
        && snapshot["revision"].as_i64() > Some(0)
        // A row may be filed under any profile's tag or an older name, so
        // only the tag's form is checked, not which profile declares it.
        && crate::memory_profile::is_category_tag(snapshot["category"].as_str().unwrap_or(""))
        && ["active", "permanent", "archived"].contains(&snapshot["status"].as_str().unwrap_or(""))
        && ["project", "ecosystem", "universe"].contains(&snapshot["scope"].as_str().unwrap_or(""))
        && [Some(0), Some(1)].contains(&snapshot["shareable"].as_i64());
    Ok(valid.then_some(Value::Object(snapshot)))
}

/// Recursively key-sorted JSON, the bytes both writers persist.
pub fn history_json(value: &Value) -> String {
    // serde_json's map keeps keys sorted, so plain serialization sorts them.
    serde_json::to_string(value).unwrap_or_default()
}

/// What a write did, as the decision receipt records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub applied: bool,
    pub reason: String,
    pub memory_id: Option<i64>,
    pub inserted: bool,
    pub superseded_ids: Vec<i64>,
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// A fresh decision key, unique per write.
pub fn decision_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "ck-mc:{}:{}:{}",
        std::process::id(),
        now_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn record_receipt(
    tx: &Transaction,
    key: &str,
    project: &str,
    operation: &str,
    receipt_json: &Value,
    applied: bool,
) -> rusqlite::Result<()> {
    let json = receipt_json.to_string();
    let now = now_ms();
    tx.execute(
        "INSERT INTO memory_decision_receipts(decision_key, project_path, fact_id, receipt_json, resolved_at)
         VALUES (?1, ?2, NULL, ?3, ?4)",
        params![key, project, json, now],
    )?;
    if applied {
        tx.execute(
            "INSERT INTO memory_journal(project_path, decision_key, operation, receipt_json, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![project, key, operation, json, now],
        )?;
    }
    Ok(())
}

pub fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![name],
        |row| row.get(0),
    )
}

/// What a classification, verification, share decision or embedding said
/// about the old text no longer holds for the new one.
pub fn clear_derived(tx: &Transaction, id: i64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE memories SET shareable = 0, classified_at = NULL WHERE id = ?1",
        params![id],
    )?;
    tx.execute(
        "DELETE FROM memory_embeddings WHERE memory_id = ?1",
        params![id],
    )?;
    if table_exists(tx, "memory_verifications")? {
        tx.execute(
            "DELETE FROM memory_verifications WHERE memory_id = ?1",
            params![id],
        )?;
    }
    Ok(())
}

pub fn update_content(
    tx: &Transaction,
    id: i64,
    content: &str,
    hash: &str,
) -> rusqlite::Result<()> {
    update_text_and_category(tx, id, content, hash, None)
}

pub(super) fn update_text_and_category(
    tx: &Transaction,
    id: i64,
    content: &str,
    hash: &str,
    category: Option<(&str, &str)>,
) -> rusqlite::Result<()> {
    let (category_id, tag) = category.unzip();
    // Category and hash are one unique key. SQLite checks it on each write,
    // so neither intermediate key may be written to the row.
    tx.execute(
        &format!("UPDATE memories SET content = ?2, normalized_hash = ?3, updated_at = ?4, shareable = 0,
                classified_at = NULL, mural_cue = NULL, mural_cue_hash = NULL, mural_cue_at = NULL,
                mural_cue_rejection_count = 0,
                category = COALESCE(?5, category), origin_category = COALESCE(?6, origin_category),
                verification_status = CASE WHEN content <> ?2 THEN 'unverified' ELSE verification_status END,
                verified_at = CASE WHEN content <> ?2 THEN NULL ELSE verified_at END,
                verify_result = CASE WHEN content <> ?2 THEN NULL ELSE verify_result END,
                verify_files_json = CASE WHEN content <> ?2 THEN NULL ELSE verify_files_json END,
                verify_commit = CASE WHEN content <> ?2 THEN NULL ELSE verify_commit END,
                metadata_json = CASE WHEN content <> ?2 AND json_valid(metadata_json) THEN
                    json_remove(metadata_json, '$.{STORED_KEY}', '$.dreamerVerifiedAt', '$.dreamerVerifiedCommit',
                        '$.dreamerCheckedAt', '$.{CHECKED_REVISION_KEY}', '$.{NOT_CODE_KEY}')
                    ELSE metadata_json END
          WHERE id = ?1"),
        params![id, content, hash, now_ms(), category_id, tag],
    )?;
    if table_exists(tx, "memory_verifications")? {
        tx.execute(
            "DELETE FROM memory_verifications WHERE memory_id = ?1",
            params![id],
        )?;
    }
    tx.execute(
        "DELETE FROM memory_embeddings WHERE memory_id = ?1",
        params![id],
    )?;
    Ok(())
}

pub fn archive(tx: &Transaction, memory: &MemoryRow, reason: Option<&str>) -> rusqlite::Result<()> {
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        None => tx.execute(
            "UPDATE memories SET status = 'archived', updated_at = ?2 WHERE id = ?1",
            params![memory.id, now_ms()],
        )?,
        Some(reason) => {
            let mut metadata: Map<String, Value> = memory
                .metadata_json
                .as_deref()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default();
            metadata.insert("archive_reason".into(), json!(reason));
            tx.execute(
                "UPDATE memories SET status = 'archived', metadata_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![memory.id, Value::Object(metadata).to_string(), now_ms()],
            )?
        }
    };
    Ok(())
}

/// The copies of a memory's fact that are hidden behind it: saved under other
/// ids, usually on other computers. The next one is shown when this one isn't.
pub(crate) fn hidden_copies(
    conn: &Connection,
    id: i64,
) -> rusqlite::Result<Vec<(i64, Option<String>)>> {
    conn.prepare_cached(
        "SELECT copy.id, d.status FROM replica_derived d
           JOIN memories copy ON copy.id = d.local_id
           JOIN memories m ON m.id = d.survivor
          WHERE d.survivor = ?1 AND copy.id <> m.id
            AND (copy.level, copy.owner_id, copy.category, copy.normalized_hash)
              = (m.level, m.owner_id, m.category, m.normalized_hash)
            AND (d.status IS NULL OR d.status IN ('active', 'permanent'))
          ORDER BY copy.id",
    )?
    .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Before the shown `memory` takes another text or category: archive the
/// copies hidden behind it, with `memory` as their successor. Otherwise the
/// old text would come up again beside the new one. For the person and for
/// agents only, like [`archive_copies`].
pub fn archive_outdated_copies(
    tx: &Transaction,
    memory: &MemoryRow,
    category_id: &str,
    content: &str,
    by_person: bool,
) -> rusqlite::Result<()> {
    let same_text = content == memory.content || normalized_hash(content) == memory.normalized_hash;
    if !memory.is_mutable() || (same_text && category_id == memory.category_id) {
        return Ok(());
    }
    archive_copies(tx, memory.id, by_person, Some(memory.id))
}

/// Archive the copies hidden behind memory `id`, which the person or an agent
/// archives or changes in this transaction. Otherwise the same text would come
/// up again under another id. Each copy's change counts as the same writer's.
/// The copies point to `successor`; without one they keep their own.
/// Nightly work must not call this: its changes are decided id by id.
pub fn archive_copies(
    tx: &Transaction,
    id: i64,
    by_person: bool,
    successor: Option<i64>,
) -> rusqlite::Result<()> {
    for (copy, status) in hidden_copies(tx, id)? {
        if successor == Some(copy) {
            // It is the one to show from now on.
            continue;
        }
        let before = history_snapshot(tx, copy)?;
        let revision: i64 =
            tx.query_row("SELECT revision FROM memories WHERE id = ?1", [copy], |r| {
                r.get(0)
            })?;
        let revision = if by_person {
            person::next_person(revision)
        } else {
            revision + 1
        };
        // The table says archived already, for the copy that was shown. Now
        // that is its own state, with the successor it had itself.
        tx.execute(
            "UPDATE memories SET revision = ?2, updated_at = ?3, superseded_by_memory_id =
                 (SELECT superseded_by FROM replica_derived WHERE local_id = ?1)
              WHERE id = ?1",
            params![copy, revision, now_ms()],
        )?;
        tx.execute("DELETE FROM replica_derived WHERE local_id = ?1", [copy])?;
        let key = decision_key();
        if let Some(successor) = successor {
            // Not in the update above: the hidden row can already name this
            // successor, and an update that changes nothing isn't captured.
            tx.execute(
                "UPDATE memories SET superseded_by_memory_id = ?2 WHERE id = ?1",
                params![copy, successor],
            )?;
            crate::replica_projection::successor(tx, copy, successor, &key)?;
        }
        clear_derived(tx, copy)?;
        let after = history_snapshot(tx, copy)?;
        crate::replica_projection::record_replacement(
            tx,
            crate::replica_projection::Replacement {
                local: copy,
                key: &key,
                before: before.as_ref(),
                after: after.as_ref(),
                previous_text: "",
                status_before_archive: Some(status.as_deref().unwrap_or("active")),
                reason: if successor == Some(id) {
                    "archived because the shown copy of the same memory was changed"
                } else {
                    "archived with the shown copy of the same memory"
                },
                evidence: json!({"copyOf": id}),
            },
        )?;
        // The journal is what marks a memory as changed by the person. A body
        // carries that mark, so it has to go with the person's rank.
        crate::replica_projection::record_journal(
            tx,
            after
                .as_ref()
                .and_then(|after| after["projectPath"].as_str())
                .unwrap_or_default(),
            &key,
            if by_person {
                "person_archive"
            } else {
                "ctx_memory_archive"
            },
            json!({"state": "applied", "reason": "archive", "memoryId": copy, "copyOf": id}),
        )?;
    }
    Ok(())
}

/// Insert a live memory written under `category` (a tag) in `project`, filed
/// where `new_row` says, ending when its [`NewRow::expiry`] says.
#[allow(clippy::too_many_arguments)]
pub fn insert_memory(
    tx: &Transaction,
    new_row: &crate::memory_levels::NewRow,
    project: &str,
    category: &str,
    content: &str,
    session: &str,
    source_type: &str,
    importance: Option<i64>,
) -> rusqlite::Result<MemoryRow> {
    crate::memory_levels::require_fact_scope(project)?;
    crate::memory_levels::require_fact_scope(&new_row.owner_id)?;
    let now = now_ms();
    let profile = new_row.origin_profile.as_ref();
    // Capture sees the initial revision on INSERT, including when a person
    // creates the memory by promoting an observation.
    let revision = if source_type == person::WRITER {
        person::next_person(0)
    } else {
        1
    };
    tx.execute(
        "INSERT INTO memories (level, owner_id, category, origin_category, origin_profile,
                               origin_profile_version, origin_profile_digest, source_project_id,
                               source_ordinals_json, content, normalized_hash, importance,
                               source_session_id, source_type, seen_count, retrieval_count,
                               first_seen_at, created_at, updated_at, last_seen_at, status,
                                verification_status, expires_at, revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 1, 0, ?15, ?15, ?15, ?15,
                  'active', 'unverified', ?16, ?17)",
        params![
            new_row.level,
            new_row.owner_id,
            new_row.category_id,
            category,
            profile.map(|profile| &profile.name),
            profile.map(|profile| &profile.version),
            profile.map(|profile| &profile.digest),
            (!crate::memory_levels::is_reserved_project_key(project) && !project.is_empty()).then_some(project),
            new_row.source_ordinals_json,
            content,
            normalized_hash(content),
            importance.unwrap_or(50),
            session,
            source_type,
            now,
            new_row.expiry.at(now),
            revision
        ],
    )?;
    let id = tx.last_insert_rowid();
    get_memory(tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// Who writes: the session and the project its memories belong to.
pub struct Writer<'a> {
    pub harness: &'a str,
    pub session: &'a str,
    pub project: &'a str,
    /// What the session's memory context says about the writer, for the
    /// level record of each new memory, and the workspace whose memories the
    /// session may write. `None` leaves new memories unplaced and the
    /// session without a workspace.
    pub authority: Option<&'a crate::memory_levels::Authority>,
    /// The git line checked out in the session's folder when the agent
    /// called the tool ([`crate::memory_line`]): a memory it saves or
    /// rewrites records it. `None` records none.
    pub line: Option<&'a crate::memory_line::Line>,
}

impl Writer<'_> {
    /// The main agent writing through `ctx_memory`; it cites no messages.
    fn placer(&self) -> crate::memory_levels::Placer<'_> {
        crate::memory_levels::Placer {
            authority: self.authority,
            ordinals: &[],
        }
    }

    /// Entorhinal's id for the session's workspace, when its project is in
    /// one.
    pub fn workspace(&self) -> Option<&str> {
        self.authority?.workspace_id.as_deref()
    }

    pub fn own_agent(&self) -> Option<&str> {
        self.project.is_empty().then_some(())?;
        self.authority?.own_agent()
    }

    fn receipt_scope(&self, workspace: Option<&str>) -> std::borrow::Cow<'_, str> {
        self.own_agent().map_or_else(
            || self.project.into(),
            |agent| {
                workspace.map_or_else(
                    || crate::memory_levels::agent_staging_key(agent).into(),
                    |workspace| workspace.to_owned().into(),
                )
            },
        )
    }

    fn mark_receipt(&self, mut receipt: Value, workspace: Option<&str>) -> Value {
        if let Some(agent) = self.own_agent().filter(|_| workspace.is_none()) {
            receipt["agentMemoryOwner"] = json!(agent);
        }
        receipt
    }

    /// The memory categories of the writer's session: its profile's, or the
    /// bundled coding profile's for a session without a memory context.
    pub fn categories(&self) -> &crate::memory_categories::Categories {
        crate::memory_levels::categories(self.authority)
    }

    /// Whether the session's tools may read this memory by id or change it:
    /// a memory of its project, or of its workspace.
    pub fn owns(&self, memory: &MemoryRow) -> bool {
        (if let Some(agent) = self.own_agent() {
            memory.level == "agent" && memory.owner_id == agent
        } else {
            memory.is_project_owned_by(self.project)
        }) || (memory.level == "workspace" && self.workspace() == Some(memory.owner_id.as_str()))
    }
}

/// Where an agent's save lands: the session's project, or the workspace its
/// project belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveLevel {
    Project,
    Workspace,
    Agent,
}

pub fn immediate(conn: &mut Connection) -> rusqlite::Result<Transaction<'_>> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
}

/// Whether memory `id` has passed its end date: every read leaves it out,
/// though its row is still live and holds its text's place in the category.
pub fn has_ended(conn: &Connection, id: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COALESCE(expires_at <= ?2, 0) FROM memories WHERE id = ?1",
        params![id, now_ms()],
        |row| row.get(0),
    )
}

/// Give memory `id` a new end, because it is shown again after its old one
/// passed or comes back from the archive. The condition that explained the
/// old end goes with it: the keeper stores it in the memory's metadata, and
/// the memory block and `ctx_search` print it as `until: …`, which would tell
/// the reader that the memory waits for something that is over. A condition
/// that never set an end stays while the memory has not ended, because it can
/// still be ahead.
pub fn renew_end(
    conn: &Connection,
    id: i64,
    expiry: crate::memory_levels::Expiry,
) -> rusqlite::Result<()> {
    let now = now_ms();
    conn.execute(
        &format!(
            "UPDATE memories SET expires_at = ?2,
                    metadata_json = CASE WHEN json_valid(metadata_json) THEN
                        CASE WHEN expires_at <= ?3
                               OR json_type(metadata_json, '$.until.date') IS NOT NULL
                        THEN json_remove(metadata_json, '$.until', '$.{PRIOR_EXPIRY}')
                        ELSE metadata_json END
                        ELSE metadata_json END
              WHERE id = ?1"
        ),
        params![id, expiry.at(now), now],
    )?;
    Ok(())
}

/// Save a memory the agent asked for in the session's project. A memory with
/// the same text in the category bumps that memory's seen count instead, and
/// is shown again if it had ended.
pub fn save(
    conn: &mut Connection,
    who: &Writer,
    category: &str,
    content: &str,
) -> rusqlite::Result<Receipt> {
    save_at(conn, who, SaveLevel::Project, category, content)
}

/// Save a memory the agent asked for at `level`, as [`save`] does for the
/// project. A workspace memory belongs to the session's workspace and names
/// the session's project as its source; a session without a workspace saves
/// nothing (`no_workspace`). Whether the category may be filed there is the
/// caller's to check.
pub fn save_at(
    conn: &mut Connection,
    who: &Writer,
    level: SaveLevel,
    category: &str,
    content: &str,
) -> rusqlite::Result<Receipt> {
    save_at_as(conn, who, level, category, content, None)
}

pub fn save_at_as(
    conn: &mut Connection,
    who: &Writer,
    level: SaveLevel,
    category: &str,
    content: &str,
    reader: Option<&crate::memory_profile::visibility::Reader>,
) -> rusqlite::Result<Receipt> {
    let tx = immediate(conn)?;
    save_in_as(tx, who, level, category, content, reader)
}

/// Save and commit in the transaction the caller has already started.
pub fn save_in_as(
    tx: Transaction<'_>,
    who: &Writer,
    level: SaveLevel,
    category: &str,
    content: &str,
    reader: Option<&crate::memory_profile::visibility::Reader>,
) -> rusqlite::Result<Receipt> {
    let named = crate::shared_changes::name_agent(&tx)?;
    let key = decision_key();
    let workspace = (level == SaveLevel::Workspace)
        .then(|| who.workspace())
        .flatten();
    let pending = |tx: &Transaction,
                   reason: &str,
                   memory_id: Option<i64>|
     -> rusqlite::Result<Receipt> {
        record_receipt(
            tx,
            &key,
            &who.receipt_scope(workspace),
            "agent_save",
            &who.mark_receipt(json!({"state": "decided_pending", "reason": reason, "memoryId": memory_id, "adoptionClass": null}), workspace),
            false,
        )?;
        Ok(Receipt {
            applied: false,
            reason: reason.to_owned(),
            memory_id,
            inserted: false,
            superseded_ids: Vec::new(),
        })
    };
    let hash = normalized_hash(content);
    // The id the new row would be filed under, so a live memory with the
    // same text is found where the new row would go. A tag the writer's
    // categories don't let a new row be filed under saves nothing; the
    // tool refuses such a tag before it gets here.
    let category_id = crate::memory_levels::new_row_id(category, who.authority)
        .ok_or_else(|| crate::memory_levels::refuse(crate::memory_levels::NOT_DECLARED))?
        .to_owned();
    let owner = match level {
        SaveLevel::Project => project_owner(who.project),
        SaveLevel::Agent => Owner {
            kind: "agent".into(),
            id: who
                .own_agent()
                .ok_or_else(|| crate::memory_levels::refuse("level_unavailable"))?
                .into(),
        },
        SaveLevel::Workspace => match who.workspace() {
            Some(workspace) => Owner {
                kind: "workspace".into(),
                id: workspace.to_owned(),
            },
            None => {
                let receipt = pending(&tx, "no_workspace", None)?;
                crate::shared_changes::commit_agent(tx, named)?;
                return Ok(receipt);
            }
        },
    };
    let matched = memory_by_hash_as(&tx, &owner, &category_id, &hash, reader)?;
    if matched
        .as_ref()
        .is_some_and(|memory| memory.status == "archived")
    {
        let receipt = pending(&tx, "archived_match", matched.map(|memory| memory.id))?;
        crate::shared_changes::commit_agent(tx, named)?;
        return Ok(receipt);
    }
    if matched.is_none() {
        if let Some(cross) =
            cross_category_match(&tx, &owner, &category_id, &hash, content, reader)?
        {
            let receipt = pending(&tx, "cross_category_match", Some(cross))?;
            crate::shared_changes::commit_agent(tx, named)?;
            return Ok(receipt);
        }
    }
    // What the undo history records of a memory this save shows again.
    let mut before = None;
    let memory = match &matched {
        Some(memory) => {
            let now = now_ms();
            if has_ended(&tx, memory.id)? {
                // No second row can hold the text, so the one that ended takes
                // the end date a new one would have had. That is a change of
                // the memory, so its revision rises, first, as for any other.
                before = history_snapshot(&tx, memory.id)?;
                tx.execute(
                    "UPDATE memories SET revision = revision + 1 WHERE id = ?1",
                    params![memory.id],
                )?;
                person::carry_evidence(&tx, memory.id, memory.revision, memory.revision + 1)?;
                let expiry = crate::memory_levels::Expiry::of_category(who.categories(), category);
                renew_end(&tx, memory.id, expiry)?;
            }
            tx.execute(
                "UPDATE memories SET seen_count = seen_count + 1, last_seen_at = ?2, updated_at = ?2 WHERE id = ?1",
                params![memory.id, now],
            )?;
            get_memory(&tx, memory.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?
        }
        None => {
            let placer = who.placer();
            let new_row =
                crate::memory_levels::NewRow::decide(&placer, who.project, Some(&owner), category)?;
            // The row's source project is the session's project, so a
            // workspace memory shows which member project it came from.
            let memory = insert_memory(
                &tx,
                &new_row,
                who.project,
                category,
                content,
                who.session,
                "agent",
                Some(50),
            )
            .map_err(|error| agent_key_conflict(error, reader.is_some()))?;
            crate::memory_line::stamp(&tx, memory.id, who.line)?;
            memory
        }
    };
    let reason = if matched.is_some() {
        "live_match"
    } else {
        "inserted"
    };
    record_receipt(
        &tx,
        &key,
        &who.receipt_scope(workspace),
        "agent_save",
        &who.mark_receipt(json!({"state": "applied", "reason": reason, "memoryId": memory.id, "inserted": matched.is_none(), "adoptionClass": null}), workspace),
        true,
    )?;
    if before.is_some() {
        let after = history_snapshot(&tx, memory.id)?;
        let decision = record_history(
            &tx,
            &History {
                key: &key,
                project: &memory.owner_id,
                writer: "ctx_memory",
                operation: "save",
                reason: "ctx_memory_write",
                now: now_ms(),
                before: &[before],
                after: &[after],
                source_ids: &[memory.id],
                survivor_id: None,
                evidence: json!([]),
            },
        )?;
        tx.execute(
            "UPDATE memory_journal SET before_json = ?2, after_json = ?2 WHERE decision_key = ?1",
            params![key, history_json(&decision)],
        )?;
    }
    crate::shared_changes::commit_agent(tx, named)?;
    Ok(Receipt {
        applied: true,
        reason: reason.to_owned(),
        memory_id: Some(memory.id),
        inserted: matched.is_none(),
        superseded_ids: Vec::new(),
    })
}

/// Leave a fact about the person for the review that keeps the user profile.
/// The agent asked to save it as a global memory, but global memories have
/// one writer, that review, so the fact is stored as the summarizer stores
/// what it notices about the person (`memory_observations`). Its source is
/// this session at `ordinal`, the newest message the session had seen when
/// the agent called the tool (none when it had seen none); a summarizer
/// observation names the messages of a summary instead. Returns the
/// observation's id.
pub fn observe(
    conn: &Connection,
    who: &Writer,
    category: &str,
    content: &str,
    ordinal: Option<u64>,
) -> rusqlite::Result<i64> {
    let profile = who
        .authority
        .and_then(|authority| authority.profile.as_ref());
    let ordinal = ordinal.map(|ordinal| ordinal as i64);
    conn.execute(
        "INSERT INTO memory_observations (content, proposed_category, origin_profile,
             origin_profile_version, origin_profile_digest, session_id, project_id,
             workspace_id, source_start_ordinal, source_end_ordinal, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
        params![
            content,
            category,
            profile.map(|profile| &profile.name),
            profile.map(|profile| &profile.version),
            profile.map(|profile| &profile.digest),
            who.session,
            who.authority
                .and_then(|authority| authority.project_id.as_deref()),
            who.workspace(),
            ordinal,
            now_ms(),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// An agent's update, archive or merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Update,
    Archive,
    Merge,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Operation::Update => "update",
            Operation::Archive => "archive",
            Operation::Merge => "merge",
        }
    }
}

/// Why a mutation did not apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The new text already exists as this memory.
    Duplicate(i64),
    /// An agent-supplied target is no longer readable when the write is checked.
    MissingTarget(i64),
    /// A recorded reason, as the receipt holds it.
    Pending(String),
}

/// An agent's update, archive or merge, as the tool call asked for it.
pub struct Change<'a> {
    pub operation: Operation,
    /// Each target memory, with the revision the caller read.
    pub targets: &'a [(i64, i64)],
    pub content: Option<&'a str>,
    pub category: Option<&'a str>,
    pub reason: Option<&'a str>,
}

/// Apply a change to memories of `who.project` or of its workspace.
pub fn mutate(
    conn: &mut Connection,
    who: &Writer,
    change: &Change,
) -> Result<Receipt, MutationError> {
    mutate_as(conn, who, change, None)
}

pub(crate) fn mutate_as(
    conn: &mut Connection,
    who: &Writer,
    change: &Change,
    reader: Option<&crate::memory_profile::visibility::Reader>,
) -> Result<Receipt, MutationError> {
    mutate_in(immediate(conn)?, who, change, reader)
}

/// [`mutate_as`] in a write transaction the caller began, so that what it
/// read there about the targets still holds. Commits it, or drops it when
/// nothing is to be recorded.
pub fn mutate_in(
    tx: Transaction<'_>,
    who: &Writer,
    change: &Change,
    reader: Option<&crate::memory_profile::visibility::Reader>,
) -> Result<Receipt, MutationError> {
    let agent_named = crate::shared_changes::name_agent(&tx)?;
    let Change {
        operation,
        targets,
        content,
        category,
        reason,
    } = *change;
    let key = decision_key();
    let writer_op = format!("ctx_memory_{}", operation.name());
    let refuse = |tx: Transaction, reason: &str| -> Result<Receipt, MutationError> {
        record_receipt(
            &tx,
            &key,
            &who.receipt_scope(None),
            &writer_op,
            &who.mark_receipt(
                json!({"state": "decided_pending", "reason": reason, "adoptionClass": "live"}),
                None,
            ),
            false,
        )?;
        crate::shared_changes::commit_agent(tx, agent_named)?;
        Err(MutationError::Refused(Refused::Pending(reason.to_owned())))
    };
    let distinct: std::collections::HashSet<i64> = targets.iter().map(|(id, _)| *id).collect();
    if targets.is_empty()
        || distinct.len() != targets.len()
        || (operation == Operation::Update && targets.len() != 1)
        || (operation == Operation::Merge && targets.len() < 2)
    {
        return refuse(tx, "invalid_targets");
    }
    let mut sources = Vec::new();
    for (id, revision) in targets {
        let memory = match reader {
            Some(reader) => get_agent_memory(&tx, *id, reader)?,
            None => get_memory(&tx, *id)?,
        };
        let Some(memory) = memory else {
            return if reader.is_some() {
                Err(MutationError::Refused(Refused::MissingTarget(*id)))
            } else {
                refuse(tx, "target_not_owned")
            };
        };
        if !who.owns(&memory) {
            return refuse(tx, "target_not_owned");
        }
        if memory.revision != *revision || !memory.is_mutable() {
            return refuse(tx, "stale_revision");
        }
        sources.push(memory);
    }
    let content = content.map(str::trim).filter(|content| !content.is_empty());
    if operation != Operation::Archive && content.is_none() {
        return refuse(tx, "empty_content");
    }
    if operation == Operation::Merge
        && sources
            .iter()
            .any(|source| source.category_id != sources[0].category_id)
    {
        return refuse(tx, "cross_category_merge");
    }
    let first = sources[0].clone();
    let category = category.unwrap_or(&first.category).to_owned();
    // A tag the caller names files the memory under the id the writer's
    // categories give it (the tool names only one of their fact
    // categories); keeping the memory's own tag keeps its category id.
    let category_id = match change.category {
        Some(tag) => match crate::memory_levels::new_row_id(tag, who.authority) {
            Some(id) => id.to_owned(),
            // An archive files nothing anywhere.
            None if operation == Operation::Archive => first.category_id.clone(),
            None => return refuse(tx, crate::memory_levels::NOT_DECLARED),
        },
        None => first.category_id.clone(),
    };
    let hash = content.map(normalized_hash);
    // Duplicates are looked for among the memories of the first target's
    // owner; a merge whose sources have different owners is refused below.
    let first_owner = Owner {
        kind: first.level.clone(),
        id: first.owner_id.clone(),
    };
    let duplicate = match (&hash, operation) {
        (Some(hash), Operation::Update | Operation::Merge) => {
            memory_by_hash_as(&tx, &first_owner, &category_id, hash, reader)?
                .filter(|memory| matches!(memory.status.as_str(), "active" | "permanent"))
        }
        _ => None,
    };
    if let Some(duplicate) = &duplicate {
        if !sources.iter().any(|source| source.id == duplicate.id) {
            return Err(MutationError::Refused(Refused::Duplicate(duplicate.id)));
        }
    }
    // A merge's sources must share one owner, settled before any of them
    // changes; its survivor takes that owner.
    let merge_owner = if operation == Operation::Merge {
        let ids: Vec<i64> = sources.iter().map(|source| source.id).collect();
        match crate::memory_levels::merge_owner(&tx, &ids) {
            Ok(owner) => owner,
            Err(error)
                if crate::memory_levels::refusal_code(&error).as_deref()
                    == Some("merge_owner_mismatch") =>
            {
                return refuse(tx, "merge_owner_mismatch");
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let mut before: Vec<Option<Value>> = Vec::new();
    for source in &sources {
        before.push(history_snapshot(&tx, source.id)?);
    }
    for (id, revision) in targets {
        let changed = tx.execute(
            "UPDATE memories SET revision = revision + 1
              WHERE id = ?1 AND revision = ?2 AND COALESCE(status, 'active') != 'archived'
                AND superseded_by_memory_id IS NULL",
            params![id, revision],
        )?;
        if changed != 1 {
            return Err(MutationError::Store(
                "memory revision changed during apply".into(),
            ));
        }
    }
    let mut canonical: Option<MemoryRow> = None;
    let mut superseded_ids = Vec::new();
    match operation {
        Operation::Update => {
            let content = content.expect("checked");
            archive_outdated_copies(&tx, &first, &category_id, content, false)?;
            update_text_and_category(
                &tx,
                first.id,
                content,
                hash.as_deref().expect("checked"),
                Some((&category_id, &category)),
            )
            .map_err(|error| agent_key_conflict(error, reader.is_some()))?;
            // The agent wrote the new text in its session, on its line.
            crate::memory_line::stamp(&tx, first.id, who.line)?;
            canonical = get_memory(&tx, first.id)?;
        }
        Operation::Archive => {
            for source in &sources {
                archive(&tx, source, reason)?;
                clear_derived(&tx, source.id)?;
                archive_copies(&tx, source.id, false, None)?;
            }
        }
        Operation::Merge => {
            let content = content.expect("checked");
            let hash = hash.as_deref().expect("checked");
            // Read before any source changes: the survivor carries the line
            // every source shares, or none.
            let ids: Vec<i64> = sources.iter().map(|source| source.id).collect();
            let line = crate::memory_line::shared(&tx, &ids)?;
            // The survivor ends when the last source would, or never if one
            // of them never does, whether it is a new row or a source.
            let expiry = crate::memory_levels::Expiry::replacing_rows(&tx, &ids)?;
            let survivor = match &duplicate {
                Some(duplicate) => {
                    expiry.write(&tx, duplicate.id)?;
                    duplicate.clone()
                }
                None => {
                    before.push(None);
                    let placer = who.placer();
                    // The new row replaces the sources: it is filed where
                    // they were (their legacy `mc:unmapped` id included: a
                    // replacement is not a newly authored memory), or under
                    // the category the call named.
                    let new_row = crate::memory_levels::NewRow::replacing(
                        &placer,
                        who.project,
                        merge_owner.as_ref(),
                        category_id,
                        expiry,
                    )?;
                    insert_memory(
                        &tx,
                        &new_row,
                        who.project,
                        &category,
                        content,
                        who.session,
                        "agent",
                        None,
                    )
                    .map_err(|error| agent_key_conflict(error, reader.is_some()))?
                }
            };
            if survivor.content != content || survivor.normalized_hash != hash {
                update_content(&tx, survivor.id, content, hash)
                    .map_err(|error| agent_key_conflict(error, reader.is_some()))?;
            }
            inherit_sensitivity(&tx, survivor.id, &ids)?;
            inherit_safety(&tx, survivor.id, &ids)?;
            let mut merged_from: std::collections::BTreeSet<i64> = ids.into_iter().collect();
            for source in &sources {
                if let Some(prior) = source
                    .merged_from
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<Vec<Value>>(json).ok())
                {
                    merged_from.extend(prior.iter().filter_map(Value::as_i64));
                }
                if source.id != survivor.id {
                    tx.execute(
                        "UPDATE memories SET superseded_by_memory_id = ?2, status = 'archived', updated_at = ?3 WHERE id = ?1",
                        params![source.id, survivor.id, now_ms()],
                    )?;
                    clear_derived(&tx, source.id)?;
                    archive_copies(&tx, source.id, false, None)?;
                    tx.execute(
                        "INSERT OR IGNORE INTO memory_successor_links(source_id, successor_id, decision_key) VALUES (?1, ?2, ?3)",
                        params![source.id, survivor.id, key],
                    )?;
                    superseded_ids.push(source.id);
                }
            }
            let merged: Vec<i64> = merged_from.into_iter().collect();
            tx.execute(
                "UPDATE memories SET seen_count = ?2, retrieval_count = ?3, merged_from = ?4, status = ?5, updated_at = ?6 WHERE id = ?1",
                params![
                    survivor.id,
                    sources.iter().map(|source| source.seen_count).sum::<i64>(),
                    sources.iter().map(|source| source.retrieval_count).sum::<i64>(),
                    serde_json::to_string(&merged).unwrap_or_default(),
                    if sources.iter().any(|source| source.status == "permanent") { "permanent" } else { "active" },
                    now_ms()
                ],
            )?;
            clear_derived(&tx, survivor.id)?;
            crate::memory_line::stamp(&tx, survivor.id, line.as_ref())?;
            canonical = get_memory(&tx, survivor.id)?;
        }
    }
    let mut after = Vec::new();
    for source in &sources {
        after.push(history_snapshot(&tx, source.id)?);
    }
    if let Some(canonical) = &canonical {
        if !sources.iter().any(|source| source.id == canonical.id) {
            after.push(history_snapshot(&tx, canonical.id)?);
        }
    }
    let survivor_id = (operation == Operation::Merge)
        .then(|| canonical.as_ref().map(|memory| memory.id))
        .flatten();
    let now = now_ms();
    let reason_text = reason
        .map(str::to_owned)
        .unwrap_or_else(|| writer_op.clone());
    let decision = record_history(
        &tx,
        &History {
            key: &key,
            project: &first.owner_id,
            writer: "ctx_memory",
            operation: operation.name(),
            reason: &reason_text,
            now,
            before: &before,
            after: &after,
            source_ids: &sources.iter().map(|source| source.id).collect::<Vec<_>>(),
            survivor_id,
            evidence: json!([]),
        },
    )?;
    let memory_id = canonical.as_ref().map_or(first.id, |memory| memory.id);
    let workspace = (first.level == "workspace").then_some(first.owner_id.as_str());
    record_receipt(
        &tx,
        &key,
        &who.receipt_scope(workspace),
        &writer_op,
        &who.mark_receipt(json!({"state": "applied", "reason": operation.name(), "memoryId": memory_id, "adoptionClass": "live", "supersededIds": superseded_ids}), workspace),
        true,
    )?;
    let history = history_json(&decision);
    tx.execute(
        "UPDATE memory_journal SET before_json = ?2, after_json = ?2 WHERE decision_key = ?1",
        params![key, history],
    )?;
    crate::shared_changes::commit_agent(tx, agent_named)?;
    Ok(Receipt {
        applied: true,
        reason: operation.name().to_owned(),
        memory_id: Some(memory_id),
        inserted: false,
        superseded_ids,
    })
}

/// One decision for the memories' undo history: the rows before and after
/// it, index for index (`before` may hold `None` for a row it created).
pub struct History<'a> {
    pub key: &'a str,
    pub project: &'a str,
    /// Who decided, as the dashboard's undo history shows it: `ctx_memory`
    /// for the agent's memory tool, `historian` for the summarizer's second
    /// turn.
    pub writer: &'a str,
    pub operation: &'a str,
    pub reason: &'a str,
    pub now: i64,
    pub before: &'a [Option<Value>],
    pub after: &'a [Option<Value>],
    pub source_ids: &'a [i64],
    pub survivor_id: Option<i64>,
    pub evidence: Value,
}

/// Write one decision to `memory_history`, a row per memory it changed, in
/// the shape the plugin's history applier writes and restores
/// (`makeMemoryHistoryDecision`, `recordMemoryHistoryDecision`), and return
/// the decision for the journal.
pub fn record_history(tx: &Transaction, history: &History<'_>) -> rusqlite::Result<Value> {
    let multiple = history.after.len() > 1;
    let rows: Vec<Value> = history
        .after
        .iter()
        .enumerate()
        .map(|(index, after)| {
            let id = after.as_ref().and_then(|after| after["id"].as_i64()).unwrap_or(0);
            let before = history.before.get(index).cloned().flatten();
            json!({
                "memoryId": id,
                "role": if Some(id) == history.survivor_id { "survivor" } else if multiple { "source" } else { "target" },
                "beforeRevision": before.as_ref().and_then(|before| before["revision"].as_i64()),
                "afterRevision": after.as_ref().and_then(|after| after["revision"].as_i64()),
                "before": before,
                "after": after,
                "completeness": "complete",
            })
        })
        .collect();
    let decision = json!({
        "version": 1,
        "decisionKey": history.key,
        "projectPath": history.project,
        "writer": history.writer,
        "operation": history.operation,
        "reason": history.reason,
        "appliedAt": history.now,
        "evidence": history.evidence,
        "sourceIds": history.source_ids,
        "survivorId": history.survivor_id,
        "rows": rows,
        "restorable": true,
        "refusalReason": null,
    });
    for row in decision["rows"].as_array().expect("rows") {
        tx.execute(
            "INSERT INTO memory_history(memory_id, revision, previous_text, after_text, before_json, after_json,
                                        applied_at, reason, evidence_json, source_ids_json, decision_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                row["memoryId"].as_i64(),
                row["beforeRevision"].as_i64().unwrap_or(0),
                row["before"]["content"].as_str().unwrap_or(""),
                row["after"]["content"].as_str().unwrap_or(""),
                history_json(&json!({"version": 1, "snapshot": row["before"]})),
                history_json(&json!({"version": 1, "snapshot": row["after"]})),
                history.now,
                history.reason,
                history_json(&decision["evidence"]),
                history_json(&decision["sourceIds"]),
                history.key
            ],
        )?;
    }
    Ok(decision)
}

#[derive(Debug)]
pub enum MutationError {
    Refused(Refused),
    Store(String),
}

impl From<rusqlite::Error> for MutationError {
    fn from(error: rusqlite::Error) -> Self {
        MutationError::Store(error.to_string())
    }
}

#[cfg(test)]
#[path = "memory_writes_snapshot_tests.rs"]
mod snapshot_tests;

#[cfg(test)]
#[path = "memory_merge_end_tests.rs"]
mod merge_end_tests;

#[cfg(test)]
#[path = "memory_merge_safety_tests.rs"]
mod merge_safety_tests;

#[path = "memory_writes_mapping.rs"]
pub mod mapping;
#[path = "memory_writes_replica_ids.rs"]
pub mod replica_ids;
