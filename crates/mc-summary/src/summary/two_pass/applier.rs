//! The shared memory applier's historian paths, as the plugin's
//! `memory/lifecycle-applier.ts` writes them: admitting a candidate fact
//! (`new`, `conflict`), resolving one without a memory write (`covered`,
//! pending, retryable), and committing a gated revision (`edit`, `merge`,
//! `replaces`). Every outcome is a receipt keyed by its decision key, so the
//! same decision never applies twice.
//!
//! These are automated writes: they change memories and their undo history.
//! When a session sees a change is the history head's business
//! (`summary/head.rs`), which compares the rows it shows with the store. A
//! changed memory's embedding is deleted, and the embedding upkeep computes
//! the new one.

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::constants::MAX_STAGE2_ATTEMPTS;
use super::gates::{in_scope, mixed_levels, Plan, Revision, Source};
use super::text::{lifecycle_text_hash, split_memory_clauses};
use crate::memory_profile::visibility::Reader;
use crate::memory_writes::{
    archive, get_memory, history_json, history_snapshot, insert_memory, memory_by_hash_at,
    normalized_hash, now_ms, record_history, update_content, History,
};

/// The reason admission hands a fact back untried: the session's categories
/// don't let a new row be filed under its tag.
pub const NOT_IN_PROFILE: &str = "category_not_in_profile";

/// The reason a revision is refused whose text another memory of the category
/// already has, one that readers still see or one hidden from this session.
/// The receipt names that memory.
pub const TEXT_REPEATS: &str = "text_already_stored";

/// What a decision did, in the plugin's `ApplierReceipt` shape, so either
/// side reads a receipt the other recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    /// `applied`, `covered`, `decided_pending` or `retryable`.
    pub state: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inserted: Option<bool>,
    pub adoption_class: Option<String>,
}

impl Receipt {
    fn new(state: &str, reason: &str, memory_id: Option<i64>, adoption: Option<&str>) -> Self {
        Self {
            state: state.to_owned(),
            reason: reason.to_owned(),
            memory_id,
            inserted: None,
            adoption_class: adoption.map(str::to_owned),
        }
    }
}

/// When a decision's change may reach a cached prompt
/// (`memoryAdoptionClass`): admissions have none, edits are `live`.
fn adoption(operation: &str) -> Option<&'static str> {
    match operation {
        "new" | "conflict" | "agent_save" | "seen_count" => None,
        "edit" | "merge" | "replaces" | "dashboard_content" | "dashboard_archive" => Some("live"),
        _ => Some("deferred"),
    }
}

/// A second-turn send's hold on a candidate fact. The resolving
/// transaction checks it, so a send that lost the fact (revoked, given up)
/// can't apply anything for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub stage_key: String,
    pub fact_id: i64,
    pub project: String,
    pub attempts: i64,
}

/// Why a decision applied nothing.
#[derive(Debug)]
pub enum Error {
    /// The send no longer holds the fact.
    ReservationLost,
    Store(rusqlite::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReservationLost => f.write_str("the send no longer holds the fact"),
            Self::Store(error) => write!(f, "{error}"),
        }
    }
}

fn check_reservation(tx: &Connection, reservation: Option<&Reservation>) -> Result<(), Error> {
    let Some(reservation) = reservation else {
        return Ok(());
    };
    let owned: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM memory_pending_facts f JOIN memory_stage_attempts s ON s.stage_key = f.reserved_stage_key
             WHERE f.id = ?1 AND f.project_path = ?2 AND f.state = 'in_flight' AND f.fact_attempts = ?3
               AND s.stage_key = ?4 AND s.project_path = f.project_path AND s.stage = 'turn_two'
               AND s.state = 'replied'",
            params![reservation.fact_id, reservation.project, reservation.attempts, reservation.stage_key],
            |row| row.get(0),
        )
        .optional()?;
    owned.map(|_| ()).ok_or(Error::ReservationLost)
}

/// The receipt recorded under `key`, if any.
pub fn read_receipt(conn: &Connection, key: &str) -> rusqlite::Result<Option<Receipt>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT receipt_json FROM memory_decision_receipts WHERE decision_key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

/// What a decision is about.
struct Request<'a> {
    key: &'a str,
    project: &'a str,
    fact_id: Option<i64>,
    operation: &'a str,
}

/// Record `receipt` under the request's key; an applied one goes to the
/// journal too, and the fact (if any) takes the receipt's state and drops
/// its reservation.
fn record(tx: &Transaction, request: &Request<'_>, receipt: Receipt) -> rusqlite::Result<Receipt> {
    record_in_scope(tx, request, receipt, request.project)
}

