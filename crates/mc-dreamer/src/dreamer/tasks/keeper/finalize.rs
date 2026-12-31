//! Apply a keeper session's saved verdicts and write their receipts.
//! Recovery uses the stored session and checks evidence against the project's
//! current worktrees. It does not need to start a model session.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::{Days, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Map, Value};

use super::gate::{self, Kind, Refusal, Row, TextError, Verdict};
use super::lines::{Line, Lines};
use super::merge::{self, Group};
use super::mirror::WatchedFile;
use super::session::{atomic, display, Key};
use super::until::PRIOR_EXPIRY;
use crate::context_db::ContextDb;
use crate::memory_profile::visibility::Reader;
use crate::memory_writes::{
    archive, archive_copies, archive_outdated_copies, get_memory, history_json, history_snapshot,
    normalized_hash, record_history, update_content, History, MemoryRow,
};
use crate::summary::two_pass::envelope::end_of_date_ms;

pub(crate) struct Policy<'a> {
    pub(crate) branches: &'a [String],
    pub(crate) listed: &'a dyn Fn(&str) -> bool,
    pub(crate) today: NaiveDate,
    pub(crate) now: i64,
    pub(crate) reader: &'a Reader,
    /// The categories the pack's keeper task reviews ([`gate::categories`]).
    pub(crate) categories: &'a [String],
    /// The confidence a row-changing verdict needs to apply itself
    /// (`dreamer.tasks.keeper.apply_min_confidence`); 101 proposes everything.
    pub(crate) apply_min_confidence: u64,
}

struct Logical {
    project: String,
    pass_date: NaiveDate,
    folder: PathBuf,
    shown: Vec<Line>,
}

pub(crate) struct Saved {
    pub(crate) verdict: Verdict,
    pub(crate) payload: Value,
    pub(crate) evidence: Value,
    pub(crate) watched: Vec<WatchedFile>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    BeforeCommit,
    AfterCommit,
}

/// Normal completion and recovery use the same path. Revoke the model's
/// tool access first; during scheduling, hold the project's pass lock so
/// another session cannot start while this one is still being finalized.
pub(crate) fn session(db: &ContextDb, key: &Key, policy: Policy<'_>) -> Result<(), String> {
    finish(db, key, policy, |_, _| Ok(()))
}

fn finish(
    db: &ContextDb,
    key: &Key,
    policy: Policy<'_>,
    mut checkpoint: impl FnMut(&[i64], Boundary) -> Result<(), String>,
) -> Result<(), String> {
    let loaded = db.with_connection(|conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(display)?;
        let loaded = load(&tx, key, &policy)?;
        tx.commit().map_err(display)?;
        Ok::<_, String>(loaded)
    })?;
    let Some(StoredSession { logical, saved }) = loaded else {
        return Ok(());
    };
    let verdicts = saved.iter().map(|(&id, row)| (id, &row.verdict)).collect();
    for group in merge::groups(&verdicts) {
        let current = Lines::discover(&logical.folder, policy.branches).ok();
        let batch = Batch {
            key,
            logical: &logical,
            group: &group,
            saved: &saved,
            current: current.as_ref(),
            policy: &policy,
        };
        match batch.transaction(db, &mut checkpoint, None)? {
            Outcome::Disabled => return Ok(()),
            Outcome::Refuse(reason) => {
                if matches!(
                    batch.transaction(db, &mut checkpoint, Some(reason))?,
                    Outcome::Disabled
                ) {
                    return Ok(());
                }
            }
            Outcome::Written | Outcome::Skip => {}
        }
    }
    atomic(db, |tx| {
        if (policy.listed)(&logical.project) {
            set_finalized(tx, key)
        } else {
            close_disabled(tx, key)
        }
    })
}

struct StoredSession {
    logical: Logical,
    saved: BTreeMap<i64, Saved>,
}

