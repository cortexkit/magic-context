//! Runner moves keep the source's durable state for rollback. A closed list
//! also names the destination counterparts of the source's applied edits.

use super::*;
use crate::move_batches::{self, Plan};
use crate::move_renumber::Numbering;
use crate::storage_name::{StorageId, StorageName};
use serde_json::{json, Value};
use std::cell::RefCell;

mod closed_plan;
mod snapshot;
mod stored_rows;
pub(crate) use stored_rows::source_name;

use super::list::Sealed;

#[cfg(test)]
type MoveHook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_FINAL_FENCE: RefCell<Option<MoveHook>> = const { RefCell::new(None) };
    pub(super) static AFTER_SEARCH_GAP_READ: RefCell<Option<MoveHook>> = const { RefCell::new(None) };
    pub(super) static BETWEEN_RESUME_READS: RefCell<Option<MoveHook>> = const { RefCell::new(None) };
    pub(super) static BEFORE_RUNNER_STATE_SAVE: RefCell<Option<MoveHook>> = const { RefCell::new(None) };
    pub(crate) static AFTER_READY_HOLD_READS: RefCell<Option<MoveHook>> = const { RefCell::new(None) };
    pub(crate) static AFTER_ENTRY_JOURNAL: RefCell<Option<MoveHook>> = const { RefCell::new(None) };
}

pub(crate) use crate::metadata_keys::runner_move::PROGRESS_PREFIX;

#[cfg(test)]
pub(super) fn before_final_fence() {
    if let Some(hook) = BEFORE_FINAL_FENCE.with_borrow_mut(Option::take) {
        hook();
    }
}
pub(super) const TRIGGER_METADATA: &[&str] = &[
    "compartment_history_versions",
    "session_meta",
    "session_meta_collection_revisions",
];

pub(crate) fn progress_key(harness: &str, session: &str) -> String {
    format!("{PROGRESS_PREFIX}{harness}:{session}")
}

/// The refusal of a move whose chat has a saved state the store could not
/// give. Taken for a chat without one, it would lose what the state holds.
fn state_unread(error: impl std::fmt::Display) -> String {
    format!("state_read_failed: {error}")
}

enum Prepared {
    Reply(Moved),
    Resume {
        record: Value,
        previous: Option<Value>,
        guarded: bool,
    },
    Start(Plan, Value, Option<Value>, Option<Box<snapshot::Preview>>),
}

struct RunnerMove<'a> {
    request: &'a MoveRequest,
    sealed: Option<&'a Sealed>,
    source_runner: Option<&'a str>,
    source: &'a str,
    session_id: &'a str,
    progress_key: String,
    from_fence: String,
    to_fence: String,
}

impl<'a> RunnerMove<'a> {
    fn new(request: &'a MoveRequest, source_runner: Option<&'a str>) -> Self {
        let target = &request.session;
        let source = request.source_harness.as_deref().unwrap_or(&target.harness);
        let session_id = request.source_session.as_deref().unwrap_or(&target.session);
        Self {
            request,
            sealed: None,
            source_runner,
            source,
            session_id,
            progress_key: progress_key(source, session_id),
            from_fence: fence_key(source, session_id),
            to_fence: fence_key(&target.harness, &target.session),
        }
    }

    fn with_closed(mut self, sealed: Option<&'a Sealed>) -> Self {
        self.sealed = sealed;
        self
    }

    /// Whose saved state the chat has at the source. Offline the name must
    /// identify one runner; a choice between two would be a guess.
    fn source_state(&self, store: &Store) -> Result<Option<SessionRef>, String> {
        let runner = match self.source_runner {
            Some(runner) => runner.to_owned(),
            None => {
                let mut holders = store
                    .session_holders(self.session_id)?
                    .into_iter()
                    .filter(|(_, harness)| harness == self.source);
                match (holders.next(), holders.next()) {
                    (Some((runner, _)), None) => runner,
                    _ => return Ok(None),
                }
            }
        };
        Ok(Some(SessionRef::new(runner, self.source, self.session_id)))
    }

    /// Whose docs and memories the first view shows. A move changes neither
    /// the project nor the agent, so a list that names no project means the
    /// source chat's, and the view shows what the source chat may see: its
    /// workspace's memories, and those of the memory pack chosen for it. The
    /// new chat learns its own memory context only when it starts, and by
    /// then its first view is already in use.
    fn head_owner(&self, store: &Store) -> Result<snapshot::HeadOwner, String> {
        let source = self.source_state(store)?;
        let state = match &source {
            Some(key) => store.peek_state(key).map_err(state_unread)?,
            None => None,
        };
        let scope = state.and_then(|state| state.setup_scope);
        let (own, agent_id) = scope.map_or((None, None), |scope| (scope.project, scope.agent_id));
        let project = self.request.project.clone().or(own);
        // A list can name another project than the source chat's. What was
        // chosen for the source's project then says nothing about it.
        let memory_context = self
            .request
            .source_memories
            .clone()
            .or_else(|| source.and_then(|key| store.memory_context(&key)))
            .filter(|context| {
                context.project_id.as_deref() == project.as_ref().map(|project| project.id.as_str())
            });
        Ok(snapshot::HeadOwner {
            project,
            agent_id,
            memory_context,
        })
    }

    /// The last closed message of a list with closed history, 0 when nothing
    /// is closed yet. Up to it every stored row keeps its number and id.
    fn border(&self) -> Option<i64> {
        self.sealed.map(|sealed| sealed.closed.through() as i64)
    }

    fn checksum(&self, messages: &[crate::move_renumber::HostMessage]) -> String {
        self.sealed.map_or_else(
            || Numbering::runner_checksum(messages),
            |sealed| sealed.checksum.clone(),
        )
    }

    fn check_entry(&self, conn: &Connection, path: &std::path::Path) -> Result<(), String> {
        let target = &self.request.session;
        if !self.request.changes_name() {
            return Ok(());
        }
        let continuing = self.moving(conn)?.is_some();
        if continuing {
            let messages = self
                .request
                .messages
                .as_deref()
                .ok_or("invalid_messages: runner moves require messages with source_entry")?;
            self.started_progress(conn, messages)?;
        } else {
            // An already closed name takes precedence over a journal move.
            move_batches::check_retire_closed(conn, self.session_id)?;
            if target.session != self.session_id {
                move_batches::check_retire_closed(conn, &target.session)?;
            }
        }
        // A pre-existing incoming install waits for our fences. A freeze
        // or a release still forbids changing the outgoing snapshot's chat.
        crate::agent_data::refuse_offline_move_journal(
            path,
            [
                (self.source, self.session_id),
                (&target.harness, &target.session),
            ],
            continuing,
        )
    }

    /// An older mover could commit both provisional fences before it knew
    /// about the retire index. Register such a move before replay resumes.
    fn adopt_retire_index(&self, conn: &mut Connection) -> Result<(), String> {
        use crate::retire::rows;

        let ids = self.retire_ids();
        for id in &ids {
            if !rows::unfinished_plans(conn, id)
                .map_err(|error| error.to_string())?
                .contains(&self.progress_key)
            {
                return move_batches::transaction(conn, "runner/retire_hold", |tx| {
                    // Another mover may have finalized since the read.
                    if self.moving(tx)?.is_some() {
                        rows::name_plan(tx, &ids, &self.progress_key)
                            .map_err(|error| error.to_string())?;
                        rows::bump_plan_epoch(tx).map_err(|error| error.to_string())?;
                    }
                    Ok(())
                });
            }
        }
        Ok(())
    }

    fn retire_ids(&self) -> Vec<String> {
        let mut ids = vec![self.session_id.to_owned()];
        let target = &self.request.session.session;
        if target != self.session_id {
            ids.push(target.clone());
        }
        ids
    }

    fn check_operation_holds(&self, tx: &Connection) -> Result<(), String> {
        let target = &self.request.session;
        for (harness, session) in [
            (self.source, self.session_id),
            (&target.harness, &target.session),
        ] {
            if let Some(cut) = crate::agent_data::install::owner(tx, harness, session)? {
                return Err(crate::agent_data::install::holds_move(
                    harness, session, &cut,
                ));
            }
            crate::agent_data::outgoing::refuse_move(tx, harness, session)?;
        }
        Ok(())
    }