fn record_in_scope(
    tx: &Transaction,
    request: &Request<'_>,
    receipt: Receipt,
    scope: &str,
) -> rusqlite::Result<Receipt> {
    // The fact stays in its staging scope even when the write belongs to
    // the workspace and must survive cleanup of the agent's staging.
    let json = serde_json::to_string(&receipt).expect("receipts serialize");
    // A test-only seam freezes this clock, so that the harness-switch
    // rehearsal's predicted and committed release receipts have the same
    // timestamp; in production it is the wall clock.
    let now = mc_base::wall_clock::app_read_ms() as i64;
    tx.execute(
        "INSERT INTO memory_decision_receipts(decision_key, project_path, fact_id, receipt_json, resolved_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![request.key, scope, request.fact_id, json, now],
    )?;
    if receipt.state == "applied" {
        tx.execute(
            "INSERT INTO memory_journal(project_path, decision_key, operation, receipt_json, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![scope, request.key, request.operation, json, now],
        )?;
    }
    if let Some(fact) = request.fact_id {
        tx.execute(
            "UPDATE memory_pending_facts
             SET state = ?1, reason = ?2, matched_memory_id = ?3, reserved_stage_key = NULL
             WHERE id = ?4 AND project_path = ?5",
            params![
                receipt.state,
                receipt.reason,
                receipt.memory_id,
                fact,
                request.project
            ],
        )?;
    }
    Ok(receipt)
}

/// A failed revision or charged send: with `retryable`, the fact spends an
/// attempt and is retried while it has attempts left, else it stays pending
/// (`resolveRevisionFailure`).
fn failure(
    tx: &Transaction,
    request: &Request<'_>,
    reason: &str,
    retryable: bool,
) -> rusqlite::Result<Receipt> {
    let mut attempts = 0;
    if let Some(fact) = request.fact_id {
        if retryable {
            tx.execute(
                "UPDATE memory_pending_facts SET fact_attempts = fact_attempts + 1 WHERE id = ?1 AND project_path = ?2",
                params![fact, request.project],
            )?;
        }
        attempts = tx
            .query_row(
                "SELECT fact_attempts FROM memory_pending_facts WHERE id = ?1",
                params![fact],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
    }
    let state = if retryable && attempts < MAX_STAGE2_ATTEMPTS {
        "retryable"
    } else {
        "decided_pending"
    };
    record(
        tx,
        request,
        Receipt::new(state, reason, None, adoption(request.operation)),
    )
}

/// Inside the caller's transaction: charge a fact one attempt for a send
/// that failed as a whole, so it is retried while it has attempts left. A
/// receipt already under `key` wins.
pub fn charge(
    tx: &Transaction,
    key: &str,
    project: &str,
    fact_id: i64,
    reason: &str,
) -> rusqlite::Result<Receipt> {
    if let Some(existing) = read_receipt(tx, key)? {
        return Ok(existing);
    }
    let request = Request {
        key,
        project,
        fact_id: Some(fact_id),
        operation: "turn_two",
    };
    failure(tx, &request, reason, true)
}

/// How a fact resolves without a memory write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// An existing memory states it; only the mapping is kept.
    Covered,
    /// Left for the read-only review list.
    Pending,
    /// Sent again later, with one attempt spent.
    Retryable,
}

/// Resolve a fact without touching any memory (`resolveFactDecision`). A
/// receipt already under `key` wins.
#[allow(clippy::too_many_arguments)]
pub fn resolve(
    tx: &Transaction<'_>,
    key: &str,
    project: &str,
    fact_id: i64,
    reservation: Option<&Reservation>,
    operation: &str,
    resolution: Resolution,
    reason: &str,
    memory_id: Option<i64>,
    mapping: Option<Value>,
) -> Result<Receipt, Error> {
    if let Some(existing) = read_receipt(tx, key)? {
        return Ok(existing);
    }
    check_reservation(tx, reservation)?;
    let request = Request {
        key,
        project,
        fact_id: Some(fact_id),
        operation,
    };
    let receipt = match resolution {
        Resolution::Retryable => failure(tx, &request, reason, true)?,
        Resolution::Covered | Resolution::Pending => {
            let state = if resolution == Resolution::Covered {
                "covered"
            } else {
                "decided_pending"
            };
            let receipt = record(tx, &request, Receipt::new(state, reason, memory_id, None))?;
            if let Some(mapping) = mapping {
                tx.execute(
                    "UPDATE memory_pending_facts SET mapping_json = ?1 WHERE id = ?2",
                    params![mapping.to_string(), fact_id],
                )?;
            }
            receipt
        }
    };
    Ok(receipt)
}