fn load(
    conn: &Transaction<'_>,
    key: &Key,
    policy: &Policy<'_>,
) -> Result<Option<StoredSession>, String> {
    let logical = conn
        .query_row(
            "SELECT p.project_id,p.pass_date,p.project_folder,s.shown_lines_json
               FROM keeper_sessions s JOIN keeper_passes p USING(run_id)
              WHERE s.run_id=?1 AND s.session_index=?2 AND s.status='started'",
            params![key.run, key.index],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(display)?;
    let Some((project, date, folder, shown)) = logical else {
        return Ok(None);
    };
    let logical = Logical {
        project,
        pass_date: date.parse().map_err(display)?,
        folder: folder.into(),
        shown: serde_json::from_str(&shown).map_err(display)?,
    };
    if input_deleted(conn, key, policy.now)? || !(policy.listed)(&logical.project) {
        close_disabled(conn, key)?;
        return Ok(None);
    }
    // Drop a whole merge group if one of its rows isn't readable. Checking
    // the links before loading the payload avoids reading private evidence.
    conn.execute(
        "WITH RECURSIVE links (source,target) AS (
           SELECT memory_id,survivor_id FROM keeper_verdicts WHERE run_id=?1 AND session_index=?2
         ), blocked (id) AS (
           SELECT m.id FROM memories m
            WHERE m.id IN (SELECT source FROM links UNION SELECT target FROM links)
              AND NOT (m.level='project' AND m.owner_id=?3 AND mc_memory_visible(m.category,m.sensitive,?4))
           UNION SELECT source FROM links JOIN blocked ON target=blocked.id
           UNION SELECT target FROM links JOIN blocked ON source=blocked.id WHERE target IS NOT NULL
         )
         DELETE FROM keeper_verdicts AS v WHERE v.run_id=?1 AND v.session_index=?2
           AND v.memory_id IN (SELECT id FROM blocked)
           AND NOT EXISTS (SELECT 1 FROM keeper_receipts r WHERE r.run_id=v.run_id
               AND r.session_index=v.session_index AND r.memory_id=v.memory_id)",
        params![key.run,key.index,logical.project,policy.reader.sql_arg()],
    ).map_err(display)?;
    let mut statement = conn
        .prepare_cached(
            "SELECT memory_id,survivor_id,verdict_json,route_json,watched_files_json
           FROM keeper_verdicts v WHERE run_id=?1 AND session_index=?2
             AND NOT EXISTS (SELECT 1 FROM memories m WHERE m.id IN (v.memory_id,v.survivor_id)
                 AND NOT (m.level='project' AND m.owner_id=?3 AND mc_memory_visible(m.category,m.sensitive,?4)))",
        )
        .map_err(display)?;
    let mut rows = statement
        .query(params![
            key.run,
            key.index,
            logical.project,
            policy.reader.sql_arg()
        ])
        .map_err(display)?;
    let mut saved = BTreeMap::new();
    while let Some(row) = rows.next().map_err(display)? {
        let id = row.get(0).map_err(display)?;
        let survivor: Option<i64> = row.get(1).map_err(display)?;
        let payload: Value = parse_column(row, 2)?;
        let verdict: Verdict = serde_json::from_value(payload.clone()).map_err(display)?;
        if verdict.id != id
            || verdict.into != survivor
            || (verdict.kind == Kind::Merge) != survivor.is_some()
        {
            return Err(format!("inconsistent saved keeper verdict for memory {id}"));
        }
        let route: Value = parse_column(row, 3)?;
        let watched = parse_column(row, 4)?;
        let evidence = json!({
            "id": id, "verdict": verdict.kind.name(), "confidence": verdict.confidence,
            "note": verdict.note, "proof": payload["proof"], "evidence": payload["evidence"], "route": route,
        });
        saved.insert(
            id,
            Saved {
                verdict,
                payload,
                evidence,
                watched,
            },
        );
    }
    Ok(Some(StoredSession { logical, saved }))
}

fn input_deleted(tx: &Transaction<'_>, key: &Key, now: i64) -> Result<bool, String> {
    let run = crate::dreamer::store::runner_name(tx, &key.run).map_err(display)?;
    let name = format!("keeper-{run}-{}", key.index);
    mc_db::side_chats::keeper_input_deleted(tx, &name, now).map_err(display)
}

fn parse_column<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    col: usize,
) -> Result<T, String> {
    serde_json::from_str(&row.get::<_, String>(col).map_err(display)?).map_err(display)
}

fn set_finalized(tx: &Transaction<'_>, key: &Key) -> Result<(), String> {
    tx.execute(
        "UPDATE keeper_sessions SET status='finalized' WHERE run_id=?1 AND session_index=?2 AND status='started'",
        params![key.run,key.index],
    ).map_err(display)?;
    Ok(())
}