    fn claim_legacy(&self, conn: &mut Connection) -> Result<(), String> {
        use crate::retire::rows;
        let ids = self.retire_ids();
        move_batches::transaction(conn, "runner/legacy_hold", |tx| {
            self.check_operation_holds(tx)?;
            let mut changed = false;
            for id in &ids {
                move_batches::check_retire_closed(tx, id)?;
                let owners = rows::unfinished_plans(tx, id).map_err(|error| error.to_string())?;
                if !owners.contains(&self.progress_key) {
                    rows::name_plan(tx, std::slice::from_ref(id), &self.progress_key)
                        .map_err(|error| error.to_string())?;
                    changed = true;
                }
            }
            if changed {
                rows::bump_plan_epoch(tx).map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    }

    fn finished_reply(&self, conn: &Connection, store: &Store) -> Result<Option<Moved>, String> {
        if !self.request.changes_name() {
            return Ok(None);
        }
        let Some(fence) = move_batches::record(conn, &self.from_fence)?.filter(|record| {
            record["state"] == "moved"
                && record["source_runner_entries"] == true
                && record["source_harness"] == self.source
                && record["source_session"] == self.session_id
        }) else {
            return Ok(None);
        };
        let refused = || {
            format!(
                "session_already_moved: {} already has an outgoing move",
                self.session_id
            )
        };
        let target = &self.request.session;
        let mut final_destination = fence.clone();
        let late = final_destination
            .as_object_mut()
            .and_then(|object| object.remove("late_source"));
        if fence["runner"] != target.runner
            || fence["harness"] != target.harness
            || fence["session"] != target.session
            || move_batches::record(conn, &self.to_fence)?.as_ref() != Some(&final_destination)
        {
            return Err(refused());
        }
        let checksum = self
            .request
            .messages
            .as_deref()
            .map(|messages| self.checksum(messages))
            .ok_or_else(refused)?;
        let progress = move_batches::record(conn, &self.progress_key)?.ok_or_else(refused)?;
        if progress["state"] != "done"
            || progress["checksum"] != checksum
            || progress["target"] != json!(target)
        {
            return Err(refused());
        }
        let receipt = store
            .peek_state(target)
            .map_err(state_unread)?
            .and_then(|state| state.move_reply)
            .ok_or_else(refused)?;
        if receipt.checksum != checksum {
            return Err(refused());
        }
        let mut reply: Moved = serde_json::from_str(&receipt.reply).map_err(|error| {
            format!("move_reply_unavailable: stored move reply cannot be decoded: {error}")
        })?;
        if json!(reply.view.version) != fence["view_version"]
            || json!(reply.view.checksum) != fence["view_checksum"]
        {
            return Err("move_reply_unavailable: destination view changed since the move".into());
        }
        if let Some(late) = late {
            serde_json::from_value::<snapshot::LateSource>(late)
                .map_err(|error| error.to_string())?
                .attach(&mut reply);
        }
        reply.tag_checkpoint = self.tag_checkpoint(conn, &reply)?;
        Ok(Some(reply))
    }

    /// The number the destination's new tags start above. With closed history
    /// it is the list's: the runners compute it from the list too, and
    /// [`stored_rows::check_tag_floor`] refused a list below the chat's tags.
    fn tag_checkpoint(&self, conn: &Connection, reply: &Moved) -> Result<u64, String> {
        if self.sealed.is_some() {
            return Ok(self.request.list_tag_floor());
        }
        Ok(reply
            .tag_checkpoint
            .max(self.request.runner_tag_checkpoint(conn)?))
    }

    fn moving(&self, conn: &Connection) -> Result<Option<Value>, String> {
        let marker = move_batches::record(conn, &self.from_fence)?
            .filter(|record| record["state"] == "moving");
        if let Some(marker) = &marker {
            if marker["source_harness"] != self.source
                || marker["source_session"] != self.session_id
            {
                return Err(format!("incoming_move_unfinished: {}/{} is the destination of an unfinished runner move",self.source,self.session_id));
            }
            let target = &self.request.session;
            if marker["runner"] != target.runner
                || marker["harness"] != target.harness
                || marker["session"] != target.session
            {
                return Err(
                    "renumber_conflict: this chat is moving to a different destination".into(),
                );
            }
        }
        Ok(marker)
    }

    fn started_progress(
        &self,
        conn: &Connection,
        messages: &[crate::move_renumber::HostMessage],
    ) -> Result<Value, String> {
        let record = move_batches::record(conn, &self.progress_key)?
            .ok_or("move_progress_invalid: a moving chat has no executable plan")?;
        if record["checksum"] != self.checksum(messages)
            || record["target"] != json!(self.request.session)
        {
            return Err("renumber_conflict: source runner already has a move with a different transcript or destination".into());
        }
        Ok(record)
    }

    fn check_shared_search_key(&self, conn: &Connection) -> Result<(), String> {
        let target = &self.request.session;
        if self.source == target.harness || self.session_id != target.session {
            return Ok(());
        }
        let messages = self.request.messages.as_deref().unwrap_or_default();
        let border = self.sealed.map_or(0, |sealed| sealed.closed.through());
        let unchanged = messages.iter().enumerate().all(|(i, row)| {
            let entry = Some(border + i as u64 + 1);
            row.entry == entry
                && row.source_entry == Some(entry)
                && !row.added
                && row.merged_into.is_none()
                && row.source_mid.as_ref().is_none_or(|mid| mid == &row.mid)
        });
        if !unchanged {
            return Err("session_id_kept: keeping the session id requires the same message ids at the same positions, with no added, omitted, or merged rows; use a new session id".into());
        }
        // The index can be sparse. Compare every stored id at positions the
        // list claims to preserve, and let the ordinal checks handle extras.
        let stored = source_name(conn, (self.source, self.session_id), self.sealed.is_some())?;
        let through = if self.sealed.is_some() {
            crate::storage_name::clean_through(conn, &stored).map_err(|error| error.to_string())?
        } else {
            i64::MAX
        };
        let mut statement = conn
            .prepare(
                "SELECT message_ordinal,message_id FROM message_history_source
             WHERE session_id=?1 AND harness=?2 AND message_ordinal>?4 AND message_ordinal<=?3",
            )
            .map_err(|error| error.to_string())?;
        let stored = statement
            .query_map(
                params![
                    stored.id(),
                    stored.harness(),
                    crate::store::bind_unsigned(border.saturating_add(messages.len() as u64))
                        .map_err(|error| error.to_string())?
                        .min(through),
                    crate::store::bind_unsigned(border).map_err(|error| error.to_string())?
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|error| error.to_string())?;
        for row in stored {
            let (ordinal, mid) = row.map_err(|error| error.to_string())?;
            if messages[ordinal as usize - border as usize - 1].mid != mid {
                return Err(format!("session_id_kept: stored message id differs at position {ordinal}; use a new session id"));
            }
        }
        Ok(())
    }

    fn prepare(
        &self,
        conn: &Connection,
        store: &Store,
        report: Option<&RefCell<crate::move_renumber::RunnerMoveObstacles>>,
    ) -> Result<Prepared, String> {
        if let Some(reply) = self.finished_reply(conn, store)? {
            return Ok(Prepared::Reply(reply));
        }
        let Self {
            request,
            sealed,
            source_runner,
            source,
            session_id,
            progress_key,
            from_fence,
            to_fence,
        } = self;
        let target = &request.session;
        let moving = self.moving(conn)?;
        let messages = request
            .messages
            .as_deref()
            .ok_or("invalid_messages: runner moves require messages with source_entry")?;
        if let Some(marker) = moving {
            let record = self.started_progress(conn, messages)?;
            move_batches::validate_runner_resume(conn, progress_key, &record)?;
            return Ok(Prepared::Resume {
                record,
                previous: marker.get("previous_move").cloned(),
                guarded: true,
            });
        }
        preset::features(&request.preset)
            .ok_or_else(|| format!("unknown preset `{}`", request.preset))?;
        let old_progress =
            move_batches::record(conn, progress_key)?.filter(|record| record["state"] != "staging");
        if old_progress.is_none() {
            source_name(conn, (source, session_id), sealed.is_some())?;
            if sealed.is_some() && report.is_some() {
                stored_rows::check_all_rows(conn, (source, session_id))?;
            }
        }
        let closed_source = sealed
            .map(|sealed| self.check_closed(conn, store, sealed))
            .transpose()?;
        if old_progress.is_none() {
            self.check_shared_search_key(conn)?;
        }
        let mut numbering = match sealed {
            Some(sealed) => Numbering::runner_closed(
                messages,
                &request.newest,
                sealed.closed.border.as_ref(),
                &sealed.checksum,
            )?,
            None => Numbering::runner_for_move(messages, &request.newest, request.changes_name())?,
        };
        if let Some(sealed) = sealed {
            if let Some(entry) =
                closed_plan::summary_limit(conn, (source, session_id), &sealed.closed)?
            {
                numbering.limit_summaries(entry);
            }
        }
        if numbering.translates_ids() && !request.changes_name() {
            return Err("translated_move_requires_new_session: source and destination harness/session keys must differ".into());
        }
        let previous_move = check_fences(
            conn,
            from_fence,
            to_fence,
            source,
            session_id,
            closed_source
                .as_ref()
                .map_or(target.runner.as_str(), |source| source.runner.as_str()),
        )?;
        check_incoming_moves(
            conn,
            progress_key,
            [(&target.harness, &target.session), (source, session_id)],
        )?;
        if let Some(record) = old_progress {
            if record["checksum"] != numbering.checksum() || record["target"] != json!(target) {
                return Err("renumber_conflict: source runner already has a move with a different transcript or destination".into());
            }
            crate::move_renumber::check_plan_endpoints(
                conn,
                &record,
                &numbering,
                source,
                session_id,
                Some((&target.harness, &target.session)),
            )?;
            serde_json::from_value::<Option<(u64, String)>>(record["cut"].clone())
                .map_err(|error| format!("move_progress_invalid: saved cut: {error}"))?;
            move_batches::validate_runner_resume(conn, progress_key, &record)?;
            return Ok(Prepared::Resume {
                record,
                previous: previous_move,
                guarded: false,
            });
        }
        if store
            .has_rows(target)
            .map_err(|e| format!("state_read_failed: {e}"))?
        {
            return Err("target_exists: destination already has runner state".into());
        }
        let plan = Plan::default();
        plan.guard(&[session_id, &target.session]);
        let last: Option<i64> = conn.query_row(
            "SELECT end_message FROM compartments WHERE session_id=?1 AND harness=?2 ORDER BY sequence DESC LIMIT 1",
            params![session_id, source], |row| row.get(0),
        ).optional().map_err(|e| e.to_string())?;
        let cut = match sealed.zip(closed_source.as_ref()) {
            Some((sealed, state)) => {
                closed_plan::first_cut(conn, (source, session_id), &sealed.closed, state.cut)?
            }
            None => last.and_then(|end| numbering.runner_cut(end)),
        };
        let source_cut = if let Some(state) = &closed_source {
            Some(state.cut)
        } else if numbering.translates_ids() {
            store
                .move_source_cut(*source_runner, source, session_id)
                .map_err(|error| format!("state_read_failed: {error}"))?
        } else {
            None
        };
        let mut record = crate::move_renumber::plan_with_report(
            conn,
            (source, session_id),
            &numbering,
            &plan,
            Some((&target.harness, &target.session)),
            numbering.summary_cuts(cut, source_cut),
            report,
        )?;
        record["cut"] = json!(cut);
        record["target"] = json!(target);
        plan_rekey(
            conn,
            &plan,
            (source, session_id),
            (&target.harness, &target.session),
            &numbering,
            &record,
        )?;
        let preview = (numbering.translates_ids()
            && report.is_none_or(|report| report.borrow().details.is_empty()))
        .then(|| {
            snapshot::Preview::read(
                conn,
                (source, session_id),
                &numbering,
                &record,
                (&plan.moved_times(), self.border()),
                closed_source.map(|source| source.queued),
                self.head_owner(store)?,
            )
        })
        .transpose()?
        .map(Box::new);
        Ok(Prepared::Start(plan, record, previous_move, preview))
    }
}

pub(super) fn inspect(
    db: &ContextDb,
    store: &Store,
    request: &MoveRequest,
    source_runner: Option<&str>,
    sealed: Option<&Sealed>,
    config: &Config,
) -> crate::move_renumber::RunnerMoveObstacles {
    let report = RefCell::new(crate::move_renumber::RunnerMoveObstacles::default());
    let movement = RunnerMove::new(request, source_runner).with_closed(sealed);
    let prepared = db.with_connection(|conn| {
        if request.changes_name() {
            movement.check_entry(conn, &db.path)?;
        } else {
            crate::agent_data::refuse_offline(
                &db.path,
                [
                    (movement.source, movement.session_id),
                    (&request.session.harness, &request.session.session),
                ],
            )?;
        }
        movement.prepare(conn, store, Some(&report))
    });
    let mut report = report.into_inner();
    match prepared {
        Ok(Prepared::Start(_, record, _, preview)) => {
            report.unmapped_search_rows = record["unmapped_search_rows"].as_u64().unwrap_or(0);
            report.fallback_ranges = record["fallback_ranges"].as_u64().unwrap_or(0);
            report.consolidated_blocks = record["consolidated_blocks"].as_u64().unwrap_or(0);
            if let Some(preview) = preview {
                let rendered = ContextDb::open_for_move(&db.path).and_then(|reader| {
                    preview.render(Arc::new(reader), config, request, &record, sealed)
                });
                match rendered {
                    Ok(prepared) => report.closed = prepared.reply.closed,
                    Err(error) => {
                        let code = if sealed.is_some() {
                            error
                                .split_once(':')
                                .map_or("first_view_invalid", |(code, _)| code)
                        } else {
                            "history_head_unavailable"
                        };
                        report.record(code, 1, error.clone());
                    }
                }
            }
        }
        Ok(Prepared::Resume { record, .. }) => {
            report.hidden_unsummarized = record["hidden_unsummarized"].as_u64().unwrap_or(0);
            report.unmapped_search_rows = record["unmapped_search_rows"].as_u64().unwrap_or(0);
            report.fallback_ranges = record["fallback_ranges"].as_u64().unwrap_or(0);
            report.consolidated_blocks = record["consolidated_blocks"].as_u64().unwrap_or(0);
            if sealed.is_some() {
                let saved = db.with_connection(|conn| {
                    let marker = movement
                        .moving(conn)?
                        .ok_or("move_progress_invalid: expected a prepared view")?;
                    serde_json::from_value::<Moved>(marker["prepared"]["reply"].clone())
                        .map(|reply| reply.closed)
                        .map_err(|error| format!("move_progress_invalid: saved reply: {error}"))
                });
                match saved {
                    Ok(stats) => report.closed = stats,
                    Err(error) => report.record("move_progress_invalid", 1, error),
                }
            }
        }
        Ok(Prepared::Reply(reply)) => report.closed = reply.closed,
        Err(error) => {
            let code = error
                .split_once(':')
                .map_or(error.as_str(), |(code, _)| code);
            report.record(code, 1, error.clone());
        }
    }
    report
}

pub(super) fn move_in(
    db: ContextDb,
    store: &Store,
    config: &Config,
    request: &MoveRequest,
    source_runner: Option<&str>,
) -> Result<Moved, String> {
    move_in_list(db, store, config, request, source_runner, None)
}

pub(super) fn move_in_list(
    db: ContextDb,
    store: &Store,
    config: &Config,
    request: &MoveRequest,
    source_runner: Option<&str>,
    sealed: Option<&Sealed>,
) -> Result<Moved, String> {
    let db = Arc::new(db);
    let movement = RunnerMove::new(request, source_runner).with_closed(sealed);
    let result = run(&db, store, config, &movement);
    result.map_err(|error| {
        // The status in the database, not whether the caller got past a
        // function return, decides whether the start transaction committed.
        let started = request.changes_name() && request.messages.as_deref().is_some_and(|messages| {
            db.with_connection(|conn| {
                let active = movement.moving(conn).ok().flatten().is_some();
                active && move_batches::record(conn,&movement.progress_key).ok().flatten()
                    .is_some_and(|record| record["checksum"] == movement.checksum(messages))
            })
        });
        if started {
            format!("{MOVE_INCOMPLETE} The chat is held. Rerun the same move request to finish it. {error}")
        } else { error }
    })
}

pub(crate) fn validate_closed_start(
    conn: &Connection,
    store: &Store,
    list: &MoveList,
    source_runner: &str,
) -> Result<(), String> {
    let movement = RunnerMove::new(list, Some(source_runner));
    if let Some(sealed) = list.sealed() {
        movement.check_closed(conn, store, sealed)?;
    }
    Ok(())
}

fn run(
    db: &Arc<ContextDb>,
    store: &Store,
    config: &Config,
    movement: &RunnerMove<'_>,
) -> Result<Moved, String> {
    let request = movement.request;
    let target = &request.session;
    let (source, session_id) = (movement.source, movement.session_id);
    let (from_fence, to_fence) = (&movement.from_fence, &movement.to_fence);
    let (prepared, fingerprint) = db.with_connection(|conn| {
        movement.check_entry(conn, &db.path)?;
        #[cfg(test)]
        if let Some(hook) = AFTER_ENTRY_JOURNAL.with_borrow_mut(Option::take) {
            hook();
        }
        if let Some(reply) = movement.finished_reply(conn, store)? {
            return Ok::<_, String>((Prepared::Reply(reply), None));
        }
        let stages = abandoned_stages(
            conn,
            [(source, session_id), (&target.harness, &target.session)],
        )?;
        if movement.sealed.is_none() {
            for key in &stages {
                move_batches::discard_staging(conn, key, None)?;
            }
        }
        let tx = conn.transaction().map_err(|error| error.to_string())?;
        let prepared = movement.prepare(&tx, store, None)?;
        let stamp = if matches!(&prepared, Prepared::Start(_, _, _, Some(_))) {
            Some(snapshot::SourceStamp::read(
                &tx,
                (source, session_id),
                (&target.harness, &target.session),
                movement.sealed.is_some(),
            )?)
        } else {
            None
        };
        drop(tx);
        if movement.sealed.is_some() {
            for key in &stages {
                move_batches::discard_staging(conn, key, None)?;
            }
        }
        Ok((prepared, stamp))
    })?;
    let (progress, previous_move, prepared_view) = match prepared {
        Prepared::Reply(reply) => return Ok(reply),
        Prepared::Resume {
            record,
            previous,
            guarded,
        } => {
            #[cfg(test)]
            if let Some(hook) = BETWEEN_RESUME_READS.with_borrow_mut(Option::take) {
                hook();
            }
            let (finished, view) = db.with_connection(|conn| {
                let view = movement
                    .moving(conn)?
                    .map(|mut fence| {
                        serde_json::from_value(fence["prepared"].take())
                            .map_err(|error| format!("move_progress_invalid: saved view: {error}"))
                    })
                    .transpose()?;
                if guarded && view.is_none() {
                    // Another mover finished between the two reads. The
                    // destination can already be live; never save over it.
                    let reply = movement.finished_reply(conn, store)?.ok_or(
                        "move_reply_unavailable: the moving record disappeared before resume",
                    )?;
                    return Ok((Some(reply), None));
                }
                if guarded {
                    movement.adopt_retire_index(conn)?;
                    move_batches::resume_guarded(conn, &movement.progress_key)?;
                } else if request.changes_name() {
                    movement.claim_legacy(conn).map_err(|error| {
                        format!(
                            "{MOVE_INCOMPLETE} Rerun the same move request to finish it. {error}"
                        )
                    })?;
                    // Finish must leave this owner in place until the final
                    // fence; the legacy progress cursor has no moving fence.
                    move_batches::resume_guarded(conn, &movement.progress_key)?;
                } else {
                    move_batches::resume(conn, &movement.progress_key)?;
                }
                Ok::<_, String>((None, view))
            })?;
            if let Some(reply) = finished {
                return Ok(reply);
            }
            (record, previous, view)
        }
        Prepared::Start(plan, record, previous, Some(preview)) => {
            let view = preview.render(Arc::clone(db), config, request, &record, movement.sealed)?;
            let stamp = fingerprint.expect("a prepared guarded move has a source fingerprint");
            let mut marker = json!({"version":3,"state":"moving","source_runner_entries":true,
                "runner":target.runner,"harness":target.harness,"session":target.session,
                "source_harness":source,"source_session":session_id});
            let target_marker = marker.to_string();
            if let Some(previous) = &previous {
                marker["previous_move"] = previous.clone();
            }
            // This holds summary text only while both names are held. An
            // unfinished chat must not be retired piecemeal. The final fence
            // replaces this record; the completed reply lives in sessions.db.
            marker["prepared"] = serde_json::to_value(&view).map_err(|error| error.to_string())?;
            let source_marker = marker.to_string();
            db.with_connection(|conn| plan.stage_guarded(conn,&movement.progress_key,record.clone(),&|tx| {
                // If prepare's claim committed first, we see its outgoing
                // owner. If our fence commits first, prepare sees it before
                // writing its own owner or freezing the journal.
                movement.check_operation_holds(tx)?;
                #[cfg(test)]
                if let Some(hook) = AFTER_READY_HOLD_READS.with_borrow_mut(Option::take) {
                    hook();
                }
                movement.check_shared_search_key(tx)?;
                stamp.revalidate(tx,(source,session_id))?;
                let runner = if movement.sealed.is_some() {
                    // Incoming ownership belongs to the source runner, not
                    // the runner receiving the chat in this move.
                    movement.source_runner.or_else(|| previous.as_ref().and_then(|fence| fence["runner"].as_str())).unwrap_or(&target.runner)
                } else {
                    &target.runner
                };
                if check_fences(tx,from_fence,to_fence,source,session_id,runner)? != previous {
                    return Err("move_source_changed: the source fence changed while the move plan was staged".into());
                }
                check_destination(tx,(source,session_id),(&target.harness,&target.session),true,Some(&stamp),movement.border())?;
                check_indirect_destination(tx, session_id, &target.harness, &target.session)?;
                if store.has_rows(target).map_err(|error| format!("state_read_failed: {error}"))? {
                    return Err("target_exists: destination already has runner state".into());
                }
                for (key, value) in [(from_fence,&source_marker),(to_fence,&target_marker)] {
                    tx.execute("INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,?2)",params![key,value]).map_err(|error| error.to_string())?;
                }
                Ok(())
            }))?;
            tracing::debug!(
                bytes = source_marker.len() + target_marker.len(),
                "ck-mc move-in: prepared the first view for the held chat"
            );
            (record, previous, Some(view))
        }
        Prepared::Start(plan, record, previous, None) => {
            db.with_connection(|conn| plan.stage(conn, &movement.progress_key, record.clone()))?;
            (record, previous, None)
        }
    };
    let guarded = prepared_view.is_some();
    let snapshot::PreparedView {
        mut reply,
        mut durable,
        moved_at,
    } = match prepared_view {
        Some(prepared) => prepared,
        None => {
            // Same-name moves retain the original unguarded write path.
            let snapshot::SessionInputs {
                mut session,
                settings,
                cut,
            } = snapshot::SessionInputs::new(
                Arc::clone(db),
                config,
                request,
                &progress,
                movement.head_owner(store)?,
            )?;
            if !session.load_summaries() {
                return Err(SUMMARIES_UNREAD.into());
            }
            let view = session.first_view_after_move(
                &settings,
                cut.as_ref().map(|(n, mid)| (*n, mid.as_str())),
            )?;
            snapshot::PreparedView {
                reply: Moved {
                    view,
                    tag_checkpoint: 0,
                    warnings: Vec::new(),
                    source_state_kept: Some(true),
                    fallback_ranges: progress["fallback_ranges"].as_u64().unwrap_or(0),
                    consolidated_blocks: progress["consolidated_blocks"].as_u64().unwrap_or(0),
                    late_source_rows: Default::default(),
                    source_advanced: false,
                    closed: None,
                },
                durable: session.durable(),
                moved_at: request.now,
            }
        }
    };
    // The tags have reached the destination, even when resuming an older
    // prepared view that did not account for numbers on the list.
    reply.tag_checkpoint = db.with_connection(|conn| movement.tag_checkpoint(conn, &reply))?;
    let cut_mid = reply.view.edits.iter().find_map(|edit| match &edit.op {
        cortexkit_role_compaction::view::EditOp::Cut { through } => Some(through.clone()),
        _ => None,
    });
    #[cfg(test)]
    if let Some(hook) = BEFORE_RUNNER_STATE_SAVE.with_borrow_mut(Option::take) {
        hook();
    }
    // Use the move's timestamp so replaying the same move does not reseed
    // the destination from the clock at the time of the retry.
    durable.reminder_counter = moved_at;
    if request.changes_name() {
        // This is a new session for the same chat. Its clock can be behind a
        // counter that has already advanced on the source harness.
        if let Some(source) = movement.source_state(store)? {
            if let Some(state) = store.peek_state(&source).map_err(state_unread)? {
                durable.reminder_counter = durable
                    .reminder_counter
                    .max(state.reminder_counter.saturating_add(1));
            }
        }
        durable.move_reply = Some(crate::store::MoveReplyReceipt {
            checksum: progress["checksum"]
                .as_str()
                .expect("progress has checksum")
                .into(),
            reply: serde_json::to_string(&reply).map_err(|error| error.to_string())?,
        });
        if !store
            .save_for_move(target, &durable)
            .map_err(|e| format!("state_save_failed: {e}"))?
        {
            return db.with_connection(|conn| {
                movement.finished_reply(conn, store)?
                    .ok_or_else(|| "move_reply_unavailable: the destination state does not carry this move's receipt".into())
            });
        }
    } else {
        store
            .save(target, &durable)
            .map_err(|e| format!("state_save_failed: {e}"))?;
    }
    #[cfg(test)]
    super::tests::after_commit("runner/state_save")?;
    #[cfg(test)]
    before_final_fence();
    let mut fence = json!({
        "version": 3, "session": target.session, "harness": target.harness,
        "runner": target.runner, "state": "moved", "source_runner_entries": true,
        "source_harness": source, "source_session": session_id,
        "tag_checkpoint": reply.tag_checkpoint, "cut": cut_mid,
        "view_version": reply.view.version, "view_checksum": reply.view.checksum, "moved_at": moved_at,
    });
    if let Some(hidden) = progress["hidden_unsummarized"].as_u64() {
        fence["hidden_unsummarized"] = hidden.into();
    }
    if let Some(sealed) = movement.sealed {
        // Null when nothing is closed: the destination has the whole chat, so
        // no cut is too early for it.
        fence["move_floor"] = json!(sealed
            .closed
            .border
            .as_ref()
            .map(|border| json!({"ordinal": border.ordinal, "mid": border.mid})));
    }
    if let Some(previous_move) = previous_move {
        fence["previous_move"] = previous_move;
    }
    let fenced = db.with_connection(|conn| {
        // The original plugin fence is deliberately not removed. Updating the
        // source-runner fence records its outgoing move and prevents a repeat.
        if !guarded {
            check_fences(
                conn,
                from_fence,
                to_fence,
                source,
                session_id,
                &target.runner,
            )?;
            verify_source(
                conn,
                source,
                session_id,
                &target.harness,
                &target.session,
                &progress,
                request.translates_ids(),
            )?;
        }
        let search_gap = stored_rows::first_search_gap(conn, session_id)?;
        let search_floor = search_gap
            .map(|first| {
                let messages = request.messages.as_deref().expect("runner move list");
                let numbering = match movement.sealed {
                    Some(sealed) => Numbering::runner_closed(
                        messages,
                        &request.newest,
                        sealed.closed.border.as_ref(),
                        &sealed.checksum,
                    ),
                    None => Numbering::runner_for_move(messages, &request.newest, request.changes_name()),
                }?;
                Ok::<_, String>(numbering.search_gap_floor(first))
            })
            .transpose()?;
        #[cfg(test)]
        if let Some(hook) = AFTER_SEARCH_GAP_READ.with_borrow_mut(Option::take) {
            hook();
        }
        move_batches::transaction_measured(conn, "fence", |tx| {
            if guarded {
                if let Some(existing) = move_batches::record(tx, from_fence)?
                    .filter(|record| record["state"] == "moved")
                {
                    // The first finisher removed the late search rows. A
                    // second scan would miss the messages it reported.
                    if [
                        "runner",
                        "harness",
                        "session",
                        "view_version",
                        "view_checksum",
                    ]
                    .into_iter()
                    .any(|key| existing[key] != fence[key])
                    {
                        return Err(
                            "a different move recorded this source before finalization".into()
                        );
                    }
                    let late = existing
                        .get("late_source")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|error| error.to_string())?
                        .unwrap_or_default();
                    return Ok((late, false));
                }
            }
            let ids = movement.retire_ids();
            if request.changes_name() {
                for id in &ids {
                    if crate::retire::rows::closed_chat(tx, id).map_err(|error| error.to_string())? {
                        tracing::error!(session = %id, "ck-mc move-in: a retire closed a chat while its runner move was unfinished");
                        return Err(format!("retire ordering fault: chat {id} closed during the move"));
                    }
                }
            } else {
                super::refuse_retired(tx, session_id)?;
            }
            let late = if guarded {
                let mut late = snapshot::clean_late_source(
                    tx, (source, session_id), target, request,
                    movement.border(),
                )?;
                if let Some(border) = movement.border() {
                    stored_rows::hand_over(
                        tx,
                        (source, session_id),
                        (&target.harness, &target.session),
                        border,
                    )?;
                }
                let current = move_batches::record(tx, &movement.progress_key)?;
                late.record_search_advance(
                    current
                        .as_ref()
                        .is_some_and(|record| record["source_advanced"] == true),
                );
                late.record_carried_scores(
                    current
                        .as_ref()
                        .and_then(|record| record["carried_score_selections"].as_u64())
                        .unwrap_or(0),
                );
                late
            } else {
                snapshot::LateSource::default()
            };
            if stored_rows::first_search_gap(tx, session_id)? != search_gap {
                return Err("move_source_changed: the first unreadable search message changed before finalization".into());
            }
            if let Some(floor) = search_floor {
                stored_rows::rewind_search_gap(tx, session_id, (&target.harness, &target.session), floor)?;
            }
            let mut outgoing = fence.clone();
            if late.any() {
                outgoing["late_source"] =
                    serde_json::to_value(&late).map_err(|error| error.to_string())?;
            }
            for (key, value) in [(from_fence, &outgoing), (to_fence, &fence)] {
                tx.execute(
                    "INSERT OR REPLACE INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
                    params![key, value.to_string()],
                )
                .map_err(|e| e.to_string())?;
            }
            if request.changes_name() {
                crate::retire::rows::unname_plan(tx, &ids, &movement.progress_key)
                    .map_err(|error| error.to_string())?;
                crate::retire::rows::bump_plan_epoch(tx).map_err(|error| error.to_string())?;
            }
            Ok((late, true))
        })
    });
    let ((late, finalized), fence_hold) = if request.changes_name() {
        fenced?
    } else {
        super::take_back_if_retired(store, target, fenced)?
    };
    if finalized {
        if let Some(hidden_unsummarized) =
            progress["hidden_unsummarized"].as_u64().filter(|n| *n > 0)
        {
            tracing::info!(
                harness = source,
                session = session_id,
                hidden_unsummarized,
                "ck-mc move-in: kept entries already hidden without a summary"
            );
        }
    }
    let removed_search_rows = late.removed_search_rows;
    let report_late = late.any() || removed_search_rows != 0;
    if late.any() {
        late.attach(&mut reply);
    }
    if report_late && finalized {
        tracing::warn!(session=session_id, rows=?reply.late_source_rows, advanced=reply.source_advanced,
            removed_search_row_count=removed_search_rows, hold_ms=fence_hold.as_secs_f64()*1000.0,
            "ck-mc move-in: the old worker left rows while the chat was moving");
    }
    if let Some(removed) = progress["removed_stale_stretches"].as_u64() {
        tracing::info!(
            session = session_id,
            removed,
            "ck-mc move-in: discarded stale history stretches"
        );
    }
    Ok(reply)
}

/// Include tables without a harness (such as the FTS rowid map) and cited
/// fact/publication rows, which use source_session_id instead of session_id.
pub(crate) fn tables(conn: &Connection) -> Result<Vec<(String, String, bool)>, String> {
    conn.prepare("SELECT m.name, p.name,
        EXISTS(SELECT 1 FROM pragma_table_info(m.name) WHERE name='harness')
        FROM sqlite_master m JOIN pragma_table_info(m.name) p
        WHERE m.type='table' AND p.name IN ('session_id','source_session_id') ORDER BY m.name,p.name")
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .map_err(|e| e.to_string())
}

fn destination_scope(
    conn: &Connection,
    table: &str,
    column: &str,
    harness: bool,
    inspect_keys: bool,
) -> Result<&'static str, String> {
    // A row under another harness is also an occupant if the owner's
    // session id participates in a unique key without the harness.
    let shared = inspect_keys
        && harness
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_index_list(?1) l
          WHERE l.\"unique\"=1
          AND EXISTS(SELECT 1 FROM pragma_index_info(l.name) WHERE name=?2)
          AND NOT EXISTS(SELECT 1 FROM pragma_index_info(l.name) WHERE name='harness'))",
                params![table, column],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?;
    Ok(if harness && !shared {
        "harness=?2"
    } else {
        "?2 IS NOT NULL"
    })
}

fn owner_exists_sql(
    table: &str,
    column: &str,
    scope: &str,
    tail: Option<snapshot::RowidTail>,
) -> String {
    let tail = tail.map_or("", snapshot::RowidTail::filter);
    format!(
        "SELECT EXISTS(SELECT 1 FROM {} WHERE {}=?1 AND {scope}{tail})",
        move_batches::quoted(table),
        move_batches::quoted(column)
    )
}

fn owner_exists(
    conn: &Connection,
    sql: &str,
    (harness, session): (&str, &str),
    tail: Option<snapshot::RowidTail>,
) -> Result<bool, String> {
    match tail {
        Some(tail) => conn.query_row(sql, params![session, harness, tail.bound()], |r| r.get(0)),
        None => conn.query_row(sql, params![session, harness], |r| r.get(0)),
    }
    .map_err(|error| error.to_string())
}

fn check_destination(
    conn: &Connection,
    source: (&str, &str),
    target: (&str, &str),
    inspect_keys: bool,
    stamp: Option<&snapshot::SourceStamp>,
    closed_through: Option<i64>,
) -> Result<(), String> {
    if let Some(border) = closed_through {
        stored_rows::check_destination(conn, source, target, border)?;
    }
    // The FTS tables cannot distinguish harnesses at the same session id.
    // Do not sweep a third harness into a move that keeps this shared key.
    if closed_through.is_none() && inspect_keys && source.0 != target.0 && source.1 == target.1 {
        let other: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM message_history_source WHERE session_id=?1 AND harness<>?2)", params![source.1,source.0], |row| row.get(0)).map_err(|error| error.to_string())?;
        if other {
            return Err(
                "target_exists: another harness owns search rows for this session id".into(),
            );
        }
    }
    for (table, column, harness) in tables(conn)? {
        // A harness-only move leaves harnessless rows under their current
        // session id. It likewise must not treat its own harness row as a
        // collision just because a unique index shares the session id.
        if !harness && source.1 == target.1 {
            continue;
        }
        if closed_through.is_some()
            && stored_rows::left_to_commit(&table)
            && table != "message_history_index"
        {
            continue;
        }
        if table == "message_history_fts" {
            // Planning sees legacy rows too. New rows must have map entries,
            // except while a move or import owns its destination. Check
            // those reservations and the map without reading FTS at activation.
            let occupied = if stamp.is_some() {
                crate::import::search_import_claims_destination(conn, target.0, target.1)
                    .map_err(|error| error.to_string())?
                    || unfinished_search_plan_owns(conn, target)?
            } else {
                move_batches::message_rows_exist(conn, &StorageId::own(target.1))
                    .map_err(|error| error.to_string())?
            };
            if occupied {
                return Err(format!(
                    "target_exists: {table} already holds rows under {}/{}",
                    target.0, target.1
                ));
            }
            continue;
        }
        let scope = destination_scope(
            conn,
            &table,
            &column,
            harness,
            inspect_keys && source.1 != target.1,
        )?;
        let tail = stamp.and_then(|stamp| stamp.tail(&table, &column));
        if owner_exists(
            conn,
            &owner_exists_sql(&table, &column, scope, tail),
            target,
            tail,
        )? {
            return Err(format!(
                "target_exists: {table} already holds rows under {}/{}",
                target.0, target.1
            ));
        }
    }
    Ok(())
}

// The retire index groups plan names by the bare chat id. A plan with a
// known harness only reserves its own name. Full-text rows have no harness.
fn unfinished_search_plan_owns(conn: &Connection, target: (&str, &str)) -> Result<bool, String> {
    let plans =
        crate::retire::rows::unfinished_plans(conn, target.1).map_err(|error| error.to_string())?;
    for key in plans {
        if let Some(raw) = key.strip_prefix(crate::agent_data::install::KEY_PREFIX) {
            if let Ok([_, harness, session]) = serde_json::from_str::<[String; 3]>(raw) {
                if (harness.as_str(), session.as_str()) != target {
                    continue;
                }
            }
        } else if let Some(source) = key
            .strip_prefix(PROGRESS_PREFIX)
            .and_then(|raw| raw.split_once(':'))
        {
            if source != target {
                if let Some(plan) = move_batches::record(conn, &key)? {
                    let name = &plan["target"];
                    if let (Some(harness), Some(session)) =
                        (name["harness"].as_str(), name["session"].as_str())
                    {
                        if (harness, session) != target {
                            continue;
                        }
                    }
                }
            }
        } else if let Some(name) = key
            .strip_prefix(crate::move_renumber::PROGRESS_PREFIX)
            .and_then(|raw| raw.split_once(':'))
        {
            if name != target {
                continue;
            }
        } else if key == crate::move_in::rekey_progress_key(target.1) {
            if let Some(plan) = move_batches::record(conn, &key)? {
                if let (Some(from), Some(to)) = (plan["from"].as_str(), plan["to"].as_str()) {
                    if target.0 != from && target.0 != to {
                        continue;
                    }
                }
            }
        }
        // A plan with no readable name remains a conservative bare-id hold.
        return Ok(true);
    }
    Ok(false)
}

fn plan_rekey(
    conn: &Connection,
    plan: &Plan,
    (from, source): (&str, &str),
    (to, target): (&str, &str),
    numbering: &Numbering,
    record: &Value,
) -> Result<(), String> {
    let first_stale_stretch = record.get("first_stale_stretch").and_then(Value::as_i64);
    snapshot::check_link_publications(conn, source)?;
    check_destination(
        conn,
        (from, source),
        (to, target),
        numbering.translates_ids(),
        None,
        numbering.closed_through(),
    )?;
    let move_scores = source != target
        && conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM compartment_score_revisions WHERE session_id=?1)
                     OR EXISTS(SELECT 1 FROM compartment_score_selections WHERE session_id=?1)",
                [source],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|error| error.to_string())?;
    for (table, column, harness) in tables(conn)? {
        if !harness && source == target {
            continue;
        }
        if numbering.closed_through().is_some() && stored_rows::left_to_commit(&table) {
            continue;
        }
        let quoted = move_batches::quoted(&table);
        // These tables are deleted and rebuilt by renumbering, so their new
        // rows already use the destination key. Old rowids cannot re-key them.
        if matches!(
            table.as_str(),
            "compression_depth" | "message_fts_rowid_map"
        ) || TRIGGER_METADATA.contains(&table.as_str())
            || (source != target && table == "message_history_index")
            || (move_scores
                && matches!(
                    table.as_str(),
                    "compartment_score_selections" | "compartment_score_revisions"
                ))
            || (record["direct_search_rekey"] == true
                && matches!(
                    table.as_str(),
                    "message_history_source" | "message_history_fts"
                ))
            || (numbering.maps_message_ids() && table == "primer_candidates")
        {
            continue;
        }
        if table == "history_stretches" {
            plan_stretch_rekey(
                conn,
                plan,
                (from, source),
                (to, target),
                first_stale_stretch,
            )
            .map_err(|error| error.to_string())?;
            continue;
        }
        // The previous plugin's tags, replay and marker rows only change
        // owners. The plugin checks the fence and stops serving the chat;
        // the runner has its own part identities and never reads these ids.
        let without_rowid: bool = conn
            .query_row(
                "SELECT wr FROM pragma_table_list WHERE name=?1",
                params![table],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if without_rowid {
            plan_keyed_table(
                conn,
                plan,
                &table,
                &column,
                harness,
                (from, source),
                (to, target),
            )?;
            continue;
        }
        let rows: Vec<i64> = if table == "message_history_fts" {
            move_batches::message_rows(conn, &StorageId::own(source))
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|(rowid, _)| rowid)
                .collect()
        } else if harness {
            move_batches::harness_rows(conn, &table, source)?
                .into_iter()
                .filter_map(|(id, h)| (h == from).then_some(id))
                .collect()
        } else {
            conn.prepare(&format!("SELECT rowid FROM {quoted} WHERE {column}=?1"))
                .and_then(|mut s| s.query_map(params![source], |r| r.get(0))?.collect())
                .map_err(|e| e.to_string())?
        };
        plan.phase(&format!("rekey/{table}"));
        let keep_words = if table == "compartments" {
            format!(
                ",{}",
                crate::context_migrations::summary_words_128::keep_key_on_rename()
            )
        } else {
            String::new()
        };
        for id in rows {
            if harness {
                plan.execute(
                    &format!("UPDATE {quoted} SET {column}=?1,harness=?2{keep_words} WHERE rowid=?3 AND {column}=?4 AND harness=?5"),
                    params![target, to, id, source, from],
                )
            } else {
                plan.execute(
                    &format!("UPDATE {quoted} SET {column}=?1 WHERE rowid=?2 AND {column}=?3"),
                    params![target, id, source],
                )
            }
            .map_err(|e| e.to_string())?;
        }
    }
    if source != target {
        plan_pending_rescores(conn, plan, source, target)?;
    }
    if move_scores {
        plan_scores(conn, plan, source, target)?;
    }
    // Summary and tag updates can create or advance these singleton rows.
    // Move them last, after those triggers have run, including a row that did
    // not exist during discovery. Destination rows here can only be generated
    // by our updates: the preflight above rejected any pre-existing target.
    plan.phase("rekey/trigger_metadata");
    if source != target {
        for table in ["compartment_history_versions", "session_meta"] {
            plan.execute(&format!("DELETE FROM {table} WHERE session_id=?1 AND EXISTS(SELECT 1 FROM {table} WHERE session_id=?2)"),params![target,source]).map_err(|e|e.to_string())?;
            let harness = if table == "session_meta" {
                ",harness=?3"
            } else {
                ""
            };
            let sql = format!("UPDATE {table} SET session_id=?1{harness} WHERE session_id=?2");
            if table == "session_meta" {
                plan.execute(&sql, params![target, source, to])
            } else {
                plan.execute(&sql, params![target, source])
            }
            .map_err(|e| e.to_string())?;
        }
        // A chunks update inserts the destination revision for that same
        // collection. Drop just the generated rows the source will replace.
        if conn.query_row("SELECT EXISTS(SELECT 1 FROM session_meta_collection_revisions WHERE session_id=?1)", [source], |row| row.get::<_,bool>(0)).map_err(|error| error.to_string())? {
            plan.execute("DELETE FROM session_meta_collection_revisions WHERE session_id=?1 AND column_name IN (
            SELECT column_name FROM session_meta_collection_revisions WHERE session_id=?2)", params![target,source]).map_err(|error| error.to_string())?;
            plan.execute("UPDATE session_meta_collection_revisions SET session_id=?1 WHERE session_id=?2", params![target,source]).map_err(|error| error.to_string())?;
        }
        if numbering.closed_through().is_none() {
            numbering
                .stage_search_progress(
                    conn,
                    plan,
                    (from, source),
                    (to, target),
                    record["cut"][0].as_i64().unwrap_or(0),
                )
                .map_err(|error| error.to_string())?;
        }
    } else {
        plan.execute(
            "UPDATE session_meta SET harness=?1 WHERE session_id=?2",
            params![to, target],
        )
        .map_err(|e| e.to_string())?;
    }
    check_indirect_destination(conn, source, to, target)
}