/// A candidate fact to admit.
pub struct Admission<'a> {
    pub key: &'a str,
    /// `new` or `conflict`.
    pub operation: &'a str,
    pub project: &'a str,
    pub category: &'a str,
    pub content: &'a str,
    pub source_session: &'a str,
    pub memory_enabled: bool,
    pub auto_promote: bool,
    /// `conflict`: the memory the fact disagrees with.
    pub conflict_target: Option<i64>,
    pub fact_id: i64,
    pub reservation: Option<&'a Reservation>,
    /// The session's writer authority, for a new memory's level record,
    /// written in the same transaction as the memory.
    pub authority: Option<&'a crate::memory_levels::Authority>,
    /// Where a new memory is filed: the project when `None`, or the
    /// project's workspace. A memory of the workspace names the project as
    /// its source.
    pub owner: Option<&'a crate::memory_levels::Owner>,
    /// The calendar date the fact's text says it stops holding.
    pub expires: Option<&'a str>,
    /// The git line of the summarized session's folder
    /// ([`crate::memory_line`]), which a new memory records.
    pub line: Option<&'a crate::memory_line::Line>,
}

/// Give a memory the end date its text states: it is hidden after that day.
/// Its decay class becomes `bounded`, the class of memories that end on a
/// known date.
fn set_end_date(tx: &Transaction, id: i64, date: &str) -> rusqlite::Result<()> {
    let ends = super::envelope::end_of_date_ms(date)
        .ok_or_else(|| rusqlite::Error::InvalidParameterName(format!("end date {date}")))?;
    tx.execute(
        "UPDATE memories SET expires_at = ?2, decay_class = 'bounded' WHERE id = ?1",
        params![id, ends],
    )?;
    Ok(())
}

/// The message ordinals a fact's evidence blocks cover.
fn fact_ordinals(tx: &Transaction, fact: i64) -> rusqlite::Result<Vec<(u64, u64)>> {
    tx.prepare_cached(
        "SELECT b.start_ordinal, b.end_ordinal FROM memory_fact_block_links l
         JOIN memory_fact_blocks b ON b.id = l.block_id WHERE l.fact_id = ?1",
    )?
    .query_map(params![fact], |row| {
        Ok((
            mc_base::storage_values::read_unsigned(row, 0)?,
            mc_base::storage_values::read_unsigned(row, 1)?,
        ))
    })?
    .collect()
}

/// Copy a memory's clause evidence from one revision to the next one, for a
/// revision that changed no text.
fn carry_evidence(tx: &Transaction, snapshot: &Value) -> rusqlite::Result<()> {
    let (Some(id), Some(revision)) = (snapshot["id"].as_i64(), snapshot["revision"].as_i64())
    else {
        return Ok(());
    };
    tx.execute(
        "INSERT INTO memory_clause_evidence(memory_id, revision, clause_ordinal, text_hash, evidence_json)
         SELECT memory_id, ?1, clause_ordinal, text_hash, evidence_json FROM memory_clause_evidence
         WHERE memory_id = ?2 AND revision = ?3",
        params![revision + 1, id, revision],
    )?;
    Ok(())
}

/// Count memory `id` as seen once more, at its next revision.
fn seen_again(tx: &Transaction, id: i64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE memories SET seen_count = seen_count + 1, last_seen_at = ?2, updated_at = ?2,
                revision = revision + 1
         WHERE id = ?1",
        params![id, now_ms()],
    )?;
    Ok(())
}

/// Admit a candidate fact (`applyMemoryAdmission` for `new` and `conflict`):
/// a live memory with the same text in the category is seen once more
/// instead of a new one, and shown again if it had ended; an archived match,
/// a byte-identical memory of another category, or a conflict with itself
/// leaves the fact pending. A conflict links the two memories and advances
/// the other one's revision.
/// Admission changes no existing text, so it writes no mutation-log row.
pub fn admit(conn: &mut Connection, admission: &Admission<'_>) -> Result<Receipt, Error> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = admit_as(&tx, admission, None)?;
    tx.commit()?;
    Ok(receipt)
}