fn close_disabled(tx: &Transaction<'_>, key: &Key) -> Result<(), String> {
    tx.execute(
        "DELETE FROM keeper_verdicts AS v WHERE v.run_id=?1 AND (v.session_index=?2 OR EXISTS
             (SELECT 1 FROM keeper_sessions s WHERE s.run_id=v.run_id AND s.session_index=v.session_index AND s.status='planned'))
          AND NOT EXISTS (SELECT 1 FROM keeper_receipts r WHERE r.run_id=v.run_id AND r.session_index=v.session_index AND r.memory_id=v.memory_id)",
        params![key.run,key.index],
    ).map_err(display)?;
    tx.execute(
        "UPDATE keeper_sessions SET status='closed' WHERE run_id=?1 AND
             (status='planned' OR (session_index=?2 AND status='started'))",
        params![key.run, key.index],
    )
    .map_err(display)?;
    tx.execute(
        "UPDATE keeper_session_memories SET reserved=0 WHERE run_id=?1 AND reserved=1",
        [&key.run],
    )
    .map_err(display)?;
    tx.execute(
        "UPDATE keeper_passes SET status='closed' WHERE run_id=?1 AND status='open'",
        [&key.run],
    )
    .map_err(display)?;
    Ok(())
}

struct Batch<'a> {
    key: &'a Key,
    logical: &'a Logical,
    group: &'a Group,
    saved: &'a BTreeMap<i64, Saved>,
    current: Option<&'a Lines>,
    policy: &'a Policy<'a>,
}

enum Outcome {
    Written,
    Skip,
    Disabled,
    Refuse(Refusal),
}