fn plan_stretch_rekey(
    conn: &Connection,
    plan: &Plan,
    (from, source): (&str, &str),
    (to, target): (&str, &str),
    first_stale: Option<i64>,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare("SELECT rowid,stretch_index,first_sequence,last_sequence,first_message,last_message,input_fingerprint
          FROM history_stretches WHERE session_id=?1 AND harness=?2 AND (?3 IS NULL OR stretch_index<?3) ORDER BY rowid")?;
    let mut rows = statement.query(params![source, from, first_stale])?;
    plan.phase("rekey/history_stretches");
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        let index = row.get::<_, i64>(1)?;
        let first = row.get::<_, i64>(2)?;
        let last = row.get::<_, i64>(3)?;
        // The mover itself can change the range and fingerprint before
        // rekeying. Leave a new stretch that reused the rowid under the source key.
        let (start, end, fingerprint) = match plan.stretch_coordinates(index) {
            Some(projected) => projected,
            None => (
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
            ),
        };
        plan.execute("UPDATE history_stretches SET session_id=?1,harness=?2
                WHERE rowid=?3 AND session_id=?4 AND harness=?5 AND stretch_index=?6
                AND first_sequence=?7 AND last_sequence=?8 AND first_message=?9 AND last_message=?10 AND input_fingerprint=?11",
            params![target, to, id, source, from, index, first, last, start, end, fingerprint])?;
    }
    Ok(())
}