pub(super) fn admit_as(
    tx: &Transaction<'_>,
    admission: &Admission<'_>,
    reader: Option<&Reader>,
) -> Result<Receipt, Error> {
    if let Some(existing) = read_receipt(tx, admission.key)? {
        return Ok(existing);
    }
    check_reservation(tx, admission.reservation)?;
    let request = Request {
        key: admission.key,
        project: admission.project,
        fact_id: Some(admission.fact_id),
        operation: admission.operation,
    };
    let pending = |tx: &Transaction, reason: &str, memory: Option<i64>| {
        record(
            tx,
            &request,
            Receipt::new("decided_pending", reason, memory, None),
        )
    };
    let conflict = admission.operation == "conflict";
    let receipt = 'decide: {
        let agent = admission
            .authority
            .and_then(|authority| authority.staged_agent(admission.project));
        if crate::memory_levels::is_agent_staging_key(admission.project) && agent.is_none() {
            break 'decide pending(tx, "owner_unavailable", None)?;
        }
        let own = crate::memory_levels::default_owner(admission.project, agent);
        // A fact belongs to the profile whose summarizer extracted it. One
        // whose tag this session's categories don't let a new row be filed
        // under (another profile's, a name no profile uses any more, or any
        // tag at all when the session may not write memories) goes back,
        // untried, for a session whose profile has the category.
        let Some(category_id) =
            crate::memory_levels::new_row_id(admission.category, admission.authority)
        else {
            break 'decide record(
                tx,
                &request,
                Receipt::new("retryable", NOT_IN_PROFILE, None, None),
            )?;
        };
        if !admission.memory_enabled {
            break 'decide pending(tx, "memory_disabled", None)?;
        }
        if admission.content.trim().is_empty() {
            break 'decide pending(tx, "empty_content", None)?;
        }
        let target = match (admission.conflict_target.filter(|_| conflict), reader) {
            (Some(id), Some(reader)) => crate::memory_writes::get_agent_memory(tx, id, reader)?,
            (Some(id), None) => get_memory(tx, id)?,
            (None, _) => None,
        };
        if conflict
            && target.as_ref().is_none_or(|target| {
                target.level != own.kind || target.owner_id != own.id || target.status == "archived"
            })
        {
            break 'decide pending(tx, "conflict_target", None)?;
        }
        if !admission.auto_promote {
            break 'decide pending(
                tx,
                "auto_promote_disabled",
                target.as_ref().map(|target| target.id),
            )?;
        }
        let hash = normalized_hash(admission.content);
        // The id a new row would be filed under, so a live memory the fact
        // repeats is found where the new row would go.
        let category_id = category_id.to_owned();
        let owner = admission.owner.cloned().unwrap_or(own);
        let matched = if agent.is_some() {
            crate::memory_writes::memory_by_hash_as(tx, &owner, &category_id, &hash, reader)?
        } else {
            memory_by_hash_at(tx, &owner, &category_id, &hash)?
        };
        if let Some(archived) = matched
            .as_ref()
            .filter(|matched| matched.status == "archived")
        {
            break 'decide pending(tx, "archived_match", Some(archived.id))?;
        }
        if matched.is_none() {
            let cross: Option<i64> = tx
                .query_row(
                    "SELECT id FROM memories
                      WHERE level = ?1 AND owner_id = ?2 AND category != ?3 AND normalized_hash = ?4
                         AND content = ?5 AND status != 'archived'
                         AND (?6 IS NULL OR mc_memory_visible(category, sensitive, ?6))
                       ORDER BY id LIMIT 1",
                    params![
                        owner.kind,
                        owner.id,
                        category_id,
                        hash,
                        admission.content,
                        agent
                            .and(reader)
                            .map(crate::memory_profile::visibility::Reader::sql_arg)
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(cross) = cross {
                break 'decide pending(tx, "cross_category_match", Some(cross))?;
            }
        }
        if let (Some(target), Some(matched)) = (&target, &matched) {
            if target.id == matched.id {
                break 'decide pending(tx, "self_conflict", Some(target.id))?;
            }
        }
        let before = match &matched {
            Some(matched) => history_snapshot(tx, matched.id)?,
            None => None,
        };
        let conflict_before = match &target {
            Some(target) => history_snapshot(tx, target.id)?,
            None => None,
        };
        let memory_id = match &matched {
            Some(matched) => {
                let ended = crate::memory_writes::has_ended(tx, matched.id)?;
                seen_again(tx, matched.id)?;
                // No second row can hold the text, so the one that ended takes
                // the end date a new one would have had.
                if ended {
                    let expiry = crate::memory_levels::Expiry::of_category(
                        crate::memory_levels::categories(admission.authority),
                        admission.category,
                    );
                    crate::memory_writes::renew_end(tx, matched.id, expiry)?;
                    if let Some(date) = admission.expires {
                        set_end_date(tx, matched.id, date)?;
                    }
                }
                matched.id
            }
            None => {
                // Turn two's `new` is the two-pass form of fact promotion, so
                // it is placed the same way, with the historian as its actor.
                // A workspace memory is owned by the workspace, with this
                // project recorded as its source project, as a workspace
                // memory the agent writes with its memory tool is.
                let ordinals = fact_ordinals(tx, admission.fact_id)?;
                let placer = crate::memory_levels::Placer {
                    authority: admission.authority,
                    ordinals: &ordinals,
                };
                let new_row = crate::memory_levels::NewRow::decide(
                    &placer,
                    admission.project,
                    admission.owner,
                    admission.category,
                )?;
                let memory = insert_memory(
                    tx,
                    &new_row,
                    admission.project,
                    admission.category,
                    admission.content,
                    admission.source_session,
                    "historian",
                    None,
                )?;
                // The text's own end date wins over its category's default.
                if let Some(date) = admission.expires {
                    set_end_date(tx, memory.id, date)?;
                }
                crate::memory_line::stamp(tx, memory.id, admission.line)?;
                memory.id
            }
        };
        if let Some(target) = &target {
            // The relationship changes both memories, so decisions read before it go stale.
            // The revision rises before the link is written, so the change is
            // captured for the user's other computers under that one new
            // revision ([`crate::replica`]).
            tx.execute(
                "UPDATE memories SET revision = revision + 1 WHERE id = ?1",
                params![target.id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO memory_conflict_links(left_id, right_id, decision_key) VALUES (?1, ?2, ?3)",
                params![memory_id.min(target.id), memory_id.max(target.id), admission.key],
            )?;
        }
        let mut receipt = Receipt::new(
            "applied",
            if matched.is_some() {
                "live_match"
            } else {
                "inserted"
            },
            Some(memory_id),
            None,
        );
        receipt.inserted = Some(matched.is_none());
        let scope = if agent.is_some() && owner.kind == "workspace" {
            owner.id.as_str()
        } else {
            request.project
        };
        let receipt = record_in_scope(tx, &request, receipt, scope)?;
        for snapshot in [&before, &conflict_before].into_iter().flatten() {
            carry_evidence(tx, snapshot)?;
        }
        let mut befores = vec![before];
        let mut afters = vec![history_snapshot(tx, memory_id)?];
        if let Some(target) = &target {
            befores.push(conflict_before);
            afters.push(history_snapshot(tx, target.id)?);
        }
        let mut sources: Vec<i64> = matched.iter().map(|matched| matched.id).collect();
        sources.extend(target.iter().map(|target| target.id));
        let decision = record_history(
            tx,
            &History {
                key: admission.key,
                project: admission.project,
                writer: "historian",
                operation: admission.operation,
                reason: &receipt.reason,
                now: now_ms(),
                before: &befores,
                after: &afters,
                source_ids: &sources,
                survivor_id: Some(memory_id),
                evidence: json!([]),
            },
        )?;
        tx.execute(
            "UPDATE memory_journal SET before_json = ?2, after_json = ?2 WHERE decision_key = ?1",
            params![admission.key, history_json(&decision)],
        )?;
        receipt
    };
    Ok(receipt)
}

/// The sources of a revision as the store holds them now.
pub(super) fn sources(
    conn: &Connection,
    expected: &[(i64, i64)],
    reader: Option<&Reader>,
) -> rusqlite::Result<Vec<Source>> {
    let mut found = Vec::new();
    let visibility = if reader.is_some() {
        " AND mc_memory_visible(category, sensitive, ?2)"
    } else {
        ""
    };
    let mut statement = conn.prepare_cached(&format!(
        "SELECT id, revision, level, owner_id, COALESCE(status, 'active'), content
           FROM memories WHERE id = ?1{visibility}"
    ))?;
    for (id, _) in expected {
        let chain = reader.map(Reader::sql_arg);
        let params: [&dyn rusqlite::ToSql; 2] = [id, &chain];
        let row = statement
            .query_row(&params[..if chain.is_some() { 2 } else { 1 }], |row| {
                Ok(Source {
                    id: row.get(0)?,
                    revision: row.get(1)?,
                    level: row.get(2)?,
                    owner: row.get(3)?,
                    status: row.get(4)?,
                    content: row.get(5)?,
                })
            })
            .optional()?;
        found.extend(row);
    }
    Ok(found)
}

/// Record that a revision failed before it changed anything: `retryable`
/// spends an attempt (a compare-and-swap loss, a check transport failure),
/// otherwise the fact stays pending (a gate or check refusal).
pub fn revision_failed(
    tx: &Transaction<'_>,
    decision: &Revision,
    fact_id: i64,
    reservation: Option<&Reservation>,
    reason: &str,
    retryable: bool,
) -> Result<Receipt, Error> {
    if let Some(existing) = read_receipt(tx, &decision.key)? {
        return Ok(existing);
    }
    check_reservation(tx, reservation)?;
    let request = Request {
        key: &decision.key,
        project: &decision.project,
        fact_id: Some(fact_id),
        operation: &decision.action,
    };
    Ok(failure(tx, &request, reason, retryable)?)
}

/// Commit a revision that passed its gates and checks
/// (`commitMemoryRevision`), after checking every source is still live at
/// the revision the decision read; one that moved is a compare-and-swap
/// loss and the fact is retried. `edit` rewrites the survivor; `merge`
/// rewrites the survivor and archives the other sources as superseded by
/// it; `replaces` inserts a new memory and archives the source as superseded
/// by it. A text another live memory of the category already has is refused,
/// and the fact stays pending with that memory named. When that memory has
/// passed its end, so that nobody reads it, it is shown again instead and
/// becomes the survivor that every source is archived for. Kept clauses keep
/// their evidence, and the survivor inherits the sources' safety assessment.
/// An `edit` or `replaces` writes the fact the summarized session learned, so its
/// memory records `line`, that session folder's git line; a `merge` survivor
/// carries the line its sources share, or none ([`crate::memory_line`]). It
/// ends when the last of its sources would, unless the merged text states an
/// end date of its own.
pub fn commit_revision(
    conn: &mut Connection,
    decision: &Revision,
    plan: &Plan,
    fact_id: i64,
    reservation: Option<&Reservation>,
    authority: Option<&crate::memory_levels::Authority>,
    line: Option<&crate::memory_line::Line>,
) -> Result<Receipt, Error> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = commit_revision_as(
        &tx,
        decision,
        plan,
        fact_id,
        reservation,
        authority,
        line,
        None,
    )?;
    tx.commit()?;
    Ok(receipt)
}