impl Batch<'_> {
    fn transaction(
        &self,
        db: &ContextDb,
        checkpoint: &mut impl FnMut(&[i64], Boundary) -> Result<(), String>,
        refusal: Option<Refusal>,
    ) -> Result<Outcome, String> {
        db.with_connection(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(display)?;
            if input_deleted(&tx, self.key, self.policy.now)? || !(self.policy.listed)(&self.logical.project) {
                close_disabled(&tx, self.key)?;
                tx.commit().map_err(display)?;
                return Ok(Outcome::Disabled);
            }
            let pending = self.pending(&tx)?;
            if pending.is_empty() {
                return Ok(Outcome::Skip);
            }
            for id in pending.iter().copied().chain(pending.iter().filter_map(|id| self.saved[id].verdict.into)) {
                if gate::readable(&tx, &self.logical.project, id, self.policy.reader).map_err(display)? == Some(false) {
                    for id in &pending {
                        tx.execute("DELETE FROM keeper_verdicts WHERE run_id=?1 AND session_index=?2 AND memory_id=?3",
                            params![self.key.run,self.key.index,id]).map_err(display)?;
                    }
                    tx.commit().map_err(display)?;
                    return Ok(Outcome::Skip);
                }
            }
            if let Some(reason) = refusal {
                self.refuse(&tx, &pending, reason)?;
            } else {
                let result = if pending.len() != self.group.ids.len() {
                    // A delete can purge a saved verdict while leaving other
                    // members. The remaining members must not apply alone.
                    Outcome::Refuse(Refusal::Stale)
                } else {
                    self.apply(&tx, &pending)?
                };
                if let Outcome::Refuse(_) = result {
                    // The refusal gets a receipt in a new transaction, after
                    // any unrecordable writes have rolled all the way back.
                    return Ok(result);
                }
            }
            checkpoint(&pending, Boundary::BeforeCommit)?;
            tx.commit().map_err(display)?;
            checkpoint(&pending, Boundary::AfterCommit)?;
            Ok(Outcome::Written)
        })
    }

    fn pending(&self, tx: &Transaction<'_>) -> Result<Vec<i64>, String> {
        let mut stmt = tx.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM keeper_verdicts v JOIN keeper_sessions s USING(run_id,session_index)
               WHERE v.run_id=?1 AND v.session_index=?2 AND v.memory_id=?3 AND s.status='started'
                 AND NOT EXISTS (SELECT 1 FROM keeper_receipts r WHERE r.run_id=v.run_id
                     AND r.session_index=v.session_index AND r.memory_id=v.memory_id))",
        ).map_err(display)?;
        let mut pending = Vec::new();
        for &id in &self.group.ids {
            if stmt
                .query_row(params![self.key.run, self.key.index, id], |r| {
                    r.get::<_, bool>(0)
                })
                .map_err(display)?
            {
                pending.push(id);
            }
        }
        Ok(pending)
    }

    fn apply(&self, tx: &Transaction<'_>, ids: &[i64]) -> Result<Outcome, String> {
        let survivors: BTreeSet<_> = ids
            .iter()
            .filter_map(|id| self.saved[id].verdict.into)
            .collect();
        let affected: BTreeSet<_> = ids
            .iter()
            .copied()
            .chain(survivors.iter().copied())
            .collect();
        let mut rows = BTreeMap::new();
        for id in affected {
            if let Some(row) =
                gate::row(tx, &self.logical.project, id, self.policy.reader).map_err(display)?
            {
                rows.insert(id, row);
            }
        }
        // A person's edit also bumps the revision. Check protection first
        // so protected rows are reported as protected, not as stale.
        let protected = |id: &i64| rows.get(id).is_some_and(|row| row.protected);
        if survivors.iter().any(protected) {
            return Ok(Outcome::Refuse(Refusal::ProtectedSurvivor));
        }
        if ids.iter().any(protected) {
            return Ok(Outcome::Refuse(Refusal::Protected));
        }
        if self.group.graph_conflict {
            return Ok(Outcome::Refuse(Refusal::MergeConflict));
        }
        if survivors.iter().any(|id| {
            rows.get(id)
                .is_some_and(|row| !row.in_categories(self.policy.categories))
        }) {
            return Ok(Outcome::Refuse(Refusal::IneligibleSurvivor));
        }
        for id in ids.iter().chain(&survivors) {
            let Some(row) = rows.get(id) else {
                return Ok(Outcome::Refuse(Refusal::Stale));
            };
            if !row.active(&self.logical.project, self.policy.now)
                || !row.in_categories(self.policy.categories)
                || !self.observed(tx, row)?
            {
                return Ok(Outcome::Refuse(Refusal::Stale));
            }
        }

        let mut decisions = Vec::new();
        for id in ids {
            let saved = &self.saved[id];
            let verdict = &saved.verdict;
            let source = &rows[id];
            let survivor = verdict.into.map(|id| &rows[&id]);
            if source.open_proposal {
                return Ok(Outcome::Refuse(Refusal::OpenProposal));
            }
            if !gate::watched_unchanged(&saved.watched, self.current) {
                return Ok(Outcome::Refuse(Refusal::ChangedFile));
            }
            if let Some(text) = verdict.new_text.as_deref() {
                if let Err(error) =
                    gate::text(tx, &survivor.unwrap_or(source).memory, text).map_err(display)?
                {
                    return Ok(Outcome::Refuse(match error {
                        TextError::Length => Refusal::Text,
                        TextError::Duplicate(_) => Refusal::Duplicate,
                    }));
                }
            }
            if verdict.until_date.is_some_and(|date| {
                date < self.policy.today || end_of_date_ms(&date.to_string()).is_none()
            }) {
                return Ok(Outcome::Refuse(Refusal::EndDate));
            }
            decisions.push(
                gate::proposal_reason(
                    tx,
                    verdict,
                    source,
                    survivor,
                    &self.logical.shown,
                    self.current,
                    self.policy.today,
                    self.policy.apply_min_confidence,
                )
                .map_err(display)?,
            );
        }

        let mut items = BTreeMap::new();
        for (id, proposed) in ids.iter().zip(&decisions) {
            if proposed.is_some() {
                continue;
            }
            let saved = &self.saved[id];
            let verdict = &saved.verdict;
            match verdict.kind {
                Kind::Keep => {
                    tx.execute(
                        "UPDATE memories SET verified_at=?2 WHERE id=?1",
                        params![id, self.policy.now],
                    )
                    .map_err(display)?;
                }
                Kind::Unsure => {
                    items.insert(*id, ("undecided", item(verdict, &verdict.note)));
                }
                _ => {
                    let decision_key =
                        format!("dream-run:{}:keeper:{}:{id}", self.key.run, self.key.index);
                    let change = Change {
                        verdict,
                        key: &decision_key,
                        project: &self.logical.project,
                        evidence: saved.evidence.clone(),
                        today: self.policy.today,
                        now: self.policy.now,
                        writer: Writer::Keeper,
                    };
                    let Some(record) = write_change(tx, change).map_err(display)? else {
                        return Ok(Outcome::Refuse(Refusal::Unrecordable));
                    };
                    items.insert(*id, ("change", record));
                }
            }
        }

        // The group saw the old revisions and open proposals, but proposals
        // made here must target the revisions left by all of its writes.
        for (&id, proposed) in ids.iter().zip(decisions) {
            let saved = &self.saved[&id];
            let current = gate::row(tx, &self.logical.project, id, self.policy.reader)
                .map_err(display)?
                .ok_or("keeper memory vanished")?;
            if let Some(reason) = &proposed {
                let target = saved
                    .verdict
                    .into
                    .map(|target| get_memory(tx, target))
                    .transpose()
                    .map_err(display)?
                    .flatten();
                let record = proposal(
                    tx,
                    &self.logical.project,
                    saved,
                    &current,
                    target.as_ref(),
                    reason.as_str(),
                )?;
                items.insert(id, ("proposal", record));
            }
            write_state(
                tx,
                &self.logical.project,
                &current,
                saved,
                self.policy.today,
                State::Judged,
            )?;
            self.receipt(
                tx,
                id,
                if proposed.is_some() {
                    "proposed"
                } else {
                    "applied"
                },
            )?;
        }
        for id in ids {
            if let Some((kind, payload)) = items.get(id) {
                let members = [Some(*id), self.saved[id].verdict.into];
                self.list_item(tx, kind, payload, members.into_iter().flatten())?;
            }
        }
        Ok(Outcome::Written)
    }

    fn observed(&self, tx: &Transaction<'_>, row: &Row) -> Result<bool, String> {
        tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM keeper_session_memories WHERE run_id=?1 AND session_index=?2
                AND memory_id=?3 AND revision=?4 AND conflicting=0)",
            params![self.key.run,self.key.index,row.memory.id,row.memory.revision],
            |r| r.get(0),
        ).map_err(display)
    }

    fn refuse(&self, tx: &Transaction<'_>, ids: &[i64], reason: Refusal) -> Result<(), String> {
        let mut record = item(&self.saved[&ids[0]].verdict, reason.reason());
        let mut members = BTreeSet::new();
        let mut verdicts = Vec::new();
        for id in ids {
            let saved = &self.saved[id];
            members.insert(*id);
            members.extend(saved.verdict.into);
            if let Some(row) =
                gate::row(tx, &self.logical.project, *id, self.policy.reader).map_err(display)?
            {
                if row.active(&self.logical.project, self.policy.now)
                    && row.in_categories(self.policy.categories)
                {
                    write_state(
                        tx,
                        &self.logical.project,
                        &row,
                        saved,
                        self.policy.today,
                        State::Refused(reason),
                    )?;
                }
            }
            self.receipt(tx, *id, "refused")?;
            verdicts.push(item(&saved.verdict, reason.reason()));
        }
        if ids.len() > 1 {
            record["ids"] = json!(ids);
            record["members"] = json!(verdicts);
        }
        self.list_item(tx, "undecided", &record, members)
    }

    fn receipt(&self, tx: &Transaction<'_>, id: i64, status: &str) -> Result<(), String> {
        tx.execute(
            "INSERT INTO keeper_receipts(run_id,session_index,memory_id,status) VALUES (?1,?2,?3,?4)",
            params![self.key.run,self.key.index,id,status],
        ).map_err(display)?;
        Ok(())
    }

    fn list_item(
        &self,
        tx: &Transaction<'_>,
        kind: &str,
        payload: &Value,
        members: impl IntoIterator<Item = i64>,
    ) -> Result<(), String> {
        tx.execute(
            "INSERT INTO keeper_list_items(project_id,pass_date,kind,payload_json) VALUES (?1,?2,?3,?4)",
            params![self.logical.project,self.logical.pass_date.to_string(),kind,payload.to_string()],
        ).map_err(display)?;
        let item = tx.last_insert_rowid();
        for id in members {
            tx.execute(
                "INSERT INTO keeper_list_item_memories(item_id,memory_id) VALUES (?1,?2)",
                params![item, id],
            )
            .map_err(display)?;
        }
        Ok(())
    }
}