fn check_indirect_destination(
    conn: &Connection,
    source: &str,
    to: &str,
    target: &str,
) -> Result<(), String> {
    if source != target
        && owner_exists(
            conn,
            &owner_exists_sql("rescore_items", "target_session_id", "?2 IS NOT NULL", None),
            (to, target),
            None,
        )?
    {
        return Err("target_exists: rescore_items already holds a destination key".into());
    }
    let (low, high) = move_batches::search_skip_bounds(target);
    let skipped: Vec<String> = conn
        .prepare(move_batches::SEARCH_SKIP_ROWS)
        .and_then(|mut s| s.query_map(params![low, high], |r| r.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    for key in skipped {
        if let Some(Ok(Value::Array(names))) = key
            .strip_prefix("message_index_skip:")
            .map(serde_json::from_str::<Value>)
        {
            if source != target && names.first().and_then(Value::as_str) == Some(target) {
                return Err("target_exists: destination has skipped search rows".into());
            }
        }
    }
    // Global memories moved from the old user-memory table keep their
    // candidates' provenance in `metadata_json`.
    for (table, column, from) in [
        (
            "user_memories",
            "json_extract(metadata_json, '$.source_candidate_provenance')",
            "memories WHERE level = 'global'",
        ),
        ("primers", "source_candidate_provenance", "primers"),
    ] {
        let rows: Vec<String> = conn.prepare(&format!("SELECT provenance FROM (SELECT {column} AS provenance FROM {from}) WHERE provenance LIKE '%' || ?1 || '%'"))
            .and_then(|mut s|s.query_map(params![target],|r|r.get(0))?.collect()).map_err(|e|e.to_string())?;
        for text in rows {
            let Ok(Value::Array(sources)) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if sources.iter().any(|row| {
                row["session_id"].as_str() == Some(target)
                    && row
                        .get("harness")
                        .and_then(Value::as_str)
                        .map_or(source != target, |h| h == to)
            }) {
                return Err(format!(
                    "target_exists: {table} already cites the destination"
                ));
            }
        }
    }
    Ok(())
}

fn plan_pending_rescores(
    conn: &Connection,
    plan: &Plan,
    source: &str,
    target: &str,
) -> Result<(), String> {
    let items: Vec<String> = conn.prepare("SELECT id FROM rescore_items WHERE target_session_id=?1 AND state='pending' ORDER BY id")
        .and_then(|mut s| s.query_map([source], |row| row.get(0))?.collect()).map_err(|e| e.to_string())?;
    plan.phase("rekey/rescore_items");
    for id in items {
        plan.execute("UPDATE rescore_items SET target_session_id=?1 WHERE id=?2 AND target_session_id=?3 AND state='pending'", params![target,id,source]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn plan_scores(conn: &Connection, plan: &Plan, source: &str, target: &str) -> Result<(), String> {
    let selections: Vec<(i64,Option<i64>)> = conn.prepare("SELECT sequence,revision_id FROM compartment_score_selections WHERE session_id=?1 ORDER BY sequence")
        .and_then(|mut s| s.query_map([source],|row|Ok((row.get(0)?,row.get(1)?)))?.collect()).map_err(|error|error.to_string())?;
    let revisions: Vec<i64> = conn
        .prepare("SELECT id FROM compartment_score_revisions WHERE session_id=?1 ORDER BY id")
        .and_then(|mut s| s.query_map([source], |row| row.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    let captured = selections
        .iter()
        .map(|&(sequence, _)| sequence)
        .collect::<Vec<_>>();
    let without_revision = selections
        .iter()
        .filter_map(|&(sequence, revision)| revision.is_none().then_some(sequence))
        .collect::<Vec<_>>();
    plan.phase("rekey/compartment_scores");
    plan.execute(
        move_batches::REKEY_SCORES,
        params![
            source,
            target,
            json!(revisions).to_string(),
            json!(captured).to_string(),
            json!(without_revision).to_string()
        ],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn plan_keyed_table(
    conn: &Connection,
    plan: &Plan,
    table: &str,
    column: &str,
    harness: bool,
    source: (&str, &str),
    target: (&str, &str),
) -> Result<(), String> {
    let keys: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk>0 ORDER BY pk")
        .and_then(|mut s| s.query_map(params![table], |r| r.get(0))?.collect())
        .map_err(|e| e.to_string())?;
    let filter = if harness {
        format!("{column}=?1 AND harness=?2")
    } else {
        format!("{column}=?1 AND ?2 IS NOT NULL")
    };
    let quoted = move_batches::quoted(table);
    let names = keys
        .iter()
        .map(|key| move_batches::quoted(key))
        .collect::<Vec<_>>()
        .join(",");
    let rows: Vec<Vec<rusqlite::types::Value>> = conn
        .prepare(&format!("SELECT {names} FROM {quoted} WHERE {filter}"))
        .and_then(|mut s| {
            s.query_map(params![source.1, source.0], |r| {
                (0..keys.len()).map(|i| r.get(i)).collect()
            })?
            .collect()
        })
        .map_err(|e| e.to_string())?;
    let offset = if harness { 3 } else { 2 };
    let predicates = keys
        .iter()
        .enumerate()
        .map(|(i, key)| format!("{}=?{}", move_batches::quoted(key), offset + i))
        .collect::<Vec<_>>()
        .join(" AND ");
    let update = if harness {
        format!("{column}=?1,harness=?2")
    } else {
        format!("{column}=?1")
    };
    plan.phase(&format!("rekey/{table}"));
    for row in rows {
        let mut args = vec![rusqlite::types::Value::Text(target.1.into())];
        if harness {
            args.push(rusqlite::types::Value::Text(target.0.into()));
        }
        args.extend(row);
        let bound: Vec<&dyn rusqlite::ToSql> =
            args.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
        plan.execute(
            &format!("UPDATE {quoted} SET {update} WHERE {predicates}"),
            &bound,
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn verify_source(
    conn: &Connection,
    from: &str,
    source: &str,
    to: &str,
    target: &str,
    progress: &Value,
    translated: bool,
) -> Result<(), String> {
    for (table, column, harness) in tables(conn)? {
        if !harness && source == target {
            continue;
        }
        let count = source_row_count(conn, &table, &column, harness, from, source)?;
        if count > 0 {
            return Err(source_changed(source, &table, count));
        }
    }
    let found: u64 = if translated {
        move_batches::search_source_rows(conn, &StorageName::own(to, target))
            .map_err(|e| e.to_string())?
            .len() as u64
    } else {
        conn.query_row(
            "SELECT count(*) FROM message_history_source WHERE session_id=?1 AND harness=?2",
            params![target, to],
            |r| crate::store::read_unsigned(r, 0),
        )
        .map_err(|e| e.to_string())?
    };
    if progress["source_rows"]
        .as_u64()
        .is_some_and(|expected| expected != found)
    {
        return Err(source_changed(source, "message_history_source", 1));
    }
    let rows = if translated {
        move_batches::all_message_rows
    } else {
        move_batches::message_rows_with_positions
    };
    let found = rows(conn, &StorageId::own(target))
        .map_err(|e| e.to_string())?
        .len() as u64;
    if progress["search_rows"]
        .as_u64()
        .is_some_and(|expected| expected != found)
    {
        return Err(source_changed(source, "message_history_fts", 1));
    }
    Ok(())
}

fn source_row_count(
    conn: &Connection,
    table: &str,
    column: &str,
    harness: bool,
    from: &str,
    source: &str,
) -> Result<usize, String> {
    if table == "message_history_fts" {
        return move_batches::message_rows(conn, &StorageId::own(source))
            .map(|rows| rows.len())
            .map_err(|error| error.to_string());
    }
    let filter = if harness {
        format!("{column}=?1 AND harness=?2")
    } else {
        format!("{column}=?1 AND ?2 IS NOT NULL")
    };
    conn.query_row(
        &format!(
            "SELECT count(*) FROM {} WHERE {filter}",
            move_batches::quoted(table)
        ),
        params![source, from],
        |row| crate::store::read_unsigned(row, 0),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
#[test]
fn runner_move_final_verification_reads_search_rows_by_rowid() {
    let mut conn = ContextDb::fresh_in_memory();
    conn.execute_batch("INSERT INTO message_history_fts(rowid,session_id,message_id,message_ordinal,role,content)
        VALUES(11,'destination','m1',1,'user','message');
        INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid) VALUES('destination',1,11);").unwrap();
    let progress = json!({"search_rows":1,"source_rows":0});
    crate::search::messages::row_map_tests::assert_fts_seeks(&mut conn, true, |conn| {
        verify_source(conn, "pi", "source", "mock", "destination", &progress, true).unwrap();
    });
}

fn check_fences(
    conn: &Connection,
    from: &str,
    to: &str,
    harness: &str,
    session: &str,
    runner: &str,
) -> Result<Option<Value>, String> {
    let source = move_batches::record(conn, from)?;
    let incoming = source.as_ref().is_none_or(|record| {
        record["state"] == "moved"
            && record["harness"] == harness
            && record["session"] == session
            && (record["source_runner_entries"] != true || record["runner"] == runner)
    });
    if !incoming || move_batches::record(conn, to)?.is_some() {
        return Err(already_moved(session));
    }
    Ok(source.filter(|record| record["source_runner_entries"] == true))
}

fn already_moved(session: &str) -> String {
    format!("session_already_moved: {session} already has an outgoing move or the destination was moved")
}

fn check_incoming_moves(
    conn: &Connection,
    retry: &str,
    keys: [(&str, &str); 2],
) -> Result<(), String> {
    // The progress cursor is durable before rows change. Its `done` state
    // only means the context batches finished; the source fence commits the
    // whole move, including the destination's saved view.
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT key, value FROM schema_migrations_meta WHERE key GLOB (?1 || '*') AND key<>?2",
        )
        .and_then(|mut s| {
            s.query_map([PROGRESS_PREFIX, retry], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect()
        })
        .map_err(|e| e.to_string())?;
    for (key, body) in rows {
        let Ok(progress) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        if progress["state"] == "staging" {
            continue;
        }
        let target = &progress["target"];
        let Some((harness, session)) = keys.into_iter().find(|&(harness, session)| {
            target["harness"] == harness && target["session"] == session
        }) else {
            continue;
        };
        let source_key = &key[PROGRESS_PREFIX.len()..];
        let fence = match source_key.split_once(':') {
            Some((harness, session)) => move_batches::record(conn, &fence_key(harness, session))?,
            None => None,
        };
        let finished = progress["state"] == "done"
            && fence.is_some_and(|fence| {
                fence["state"] == "moved"
                    && fence["source_runner_entries"] == true
                    && fence["harness"] == harness
                    && fence["session"] == session
                    && fence["runner"] == target["runner"]
            });
        if !finished {
            return Err(format!("incoming_move_unfinished: {harness}/{session} is the destination of an unfinished runner move"));
        }
    }
    Ok(())
}

fn abandoned_stages(conn: &Connection, keys: [(&str, &str); 2]) -> Result<Vec<String>, String> {
    let mut statement = conn
        .prepare("SELECT key,value FROM schema_migrations_meta WHERE key GLOB (?1 || '*')")
        .map_err(|error| error.to_string())?;
    let candidates = statement
        .query_map([PROGRESS_PREFIX], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?;
    let mut stages = Vec::new();
    for candidate in candidates {
        let (key, body) = candidate.map_err(|error| error.to_string())?;
        let Ok(record) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        if record["state"] == "staging"
            && keys.iter().any(|&(harness, session)| {
                key == progress_key(harness, session)
                    || (record["target"]["harness"] == harness
                        && record["target"]["session"] == session)
            })
        {
            stages.push(key);
        }
    }
    Ok(stages)
}

// Render using the same inputs the mover used before it prepared the view.
#[cfg(test)]
pub(super) fn render_rekeyed_for_test(
    db: Arc<ContextDb>,
    request: &MoveRequest,
    progress: &Value,
) -> Result<Moved, String> {
    let snapshot::SessionInputs {
        mut session,
        settings,
        cut,
    } = snapshot::SessionInputs::new(
        Arc::clone(&db),
        &crate::pass::Settings::default().into(),
        request,
        progress,
        snapshot::HeadOwner {
            project: request.project.clone(),
            agent_id: None,
            memory_context: None,
        },
    )?;
    session.load_summaries();
    let view = session
        .first_view_after_move(&settings, cut.as_ref().map(|(n, mid)| (*n, mid.as_str())))?;
    let tag_checkpoint = db.with_connection(|conn| request.runner_tag_checkpoint(conn))?;
    Ok(Moved {
        view,
        tag_checkpoint,
        warnings: Vec::new(),
        source_state_kept: Some(true),
        fallback_ranges: progress["fallback_ranges"].as_u64().unwrap_or(0),
        consolidated_blocks: progress["consolidated_blocks"].as_u64().unwrap_or(0),
        late_source_rows: Default::default(),
        source_advanced: false,
        closed: None,
    })
}