#[allow(clippy::too_many_arguments)]
pub fn commit_revision_as(
    tx: &Transaction<'_>,
    decision: &Revision,
    plan: &Plan,
    fact_id: i64,
    reservation: Option<&Reservation>,
    authority: Option<&crate::memory_levels::Authority>,
    line: Option<&crate::memory_line::Line>,
    reader: Option<&Reader>,
) -> Result<Receipt, Error> {
    if let Some(existing) = read_receipt(tx, &decision.key)? {
        return Ok(existing);
    }
    check_reservation(tx, reservation)?;
    let request = Request {
        key: &decision.key,
        project: &decision.project,
        fact_id: Some(fact_id),
        operation: &decision.action,
    };
    let current = sources(tx, &decision.expected, reader)?;
    let moved = current.len() != decision.expected.len()
        || decision.expected.iter().any(|(id, revision)| {
            !current.iter().any(|source| {
                source.id == *id
                    && source.revision == *revision
                    && in_scope(
                        source,
                        &decision.project,
                        decision.workspace.as_deref(),
                        authority.and_then(|authority| authority.staged_agent(&decision.project)),
                    )
                    && source.status != "archived"
            })
        });
    if moved {
        return Ok(failure(tx, &request, "cas_loss", true)?);
    }
    // The gates refuse this before any check is sent; a merge never joins
    // memories filed at different levels.
    if decision.action == "merge" && mixed_levels(&current) {
        return Ok(failure(tx, &request, "merge_mixed_levels", false)?);
    }
    // A replacement's sources must share one owner, which the new row takes.
    let owner = if decision.action == "replaces" {
        let ids: Vec<i64> = current.iter().map(|source| source.id).collect();
        match crate::memory_levels::merge_owner(tx, &ids) {
            Ok(owner) => owner,
            Err(error)
                if crate::memory_levels::refusal_code(&error).as_deref()
                    == Some("merge_owner_mismatch") =>
            {
                return Ok(failure(tx, &request, "merge_owner_mismatch", false)?);
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    let mut before: Vec<Option<Value>> = Vec::new();
    for source in &current {
        before.push(history_snapshot(tx, source.id)?);
    }
    let line = if decision.action == "merge" {
        crate::memory_line::shared(
            tx,
            &current.iter().map(|source| source.id).collect::<Vec<_>>(),
        )?
    } else {
        line.cloned()
    };
    let survivor =
        get_memory(tx, decision.survivor)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let source_ids: Vec<i64> = current.iter().map(|source| source.id).collect();
    if !crate::memory_writes::background_category_allowed(tx, &source_ids, &survivor.category_id)? {
        return Ok(failure(tx, &request, "category_visibility_widened", false)?);
    }
    // Live memories are unique per owner, category and text, so writing a
    // repeat would fail the store and with it the rest of the reply.
    let hash = normalized_hash(&decision.final_text);
    let repeated = crate::memory_writes::person::live_duplicate(
        tx,
        &crate::memory_writes::person::OwnerRef {
            level: survivor.level.clone(),
            owner_id: survivor.owner_id.clone(),
        },
        &survivor.category_id,
        &hash,
        survivor.id,
    )?
    // The other sources are archived below, before the text is written.
    .filter(|id| !source_ids.contains(id));
    // A repeat that has ended is hidden from every reader. Refusing the
    // decision would keep the old text in the memory block and the right one
    // out of it, and the receipt is final. So the ended memory is shown again
    // and takes the sources' place, unless this session may not see it.
    let ended = match repeated {
        Some(id) if crate::memory_writes::has_ended(tx, id)? => match reader {
            Some(reader) => crate::memory_writes::get_agent_memory(tx, id, reader)?,
            None => get_memory(tx, id)?,
        },
        _ => None,
    };
    let ended_before = match &ended {
        Some(ended) => history_snapshot(tx, ended.id)?,
        None => None,
    };
    if let Some(repeated) = repeated.filter(|_| ended.is_none()) {
        return Ok(record(
            tx,
            &request,
            Receipt::new(
                "decided_pending",
                TEXT_REPEATS,
                Some(repeated),
                adoption(request.operation),
            ),
        )?);
    }
    // The sources that don't stay leave first: one of them may hold the text
    // the survivor takes. Each memory's revision rises before the rest of its
    // change, so the whole change is captured for the user's other computers
    // under that one new revision ([`crate::replica`]).
    let replaced = |source: &Source| {
        ended.is_some() || decision.action == "replaces" || source.id != survivor.id
    };
    for source in current.iter().filter(|source| replaced(source)) {
        let row = get_memory(tx, source.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tx.execute(
            "UPDATE memories SET revision = revision + 1 WHERE id = ?1",
            params![source.id],
        )?;
        archive(tx, &row, Some(&decision.action))?;
        tx.execute(
            "DELETE FROM memory_embeddings WHERE memory_id = ?1",
            params![source.id],
        )?;
    }
    let survivor_id = if let Some(ended) = &ended {
        seen_again(tx, ended.id)?;
        if let Some(before) = &ended_before {
            carry_evidence(tx, before)?;
        }
        // It ends when the last source would, as any survivor does. If the
        // sources have ended too, that would hide it again, so it takes the
        // end a new memory would have.
        let expiry = match crate::memory_levels::Expiry::replacing_rows(tx, &source_ids)? {
            crate::memory_levels::Expiry::At(end) if end <= now_ms() => {
                crate::memory_levels::Expiry::of_category(
                    crate::memory_levels::categories(authority),
                    &survivor.category,
                )
            }
            expiry => expiry,
        };
        crate::memory_writes::renew_end(tx, ended.id, expiry)?;
        if let Some(date) = &decision.expires {
            set_end_date(tx, ended.id, date)?;
        }
        ended.id
    } else if decision.action == "replaces" {
        let expires: Option<i64> = tx.query_row(
            "SELECT expires_at FROM memories WHERE id = ?1",
            params![survivor.id],
            |row| row.get(0),
        )?;
        let placer = crate::memory_levels::Placer {
            authority,
            ordinals: &[],
        };
        // A replacement stays filed where the memory it replaces was, and
        // ends when it did.
        let new_row = crate::memory_levels::NewRow::replacing(
            &placer,
            &decision.project,
            owner.as_ref(),
            survivor.category_id.clone(),
            expires.map_or(
                crate::memory_levels::Expiry::Never,
                crate::memory_levels::Expiry::At,
            ),
        )?;
        let inserted = insert_memory(
            tx,
            &new_row,
            &decision.project,
            &survivor.category,
            &decision.final_text,
            "",
            "historian",
            None,
        )?;
        tx.execute(
            "UPDATE memories SET expires_at = ?2, source_session_id = NULL WHERE id = ?1",
            params![inserted.id, expires],
        )?;
        if let Some(date) = &decision.expires {
            set_end_date(tx, inserted.id, date)?;
        }
        inserted.id
    } else {
        survivor.id
    };
    let survivor_revision = if let Some(ended) = &ended {
        ended.revision + 1
    } else if decision.action == "replaces" {
        1
    } else {
        decision
            .expected
            .iter()
            .find(|(id, _)| *id == survivor_id)
            .map_or(1, |(_, revision)| revision + 1)
    };
    let kept: std::collections::BTreeSet<String> = plan
        .kept
        .iter()
        .map(|operand| lifecycle_text_hash(&operand.text))
        .collect();
    let mut inherited: Vec<(String, String)> = Vec::new();
    for source in &current {
        let mut statement = tx.prepare_cached(
            "SELECT text_hash, evidence_json FROM memory_clause_evidence WHERE memory_id = ?1 AND revision = ?2",
        )?;
        let rows = statement.query_map(params![source.id, source.revision], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            inherited.push(row?);
        }
    }
    for source in &current {
        if source.id == survivor_id {
            tx.execute(
                "UPDATE memories SET revision = revision + 1 WHERE id = ?1",
                params![source.id],
            )?;
            update_content(tx, source.id, &decision.final_text, &hash)?;
            if decision.action == "merge" {
                crate::memory_levels::Expiry::replacing_rows(tx, &source_ids)?
                    .write(tx, source.id)?;
            }
            if let Some(date) = &decision.expires {
                set_end_date(tx, source.id, date)?;
            }
        } else {
            tx.execute(
                "UPDATE memories SET superseded_by_memory_id = ?2 WHERE id = ?1",
                params![source.id, survivor_id],
            )?;
            tx.execute(
                "INSERT INTO memory_successor_links(source_id, successor_id, decision_key) VALUES (?1, ?2, ?3)",
                params![source.id, survivor_id, decision.key],
            )?;
        }
    }
    for clause in split_memory_clauses(&decision.final_text) {
        let hash = lifecycle_text_hash(&clause.text);
        if !kept.contains(&hash) {
            continue;
        }
        let evidence: Vec<Value> = inherited
            .iter()
            .filter(|(text_hash, _)| *text_hash == hash)
            .filter_map(|(_, json)| serde_json::from_str(json).ok())
            .collect();
        if !evidence.is_empty() {
            // A memory shown again kept the evidence it had for its text.
            tx.execute(
                "INSERT OR IGNORE INTO memory_clause_evidence(memory_id, revision, clause_ordinal, text_hash, evidence_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![survivor_id, survivor_revision, clause.ordinal as i64, hash, Value::from(evidence).to_string()],
            )?;
        }
    }
    crate::memory_line::stamp(tx, survivor_id, line.as_ref())?;
    crate::memory_writes::inherit_sensitivity(tx, survivor_id, &source_ids)?;
    // A memory shown again keeps the assessment it had, besides the sources'.
    let assessed: Vec<i64> = source_ids
        .iter()
        .copied()
        .chain(ended.iter().map(|ended| ended.id))
        .collect();
    crate::memory_writes::inherit_safety(tx, survivor_id, &assessed)?;
    let mut after: Vec<Option<Value>> = Vec::new();
    for source in &current {
        after.push(history_snapshot(tx, source.id)?);
    }
    if !current.iter().any(|source| source.id == survivor_id) {
        before.push(ended_before);
        after.push(history_snapshot(tx, survivor_id)?);
    }
    let scope = if crate::memory_levels::is_agent_staging_key(request.project)
        && current[0].level == "workspace"
    {
        current[0].owner.as_str()
    } else {
        request.project
    };
    let receipt = record_in_scope(
        tx,
        &request,
        Receipt::new("applied", &decision.action, Some(survivor_id), Some("live")),
        scope,
    )?;
    let history = record_history(
        tx,
        &History {
            key: &decision.key,
            project: &decision.project,
            writer: "historian",
            operation: &decision.action,
            reason: &decision.action,
            now: now_ms(),
            before: &before,
            after: &after,
            source_ids: &current.iter().map(|source| source.id).collect::<Vec<_>>(),
            survivor_id: Some(survivor_id),
            evidence: serde_json::to_value(&plan.spans).expect("spans serialize"),
        },
    )?;
    tx.execute(
        "UPDATE memory_journal SET before_json = ?2, after_json = ?2 WHERE decision_key = ?1",
        params![decision.key, history_json(&history)],
    )?;
    Ok(receipt)
}

#[cfg(test)]
#[path = "applier_expiry_tests.rs"]
mod expiry_tests;

#[cfg(test)]
#[path = "applier_tests.rs"]
mod tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "applier_fixture_tests.rs"]
pub mod test_support;