fn item(verdict: &Verdict, reason: &str) -> Value {
    let mut payload = json!({
        "id": verdict.id, "verdict": verdict.kind.name(), "confidence": verdict.confidence,
        "reason": reason,
    });
    if let Some(id) = verdict.into {
        payload["into"] = json!(id);
    }
    if let Some(until) = &verdict.until {
        payload["until"] = json!(until);
    }
    if let Some(date) = verdict.until_date {
        payload["until_date"] = json!(date.to_string());
    }
    payload
}

fn proposal(
    tx: &Transaction<'_>,
    project: &str,
    saved: &Saved,
    source: &Row,
    survivor: Option<&crate::memory_writes::MemoryRow>,
    reason: &str,
) -> Result<Value, String> {
    let verdict = &saved.verdict;
    let number: i64 = tx.query_row(
        "INSERT INTO keeper_proposals(project_id,memory_id,memory_revision,survivor_id,survivor_revision,
            verdict_kind,payload_json,evidence_json,watched_files_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
            RETURNING proposal_id",
        params![project,verdict.id,source.memory.revision,verdict.into,survivor.map(|row|row.revision),
            verdict.kind.name(),saved.payload.to_string(),saved.evidence.to_string(),json!(saved.watched).to_string()],
        |r|r.get(0),
    ).map_err(display)?;
    let mut record = item(verdict, reason);
    record["proposal_id"] = json!(number);
    record["old_text"] = json!(survivor.unwrap_or(&source.memory).content);
    record["new_text"] = json!(verdict.new_text);
    record["evidence"] = saved.evidence.clone();
    Ok(record)
}

#[derive(Clone, Copy)]
pub(crate) enum State {
    Judged,
    Refused(Refusal),
}

/// Record the verdict on a memory; the answer is the date of its next look.
pub(crate) fn write_state(
    tx: &Transaction<'_>,
    project: &str,
    row: &Row,
    saved: &Saved,
    today: NaiveDate,
    state: State,
) -> Result<NaiveDate, String> {
    let has_end = metadata(row.memory.metadata_json.as_deref())
        .get("until")
        .and_then(|until| until["condition"].as_str())
        .is_some_and(|condition| !condition.trim().is_empty());
    let (verdict, days) = match state {
        State::Refused(reason) => ("refused", reason.next_look_days()),
        State::Judged if has_end => (saved.verdict.kind.name(), 30),
        State::Judged if saved.verdict.kind == Kind::Keep => {
            let previous: i64 = tx.query_row(
                "SELECT interval_days FROM keeper_memory_state WHERE memory_id=?1 AND project_id=?2
                    AND last_verdict='keep' AND last_revision=?3",
                params![row.memory.id,project,row.memory.revision], |r|r.get(0),
            ).optional().map_err(display)?.unwrap_or(7);
            ("keep", (previous.clamp(1, 180) * 2).min(180) as u64)
        }
        State::Judged => (saved.verdict.kind.name(), 14),
    };
    let next = today
        .checked_add_days(Days::new(days))
        .ok_or("keeper next-look date is out of range")?;
    // A file change cannot cure an unrecordable row or an ineligible or
    // protected survivor. Drop the watches so only a new memory revision
    // can end this refusal's 14-day deferral early.
    let watched = if matches!(state, State::Refused(reason) if reason.next_look_days() > 0) {
        "[]".to_owned()
    } else {
        json!(saved.watched).to_string()
    };
    tx.execute(
        "INSERT INTO keeper_memory_state(memory_id,project_id,next_look_date,interval_days,last_verdict,
             last_confidence,last_revision,watched_files_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
          ON CONFLICT(memory_id) DO UPDATE SET project_id=excluded.project_id,next_look_date=excluded.next_look_date,
             interval_days=excluded.interval_days,last_verdict=excluded.last_verdict,last_confidence=excluded.last_confidence,
             last_revision=excluded.last_revision,watched_files_json=excluded.watched_files_json,too_large_revision=NULL",
        params![row.memory.id,project,next.to_string(),days.max(1) as i64,verdict,saved.verdict.confidence,row.memory.revision,watched],
    ).map_err(display)?;
    Ok(next)
}

/// The metadata key of [`write_kept`]'s mark.
pub(super) const KEPT: &str = "keeper_kept";

/// Mark on the memory itself that somebody kept its present text, so that no
/// computer's keeper asks about it before `until`. The mark holds only while
/// the memory has that text.
pub(super) fn write_kept(
    tx: &Transaction<'_>,
    row: &Row,
    until: NaiveDate,
    now: i64,
) -> Result<(), String> {
    let mut metadata = metadata(row.memory.metadata_json.as_deref());
    metadata.insert(
        KEPT.into(),
        json!({"text": row.memory.normalized_hash, "until": until.to_string()}),
    );
    tx.execute(
        "UPDATE memories SET verified_at=?2, metadata_json=?3 WHERE id=?1",
        params![row.memory.id, now, Value::Object(metadata).to_string()],
    )
    .map_err(display)?;
    // On a computer that shares memories, the write above raised the revision.
    tx.execute(
        "UPDATE keeper_memory_state
            SET last_revision=(SELECT revision FROM memories WHERE id=?1) WHERE memory_id=?1",
        [row.memory.id],
    )
    .map_err(display)?;
    Ok(())
}

fn metadata(raw: Option<&str>) -> Map<String, Value> {
    raw.and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

pub enum Writer {
    Keeper,
    Accept,
}

pub struct Change<'a> {
    pub verdict: &'a Verdict,
    pub key: &'a str,
    pub project: &'a str,
    pub evidence: Value,
    pub today: NaiveDate,
    pub now: i64,
    pub writer: Writer,
}

/// Apply a checked mutating verdict and record the full decision. `None`
/// means a snapshot is missing; the caller must roll back the transaction.
/// Proposal accepts use this same operation after checking hard rules and
/// marking their own proposal accepted, so the write supersedes only the
/// other proposals that name a changed row.
pub fn write_change(
    tx: &Transaction<'_>,
    mut change: Change<'_>,
) -> rusqlite::Result<Option<Value>> {
    let verdict = change.verdict;
    let ids: Vec<_> = [Some(verdict.id), verdict.into]
        .into_iter()
        .flatten()
        .collect();
    let before = snapshots(tx, &ids)?;
    if before.is_none() {
        return Ok(None);
    }
    let source = get_memory(tx, verdict.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let new_text = verdict
        .new_text
        .as_deref()
        .map(crate::dreamer::tasks::verify::manifest::js_trim);
    let mut old_text = source.content.clone();
    // Each memory's revision rises before the rest of its change, so on a
    // computer that shares memories the whole change is captured under that
    // one new revision ([`crate::replica`]). Raised afterwards, it would be
    // counted twice.
    for id in &ids {
        tx.execute("UPDATE memories SET revision=revision+1 WHERE id=?1", [id])?;
    }
    // An agent that accepts a proposal changes the memory like with its own
    // tool, so the hidden copies follow. The keeper itself changes only the
    // memory it decided on.
    let replaces = |memory: &MemoryRow| match (new_text, &change.writer) {
        (Some(text), Writer::Accept) => {
            archive_outdated_copies(tx, memory, &memory.category_id, text, false)
        }
        _ => Ok(()),
    };
    match verdict.kind {
        Kind::Retire => archive(tx, &source, Some(&verdict.note))?,
        Kind::Merge => {
            let id = verdict.into.ok_or(rusqlite::Error::InvalidQuery)?;
            let survivor = get_memory(tx, id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            replaces(&survivor)?;
            merge::apply(
                tx,
                &source,
                &survivor,
                change.key,
                &verdict.note,
                new_text,
                change.now,
            )?;
            old_text = survivor.content;
        }
        Kind::Rewrite | Kind::Shorten => {
            let text = new_text.ok_or(rusqlite::Error::InvalidQuery)?;
            replaces(&source)?;
            update_content(tx, source.id, text, &normalized_hash(text))?;
        }
        Kind::End => set_end(tx, verdict, source.metadata_json.as_deref())?,
        Kind::Keep | Kind::Unsure => return Err(rusqlite::Error::InvalidQuery),
    }
    if matches!(change.writer, Writer::Accept) && matches!(verdict.kind, Kind::Retire | Kind::Merge)
    {
        archive_copies(tx, source.id, false, None)?;
    }
    for id in &ids {
        tx.execute(
            "UPDATE memories SET updated_at=?2 WHERE id=?1",
            params![id, change.now],
        )?;
        tx.execute("UPDATE keeper_proposals SET status='superseded' WHERE status='open' AND (memory_id=?1 OR survivor_id=?1)", [id])?;
    }
    let (Some(before), Some(after)) = (before, snapshots(tx, &ids)?) else {
        return Ok(None);
    };
    if !change.evidence.is_object() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    change.evidence["local_date"] = json!(change.today.to_string());
    let (writer, operation) = match change.writer {
        Writer::Keeper => ("dreamer:keeper", format!("keeper_{}", verdict.kind.name())),
        Writer::Accept => (
            "ctx_memory",
            format!("keeper_accept_{}", verdict.kind.name()),
        ),
    };
    let decision = record_history(
        tx,
        &History {
            key: change.key,
            project: change.project,
            writer,
            operation: verdict.kind.name(),
            reason: &verdict.note,
            now: change.now,
            before: &before,
            after: &after,
            source_ids: &[source.id],
            survivor_id: verdict.into,
            evidence: change.evidence.clone(),
        },
    )?;
    tx.execute(
        "INSERT INTO memory_journal(project_path,decision_key,operation,receipt_json,applied_at,before_json,after_json)
            VALUES (?1,?2,?3,?4,?5,?6,?6)",
        params![change.project,change.key,operation,
            json!({"state":"applied","reason":verdict.kind.name(),"memoryIds":ids}).to_string(),
            change.now,history_json(&decision)],
    )?;

    let mut record = item(verdict, &verdict.note);
    record["old_text"] = json!(old_text);
    record["new_text"] = json!(new_text);
    record["evidence"] = change.evidence;
    record["decision_key"] = json!(change.key);
    if matches!(verdict.kind, Kind::Retire | Kind::Merge) {
        // The restore call the daily list offers names this revision, and is
        // refused when the stored one differs.
        let archived = get_memory(tx, source.id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        record["archived_revision"] = json!(archived.revision);
    }
    Ok(Some(record))
}

fn snapshots(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Option<Vec<Option<Value>>>> {
    let mut rows = Vec::new();
    for id in ids {
        let Some(row) = history_snapshot(conn, *id)? else {
            return Ok(None);
        };
        rows.push(Some(row));
    }
    Ok(Some(rows))
}

fn set_end(tx: &Transaction<'_>, verdict: &Verdict, raw: Option<&str>) -> rusqlite::Result<()> {
    let id = verdict.id;
    let condition = verdict
        .until
        .as_deref()
        .ok_or(rusqlite::Error::InvalidQuery)?;
    let mut until = json!({"condition": condition});
    let mut metadata = metadata(raw);
    let mut expires: Option<i64> =
        tx.query_row("SELECT expires_at FROM memories WHERE id=?1", [id], |r| {
            r.get(0)
        })?;
    if let Some(date) = verdict.until_date {
        let next = end_of_date_ms(&date.to_string()).ok_or(rusqlite::Error::InvalidQuery)?;
        metadata
            .entry(PRIOR_EXPIRY.to_owned())
            .or_insert_with(|| json!(expires));
        expires = Some(next);
        until["date"] = json!(date.to_string());
    } else if let Some(prior) = metadata.remove(PRIOR_EXPIRY) {
        if let Some(old) = metadata.get("until") {
            if let Some(date) = old["date"].as_str() {
                let keeper_expiry =
                    recorded_expiry(tx, id, old, &prior)?.or_else(|| end_of_date_ms(date));
                if keeper_expiry == expires && keeper_expiry.is_some() {
                    expires = prior.as_i64();
                }
            }
        }
    }
    metadata.insert("until".into(), until);
    tx.execute(
        "UPDATE memories SET metadata_json=?2, expires_at=?3 WHERE id=?1",
        params![id, Value::Object(metadata).to_string(), expires],
    )?;
    Ok(())
}

/// Use the actual instant written in history, even if the host's time zone
/// changed after setting the condition. A replicated row can lack this history.
fn recorded_expiry(
    conn: &Connection,
    id: i64,
    old: &Value,
    prior: &Value,
) -> rusqlite::Result<Option<i64>> {
    let mut stmt = conn.prepare_cached("SELECT h.after_json FROM memory_history h JOIN memory_journal j USING(decision_key)
        WHERE h.memory_id=?1 AND j.operation IN ('keeper_end','keeper_accept_end') ORDER BY h.revision DESC, j.id DESC")?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let Some(snapshot) = row
            .get::<_, Option<String>>(0)?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        else {
            continue;
        };
        let snapshot = &snapshot["snapshot"];
        let meta = metadata(snapshot["metadataJson"].as_str());
        if meta.get("until") == Some(old) && meta.get(PRIOR_EXPIRY) == Some(prior) {
            return Ok(snapshot["expiresAt"].as_i64());
        }
    }
    Ok(None)
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[path = "finalize_tests.rs"]
pub mod tests;
