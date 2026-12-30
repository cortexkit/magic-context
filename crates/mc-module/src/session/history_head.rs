//! The history head (`m[0]`/`m[1]`) and the mural it carries.

use super::*;
use crate::memory_render::Level;
use crate::summary::stretch::print::Run;
use cortexkit_role_compaction::read::Role;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

#[cfg(test)]
type AfterHeadRead = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_MOVE_HEAD_READ: std::cell::RefCell<Option<AfterHeadRead>> = const { std::cell::RefCell::new(None) };
    static TEST_FOLD_CLOCK: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

impl Session {
    #[cfg(test)]
    pub(crate) fn at_fold_time<T>(now: i64, run: impl FnOnce() -> T) -> T {
        struct RestoreClock(Option<i64>);
        impl Drop for RestoreClock {
            fn drop(&mut self) {
                TEST_FOLD_CLOCK.set(self.0);
            }
        }
        let _restore = RestoreClock(TEST_FOLD_CLOCK.replace(Some(now)));
        run()
    }

    #[cfg(test)]
    pub(crate) fn after_move_head_read(hook: impl FnOnce() + 'static) {
        AFTER_MOVE_HEAD_READ.with_borrow_mut(|slot| *slot = Some(Box::new(hook)));
    }

    /// The history head, and the cut when the newest summary's last message
    /// is still in the transcript. Only presets with a summarizer have a
    /// head. A due fold renders `m[0]` again from everything current.
    pub(super) fn history_ops(
        &mut self,
        settings: &Settings,
        flush: bool,
    ) -> (Vec<EditOp>, Option<u64>) {
        self.history_ops_through(settings, flush, self.summaries.len())
    }

    pub(super) fn history_ops_through(
        &mut self,
        settings: &Settings,
        flush: bool,
        visible: usize,
    ) -> (Vec<EditOp>, Option<u64>) {
        let _timing = crate::notice_cost_timing::span("build.history_ops");
        if !self.features.summarizer {
            return (Vec::new(), None);
        }
        // Read before the render, so a memory saved while it runs is not
        // taken for one that was there.
        let sources = self
            .shows_no_history(visible)
            .then(|| self.head_sources(settings))
            .flatten();
        let mut ops = self.render_head_inner(settings, flush, None, true, visible);
        // A head kept as the latest view shows it (a read it needs failed,
        // see `head_as_shown`, which leaves no next baseline) carries no
        // newer summary. The cut then stays where that view has it: moving
        // it would hide messages whose summary the head does not show.
        let held = self.next_baseline.is_none();
        let through = if held {
            self.latest.as_ref().and_then(|view| {
                view.edits.iter().find_map(|edit| match &edit.op {
                    EditOp::Cut { through } => Some(through.clone()),
                    _ => None,
                })
            })
        } else {
            self.summarized_cut_message(visible)
        };
        let cut = through.and_then(|through| self.cut_ending(through));
        if cut.is_none() && self.shows_no_history(visible) && head::is_empty_head(&ops) {
            // Two empty messages in front of a conversation tell the model
            // nothing, yet the provider would cache the whole request again
            // and signed thinking after them would become invalid. The head
            // waits for something to show, which its first fold then holds.
            ops.clear();
            self.empty_head = sources;
            if self.baseline.is_none() {
                self.next_baseline = None;
                self.head_stale = false;
            }
        }
        if let Some((_, through)) = &cut {
            ops.push(EditOp::Cut {
                through: through.clone(),
            });
        }
        (ops, cut.map(|(ordinal, _)| ordinal))
    }

    /// Whether the chat has messages but no summary and no cut, and its
    /// latest view shows no history head either. A chat without a message
    /// doesn't count: the provider has cached nothing of it, so even an
    /// empty head costs nothing there.
    fn shows_no_history(&self, visible: usize) -> bool {
        visible == 0
            && self.cut.is_none()
            && !self.index.entries().is_empty()
            && !self.latest.as_ref().is_some_and(|view| {
                view.edits
                    .iter()
                    .any(|edit| head::is_head(&edit.op) || matches!(edit.op, EditOp::Cut { .. }))
            })
    }

    /// The message the next view's cut should end on: the newest summary's
    /// last one.
    fn summarized_cut_message(&self, visible: usize) -> Option<String> {
        let last = self.summaries[..visible].last();
        let summarized = last.map(|last| last.end_message_id.clone());
        // Entries through the numbers floor that render nothing a
        // summary would keep are cut past without one.
        match self.numbers_covered.as_ref().filter(|covered| {
            self.index.ordinal_of(&covered.mid) == Some(covered.ordinal)
                && last.is_none_or(|last| (last.end_message as u64) < covered.ordinal)
        }) {
            Some(covered) => Some(covered.mid.clone()),
            None => summarized,
        }
    }

    /// Where a cut through the message `through` can end: its ordinal and
    /// message id, or `None` when no cut is possible.
    fn cut_ending(&self, through: String) -> Option<(u64, String)> {
        // The cut message held only by its anchor ends the cut the runner
        // already applies: no running call can sit there, and it is in
        // the request as that cut, so it ends this cut as it is.
        if let Some(anchor) = self.index.cut_anchor().filter(|a| a.mid == through) {
            return Some((anchor.ordinal, anchor.mid.clone()));
        }
        let entries = self.index.entries();
        let end = entries.iter().position(|entry| entry.mid == through)?;
        // Where the real cut message would end the cut (the newest entry
        // before a running call, or before the message the request ends
        // on), the anchor ends it: it stands first in the index, as the
        // cut the runner already applies.
        let anchor = self
            .index
            .cut_anchor()
            .map(|anchor| (anchor.ordinal, anchor.mid.clone()));
        let from_entries = || -> Option<(u64, String)> {
            // A tool still running can't be cut (compaction contract W6.5),
            // yet the summarizer reads past a call left running long ago, as
            // the plugin does. The cut then stops before it, so views keep
            // landing; the summary may repeat what those messages still show
            // until the runner finishes or fails the call.
            let running = entries[..=end].iter().position(|entry| {
                crate::neutral::carried_parts(entry).any(|part| match &part.body {
                    PartBody::Tool(tool) => !crate::neutral::is_finished(&tool.status),
                    _ => false,
                })
            });
            let Some(running) = running else {
                // The message the request ends on is never cut, so the
                // request always ends with a message the runner shows as it
                // is (compaction contract rule PR6; runners refuse such a
                // view). A trailing system note does not replace the final
                // user or tool turn; entries with no parts render nothing.
                let last = entries
                    .iter()
                    .rposition(|entry| {
                        entry.role != Role::System && crate::neutral::has_carried_parts(entry)
                    })
                    .or_else(|| entries.iter().rposition(crate::neutral::has_carried_parts))
                    .or_else(|| {
                        entries
                            .iter()
                            .rposition(|entry| !crate::neutral::is_absent_from_request(entry))
                    })?;
                let limit = if end >= last {
                    last.checked_sub(1)?
                } else {
                    end
                };
                let endpoint = entries[..=limit]
                    .iter()
                    .rfind(|entry| !crate::neutral::is_absent_from_request(entry))?;
                return Some((endpoint.ordinal, endpoint.mid.clone()));
            };
            tracing::info!(
                session = %self.key.session,
                ordinal = %entries[running].ordinal,
                "ck-mc: session: the cut stops before a message whose tool call is still running"
            );
            self.warn_running_cut(entries[running].ordinal, entries[end].ordinal);
            // With nothing held before the running call, no new cut: the
            // view carries the cut the runner has now.
            let before = entries[..running]
                .iter()
                .rfind(|entry| !crate::neutral::is_absent_from_request(entry))?;
            Some((before.ordinal, before.mid.clone()))
        };
        from_entries().or(anchor)
    }

    fn warn_running_cut(&self, running: u64, through: u64) {
        const MIN_SUMMARIZED_BEHIND: u64 = 200;
        if through.saturating_sub(running) < MIN_SUMMARIZED_BEHIND {
            return;
        }
        // Count only messages covered by summaries, not gaps in coverage
        // or the ordinal kept for the call itself.
        let mut covered = running;
        let mut summarized = 0;
        for summary in self.summaries.iter() {
            let start = (summary.start_message as u64).max(covered + 1);
            let end = (summary.end_message as u64).min(through);
            if start <= end {
                summarized += end - start + 1;
                covered = end;
                if covered == through {
                    break;
                }
            }
        }
        if summarized < MIN_SUMMARIZED_BEHIND {
            return;
        }
        // A worker can be evicted and recreated without restarting ck-mc.
        static WARNED: OnceLock<Mutex<HashSet<SessionRef>>> = OnceLock::new();
        if WARNED
            .get_or_init(Mutex::default)
            .lock()
            .unwrap()
            .insert(self.key.clone())
        {
            tracing::warn!(
                session = %self.key.session,
                ordinal = running,
                summarized_messages = summarized,
                "ck-mc: session: a running tool call keeps summarized messages in the request"
            );
        }
    }

    /// Whether summaries wait for a view: one was published since the last
    /// view the runner took, or the chat has no view, or its view cuts
    /// earlier than the summaries allow. A cut can stop short of the newest
    /// summary (a tool call still running, the message the request ends on),
    /// so it is compared with the cut the next view would have. The newest
    /// view's own cut counts, not `self.cut`, which stays behind for a cut
    /// that no summary ends on.
    pub(super) fn summaries_await_view(&self) -> bool {
        let shown = self
            .latest
            .as_ref()
            .and_then(move_floor::cut_of)
            .and_then(|mid| self.index.cut_ordinal_of(mid))
            .or(self.cut);
        !self.summaries.is_empty()
            && (self.summary_unshown
                || self.latest.is_none()
                || self
                    .summarized_cut_message(self.summaries.len())
                    .and_then(|through| self.cut_ending(through))
                    .is_some_and(|(ordinal, _)| shown.is_none_or(|cut| cut < ordinal)))
    }

    /// Whether a person's flush makes the chat's first baseline now.
    pub(super) fn flush_makes_first_baseline(&mut self, settings: &Settings) -> bool {
        self.features.summarizer
            && self.baseline.is_none()
            && (self.summaries_await_view() || self.has_head_to_show(settings))
    }

    /// The history head's edits: `m[0]` (kept unless a fold is due) and
    /// `m[1]` with what changed since. The baseline they set counts once the
    /// runner takes the view.
    ///
    /// When memories cannot be read, the head stays as the latest view shows
    /// it: an empty read would otherwise state every shown memory as removed,
    /// and the next good read as updated again.
    pub(super) fn render_head(&mut self, settings: &Settings) -> Vec<EditOp> {
        self.render_head_with_stretches(settings, false, None)
    }

    pub(super) fn render_head_for(&mut self, settings: &Settings, flush: bool) -> Vec<EditOp> {
        self.render_head_inner(settings, flush, None, true, self.summaries.len())
    }

    pub(super) fn render_head_with_stretches(
        &mut self,
        settings: &Settings,
        flush: bool,
        prepared_stretches: Option<&[crate::summary::stretch::HistoryStretch]>,
    ) -> Vec<EditOp> {
        // Offline moves keep the old saved-state bytes. Only a rebuild
        // while serving the session records the fold time.
        self.render_head_inner(
            settings,
            flush,
            prepared_stretches,
            false,
            self.summaries.len(),
        )
    }

    fn render_head_inner(
        &mut self,
        settings: &Settings,
        flush: bool,
        prepared_stretches: Option<&[crate::summary::stretch::HistoryStretch]>,
        record_fold_time: bool,
        visible: usize,
    ) -> Vec<EditOp> {
        let _timing = crate::build_timing::stage("head.render");
        self.release_summary_bodies();
        // A manual flush refreshes only the delta. When a flush can make a
        // missing baseline, it takes the normal first-render path instead.
        if flush && self.baseline.is_none() {
            return self.head_as_shown("no first baseline to show on flush");
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        #[cfg(test)]
        let now = TEST_FOLD_CLOCK.get().unwrap_or(now);
        let shape = self.head_shape(settings);
        self.log_memory_budget_bound(settings, shape.history_budget_tokens);
        // With memory off, the history head shows no memories and no user
        // profile, as the standalone plugin's does. The user profile is the
        // person's, read whatever the session's project.
        let reader =
            crate::memory_profile::visibility::Reader::for_session(self.memory_context.as_ref());
        let mut rows = Vec::new();
        let reading = crate::build_timing::stage("head.memories");
        if let Some(db) = self.db.clone() {
            let project = self.memory_project();
            // The session's workspace is Entorhinal's, from its memory context.
            let workspace_id = self.memory_workspace();
            let agent = self.workspace_head().map(|head| head.agent.as_str());
            if let Some(gate) = &self.live_move_gate {
                let key = self.key.clone();
                let inputs = db.with_connection(|conn| {
                    let tx = conn.transaction().map_err(|error| error.to_string())?;
                    let moves = crate::agent_data::gate::SetupMoves::read_in(&tx, &key)?;
                    gate.learn_setup_moves(moves);
                    match gate.check(&key) {
                        Err(hold) => Ok::<_, String>(Err(hold)),
                        Ok(()) => {
                            let rows = if shape.memory_enabled {
                                crate::head_memories::read_session_rows(
                                    &tx,
                                    project,
                                    workspace_id,
                                    agent,
                                    now,
                                    &reader,
                                )
                                .map_err(|error| error.to_string())?
                            } else {
                                Vec::new()
                            };
                            Ok(Ok(rows))
                        }
                    }
                });
                match inputs {
                    Ok(Ok(read)) => rows = read,
                    Ok(Err(hold)) => {
                        self.build_move_hold = Some(hold);
                        return Vec::new();
                    }
                    Err(error) => {
                        return self
                            .head_as_shown(&format!("reading the history head inputs: {error}"))
                    }
                }
                #[cfg(test)]
                AFTER_MOVE_HEAD_READ
                    .with_borrow_mut(Option::take)
                    .into_iter()
                    .for_each(|hook| hook());
            } else if shape.memory_enabled {
                match db.with_connection(|conn| {
                    crate::head_memories::read_session_rows(
                        conn,
                        project,
                        workspace_id,
                        agent,
                        now,
                        &reader,
                    )
                }) {
                    Ok(read) => rows = read,
                    Err(error) => return self.head_as_shown(&format!("reading memories: {error}")),
                }
            }
        }
        drop(reading);
        let classes = self
            .head_classes
            .get_or_insert_with(|| crate::head_memories::classes_for(self.memory_context.as_ref()))
            .clone();
        let categories = self.memory_categories();
        let model_key = format!(
            "{}/{}",
            self.conditions.model.provider, self.conditions.model.model
        );
        // Put back below; a head that stays as shown leaves it unset, so the
        // next build computes it again.
        let mut head_summaries = self.head_summaries.take();
        let history_budget_tokens = shape.history_budget_tokens;
        // A fold reads every summary's row (see below); between folds the
        // head needs only the summaries newer than its baseline.
        let fold_inputs = head::Inputs {
            counter: crate::count::Counter::for_model(Some(&model_key)),
            summaries: &[],
            docs: "",
            rows: &rows,
            classes: &classes,
            categories: &categories,
            guide_at: self.guide_at(settings),
            now_ms: now,
            gone: &[],
            history_budget_tokens,
            history_local_budget_tokens: history_local_budget(history_budget_tokens, &model_key),
            memory_budget_tokens: settings.memory_budget_tokens,
            profile_budget_tokens: settings.profile_budget_tokens,
        };
        let active: std::collections::HashSet<i64> = rows.iter().map(|row| row.id).collect();
        // Shown memories that left the active set get their rows, which say
        // whether they were archived or merged.
        let gone_from = |base: &Baseline| -> Result<crate::head_memories::DeltaRows, String> {
            let _timing = crate::build_timing::stage("head.memories");
            let missing: Vec<i64> = base
                .shown_ids()
                .into_iter()
                .filter(|id| !active.contains(id))
                .collect();
            match &self.db {
                Some(db) => db
                    .with_connection(|conn| {
                        crate::head_memories::rows_for_delta(conn, &missing, &reader)
                    })
                    .map_err(|error| error.to_string()),
                None => Ok(Default::default()),
            }
        };
        // A fold draws the mural afresh; between folds `m[0]` keeps the one
        // it was folded with, as in the plugin.
        let mut drawn: Option<Option<crate::mural::Mural>> = None;
        let mut folded = |summaries: &mut [StoredCompartment]| -> Result<Baseline, String> {
            let stretches = match prepared_stretches {
                Some(stretches) => std::borrow::Cow::Borrowed(stretches),
                None => {
                    let _timing = crate::build_timing::stage("head.stretches");
                    std::borrow::Cow::Owned(
                        self.summary_store()
                            .map(|(db, harness, session)| {
                                crate::summary::stretch::history_stretches(db, harness, session)
                            })
                            .transpose()?
                            .unwrap_or_default(),
                    )
                }
            };
            if prepared_stretches.is_none() {
                self.date_summaries(summaries);
            }
            let docs = self
                .project
                .as_ref()
                .filter(|_| !shape.project_docs_disabled)
                .map(|project| {
                    let _timing = crate::build_timing::stage("head.docs");
                    crate::project_docs::read_project_docs_canonical(&project.root).rendered_block
                })
                .unwrap_or_default();
            let inputs = head::Inputs {
                docs: &docs,
                summaries,
                ..fold_inputs
            };
            // The writer may not have checked externally changed summaries yet.
            // Validate the cut against the rows this fold will actually render.
            let run = {
                let _timing = crate::build_timing::stage("head.stretch_choice");
                Run::new(
                    &stretches,
                    summaries,
                    inputs.history_local_budget_tokens as f64,
                    inputs.counter,
                    self.summaries.undated_counts(),
                    self.baseline.as_ref().is_some_and(|base| base.printed_once),
                )
                .checked(summaries)
            };
            let chosen = head::chosen_at_fold(&inputs);
            let mural = drawn.get_or_insert_with(|| {
                self.draw_mural(
                    settings,
                    shape.memory_enabled,
                    inputs.rows,
                    &chosen.left_out(inputs.rows),
                )
            });
            let mut base = head::fold_with_run(
                &inputs,
                &chosen.shown,
                mural.as_ref().map(|mural| mural.content_hash.as_str()),
                self.summaries.counts(),
                run,
            );
            base.chosen_at_ms = record_fold_time.then_some(now);
            base.shape = Some(shape.clone());
            Ok(base)
        };
        let mut fresh_fold = true;
        let mut base = match (
            &self.baseline,
            (self.fold_due && !flush) || self.agent_head_owner_changed(),
        ) {
            (Some(baseline), false) => {
                fresh_fold = false;
                baseline.as_ref().clone()
            }
            _ => match self.folded_rows(visible) {
                Ok(mut summaries) => match folded(&mut summaries) {
                    Ok(base) => base,
                    Err(error) => {
                        return self.head_as_shown(&format!("reading history stretches: {error}"))
                    }
                },
                Err(unread) => return self.head_as_shown_for(unread),
            },
        };
        // A baseline in the memory format before levels records what its
        // m[0] shows for the project block only. Building an m[1] on it
        // would announce profile lines m[0] already shows and drop the
        // profile block an earlier m[1] showed, so the head stays as shown
        // until its format fold, which the next permitted notice runs.
        if !fresh_fold && base.format_fold_due(shape.memory_enabled) {
            return self.head_as_shown("the head waits for its memory-format fold");
        }
        let gone = match gone_from(&base) {
            Ok(gone) => gone,
            Err(error) => return self.head_as_shown(&format!("reading memory rows: {error}")),
        };
        let newer = match HeadSummaries::for_base(
            &mut head_summaries,
            &base,
            (&self.summaries, visible),
            self.summary_store(),
            &model_key,
            fold_inputs.counter,
            |rows| {
                if prepared_stretches.is_none() {
                    self.date_summaries(rows);
                }
            },
        ) {
            Ok(newer) => newer,
            Err(unread) => return self.head_as_shown_for(unread),
        };
        let (mut m1, mut next, pressure) = head::delta_with_visibility(
            &base,
            &head::Inputs {
                gone: &gone.gone,
                ..fold_inputs
            },
            &newer,
            &gone.hidden,
        );
        if !flush
            && self.baseline.is_some()
            && !self.fold_due
            && head::needs_refold(&base, pressure, history_budget_tokens, fold_inputs.counter)
        {
            let mut summaries = match self.folded_rows(visible) {
                Ok(summaries) => summaries,
                Err(unread) => return self.head_as_shown_for(unread),
            };
            base = match folded(&mut summaries) {
                Ok(base) => base,
                Err(error) => {
                    return self.head_as_shown(&format!("reading history stretches: {error}"))
                }
            };
            fresh_fold = true;
            // A fold covers every current summary, so none is newer.
            let newer = match HeadSummaries::for_base(
                &mut head_summaries,
                &base,
                (&self.summaries, visible),
                self.summary_store(),
                &model_key,
                fold_inputs.counter,
                |rows| {
                    if prepared_stretches.is_none() {
                        self.date_summaries(rows);
                    }
                },
            ) {
                Ok(newer) => newer,
                Err(unread) => return self.head_as_shown_for(unread),
            };
            // A fresh fold shows every current memory, so none is gone.
            (m1, next, _) = head::delta_with(&base, &fold_inputs, &newer);
        }
        self.head_summaries = head_summaries;
        if let Some(Some(mural)) = drawn {
            self.keep_mural(mural);
        }
        let image = next.mural.as_deref().and_then(|hash| self.mural_png(hash));
        let mut ops = head::head_ops(&next.m0, &m1, image);
        // Between folds `m[0]` is exactly what the runner last applied. That
        // is normally what the baseline renders, but not after ck-mc adopted
        // a newer view from the runner (its own saved state was older, as
        // after a restore): re-rendering the older baseline would rewrite
        // the cached prefix from its start. The older baseline still drives
        // `m[1]`, which may then repeat what `m[0]` shows until the next fold.
        if !fresh_fold {
            if let Some(shown) = self.latest.as_ref().and_then(|view| {
                view.edits.iter().find_map(|edit| match &edit.op {
                    EditOp::Insert { message, .. } if message.id == head::M0_ID => {
                        Some(edit.op.clone())
                    }
                    _ => None,
                })
            }) {
                if let Some(m0) = ops.iter_mut().find(
                    |op| matches!(op, EditOp::Insert { message, .. } if message.id == head::M0_ID),
                ) {
                    *m0 = shown;
                }
            }
        }
        self.next_baseline = Some(match &self.baseline {
            Some(held) if held.as_ref() == &next => held.clone(),
            _ => Arc::new(next),
        });
        if fresh_fold {
            self.note_stretch_check();
        }
        ops
    }

    /// Every summary's row, for a fold.
    fn folded_rows(&self, visible: usize) -> Result<Vec<StoredCompartment>, UnreadSummaries> {
        let _timing = crate::build_timing::stage("head.summaries");
        self.summary_rows_through(visible)
    }

    /// Do not offer a view if a move landed between the renderer's input
    /// reads. Keep both key lookups outside the CPU-heavy render itself.
    pub(super) fn check_move_after_head(&mut self) -> bool {
        let (Some(db), Some(gate)) = (&self.db, &self.live_move_gate) else {
            return true;
        };
        if self.build_move_hold.is_some() {
            return false;
        }
        let read =
            db.with_connection(|conn| crate::agent_data::gate::SetupMoves::read(conn, &self.key));
        let Ok(moves) = read else {
            return false;
        };
        gate.learn_setup_moves(moves);
        match gate.check(&self.key) {
            Ok(()) => true,
            Err(hold) => {
                self.build_move_hold = Some(hold);
                false
            }
        }
    }

    #[cfg(test)]
    pub(super) fn render_flushed_head_for_test(&mut self, settings: &Settings) -> Vec<EditOp> {
        self.render_head_for(settings, true)
    }

    /// The name this chat's message index is stored under, or `None` when it
    /// has none. A read that fails dates no message, as a failed read of the
    /// index itself does.
    fn stored_name(&self, conn: &rusqlite::Connection) -> Option<crate::storage_name::StorageName> {
        crate::storage_name::storage_of(conn, &self.key.harness, &self.key.session)
            .ok()
            .flatten()
    }

    /// Fill in the days each of `rows` shows in its heading: the UTC days
    /// its first and last message were written ([`crate::summary::dates`]).
    /// Each time comes from the first place that knows it: the transcript
    /// index, while the session still holds the message; the times saved for
    /// the messages the index let go at a cut; the message search index,
    /// which also holds the standalone plugin's times for a session moved
    /// from it (the messages before the move never enter this session's
    /// index). Each store is read once, for every time the places before it
    /// left unknown. A day still unknown comes from the nearest timed message
    /// among the saved times and the search index
    /// ([`crate::summary::dates::summary_times`]): a boundary message
    /// without text has no time of its own. A row with either day still
    /// unknown keeps no date.
    ///
    /// So the days depend on the stores and on the messages the session
    /// still holds, and a rebuild after a restart dates as a warm one does,
    /// with one exception: when saving the times at a cut fails (logged), a
    /// rebuild before the cut shows the exact days of the messages it let go,
    /// and every rebuild after it, warm or restarted, the nearest timed
    /// message's day. The times kept for the next try are not read here: a
    /// warm process would then show a day a restarted one cannot. Only a
    /// render that writes headings anew calls this: a fold, or `m[1]` showing
    /// a summary for the first time.
    pub(super) fn date_summaries(&self, rows: &mut [StoredCompartment]) {
        use std::collections::{BTreeSet, HashMap};
        let _timing = crate::build_timing::stage("head.dates");
        let held = |mid: &str| {
            self.index
                .ordinal_of(mid)
                .and_then(|ordinal| self.index.at(ordinal))
                .map(|entry| entry.written_at)
                .filter(|written| *written > 0)
        };
        let unheld: BTreeSet<(i64, &str)> = rows
            .iter()
            .flat_map(|row| {
                [
                    (row.start_message, row.start_message_id.as_str()),
                    (row.end_message, row.end_message_id.as_str()),
                ]
            })
            .filter(|(_, mid)| held(mid).is_none())
            .collect();
        let saved: HashMap<String, u64> = match &self.store {
            Some(store) if !unheld.is_empty() => {
                let mids: BTreeSet<&str> = unheld
                    .iter()
                    .map(|(_, mid)| *mid)
                    .filter(|mid| !mid.is_empty())
                    .collect();
                store.message_times(&self.key, &mids.into_iter().collect::<Vec<_>>())
            }
            _ => HashMap::new(),
        };
        let unsaved: Vec<(i64, &str)> = unheld
            .iter()
            .filter(|(_, mid)| !saved.contains_key(*mid))
            .copied()
            .collect();
        let searched: HashMap<(i64, String), u64> = match &self.db {
            Some(db) if !unsaved.is_empty() => db.with_spare_reader(|conn| {
                self.stored_name(conn)
                    .map(|name| crate::summary::dates::search_times(conn, &name, &unsaved))
                    .unwrap_or_default()
            }),
            _ => HashMap::new(),
        };
        let day = |number: i64, mid: &str| {
            held(mid)
                .or_else(|| saved.get(mid).copied())
                .or_else(|| searched.get(&(number, mid.to_owned())).copied())
                .and_then(crate::summary::dates::utc_day)
        };
        let mut days: Vec<(Option<String>, Option<String>)> = rows
            .iter()
            .map(|row| {
                (
                    day(row.start_message, &row.start_message_id),
                    day(row.end_message, &row.end_message_id),
                )
            })
            .collect();
        // A boundary message with no time of its own: the nearest timed
        // message ([`crate::summary::dates::summary_times`]), from the saved
        // times and the search index, one indexed query at a time. It is an
        // approximation, so it is looked up afresh at every render and never
        // kept: when a better time arrives, the next full rebuild shows it.
        let undated: Vec<usize> = (0..rows.len())
            .filter(|&i| days[i].0.is_none() || days[i].1.is_none())
            .collect();
        if !undated.is_empty() {
            let mut resolve = |conn: Option<&rusqlite::Connection>| {
                let stored = conn.and_then(|conn| Some((conn, self.stored_name(conn)?)));
                let times = crate::summary::dates::StoredTimes {
                    saved: |near| {
                        self.store
                            .as_ref()
                            .and_then(|store| store.message_time_near(&self.key, near))
                    },
                    searched: |near| {
                        stored.as_ref().and_then(|(conn, name)| {
                            crate::summary::dates::search_time_near(conn, name, near)
                        })
                    },
                };
                for &i in &undated {
                    let row = &rows[i];
                    let found = crate::summary::dates::summary_times(
                        &times,
                        row.start_message,
                        row.end_message,
                    );
                    if let Some((first, last)) = found {
                        let (start, end) = &mut days[i];
                        *start = start
                            .take()
                            .or_else(|| crate::summary::dates::utc_day(first));
                        *end = end.take().or_else(|| crate::summary::dates::utc_day(last));
                    }
                }
            };
            match &self.db {
                Some(db) => db.with_spare_reader(|conn| resolve(Some(conn))),
                None => resolve(None),
            }
        }
        let days = days.into_iter().map(|days| match days {
            (Some(start), Some(end)) => (Some(start), Some(end)),
            _ => (None, None),
        });
        for (row, (start, end)) in rows.iter_mut().zip(days) {
            (row.start_date, row.end_date) = (start, end);
        }
    }

    /// The categories of the session's memory profile, which order the
    /// head's memory groups: those its writes check against, or the bundled
    /// coding profile's for a session without a memory context. A shared
    /// view, built once for the context: taking it copies nothing.
    pub(super) fn memory_categories(&self) -> crate::memory_categories::Categories {
        match &self.memory_categories {
            Some(categories) => categories.clone(),
            None => crate::memory_categories::Categories::bundled().clone(),
        }
    }

    /// The memory block that names the categories a write may use. Only the
    /// session's own profile says which those are, so nothing is named while
    /// it isn't known.
    pub(super) fn guide_at(&self, settings: &Settings) -> Option<Level> {
        self.memory_context
            .as_ref()
            .filter(|_| self.features.summarizer)?;
        if !self.memory_admissions(settings) {
            None
        } else if self.memory_project().is_some() {
            Some(Level::Project)
        } else {
            self.workspace_head().map(|_| Level::Agent)
        }
    }

    /// The memory mural for a fold, or `None` when it is off, the model
    /// doesn't read images, or there is nothing worth drawing. It shows the
    /// project's own memories among `rows` that the fold's text left out for
    /// room (`left_out`). A failure to draw is logged and leaves the mural
    /// out of this fold.
    fn draw_mural(
        &self,
        settings: &Settings,
        memory_enabled: bool,
        rows: &[crate::head_memories::Row],
        left_out: &std::collections::HashSet<i64>,
    ) -> Option<crate::mural::Mural> {
        if !settings.mural_enabled
            || !memory_enabled
            || self.conditions.accepts_images != Some(true)
        {
            return None;
        }
        let _timing = crate::build_timing::stage("head.mural");
        let (db, project) = (self.db.as_ref()?, self.project.as_ref()?);
        let memories: Vec<StoredMemory> = rows
            .iter()
            .filter(|row| row.level == "project" && row.owner == project.id)
            .map(crate::head_memories::Row::stored)
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let categories = self.memory_categories();
        let drawn = db
            .with_connection(|conn| {
                crate::mural::ensure(conn, &project.id, &memories, left_out, &categories, now)
            })
            .map_err(|error| error.to_string());
        drawn.unwrap_or_else(|error| {
            tracing::warn!(
                session = %self.key.session,
                %error,
                "ck-mc: session: the memory mural was left out of this fold"
            );
            None
        })
    }

    /// Keep a newly drawn mural: in memory for the views that repeat `m[0]`,
    /// and in the store for after a restart.
    pub(super) fn keep_mural(&mut self, mural: crate::mural::Mural) {
        use base64::Engine as _;
        if let Some(store) = &self.store {
            if let Err(error) = store.save_head_mural(&self.key, &mural.content_hash, &mural.png) {
                tracing::warn!(%error, "ck-mc: session: saving the memory mural failed");
            }
        }
        let data = base64::engine::general_purpose::STANDARD.encode(&mural.png);
        self.mural_image = Some((mural.content_hash, data));
    }

    /// The image for the mural with checksum `hash`, as a view carries it.
    /// After a restart it comes from the store, so `m[0]` keeps its bytes.
    pub(super) fn mural_png(&mut self, hash: &str) -> Option<InsertedImage> {
        use base64::Engine as _;
        if self
            .mural_image
            .as_ref()
            .is_none_or(|(kept, _)| kept != hash)
        {
            let png = self
                .store
                .as_ref()
                .and_then(|store| store.head_mural(&self.key, hash));
            let Some(png) = png else {
                tracing::info!(
                    session = %self.key.session,
                    "ck-mc: session: the mural image m[0] shows is gone; m[0] goes without it"
                );
                return None;
            };
            let data = base64::engine::general_purpose::STANDARD.encode(&png);
            self.mural_image = Some((hash.to_owned(), data));
        }
        let (_, data) = self.mural_image.as_ref()?;
        Some(InsertedImage::new("image/png", data.clone()))
    }

    /// The history head as the latest view shows it, after a read the head
    /// needs failed: nothing about it changes on this pass.
    /// The held entries with the full output of each tool part whose output
    /// `ops` replace, when ck-mc read it (the answered-images lane does).
    /// The index holds tool output in compact form, so the view checks could
    /// otherwise allow only the part's own number in the replacement and
    /// refuse any other tag its original text quotes (`foreign_tag`), as the
    /// runner, which checks against the full text, would not. `None` when no
    /// op replaces such an output.
    pub(super) fn with_replaced_outputs(
        &self,
        ops: &[EditOp],
    ) -> Option<Vec<cortexkit_role_compaction::read::Entry>> {
        let wanted: BTreeSet<lanes::PartKey> = ops
            .iter()
            .filter_map(|op| match op {
                EditOp::Replace {
                    mid, part, field, ..
                } if field == "output" => Some((mid.clone(), part.clone())),
                _ => None,
            })
            .filter(|key| self.image_outputs.contains_key(key))
            .collect();
        if wanted.is_empty() {
            return None;
        }
        let mut entries = self.index.entries().to_vec();
        for entry in &mut entries {
            for part in &mut entry.parts {
                let key = (entry.mid.clone(), part.id.clone());
                if let (true, PartBody::Tool(tool)) = (wanted.contains(&key), &mut part.body) {
                    tool.output = self.image_outputs.get(&key).cloned();
                }
            }
        }
        Some(entries)
    }

    /// After an undo, removed numbers go to new parts (compaction contract
    /// T4), so the pressure sweep's bookmark can't stay above the highest number
    /// still held: a new output under it did not survive the last pass.
    pub(super) fn clamp_bookmark_to_held(&mut self) {
        self.clamp_bookmark_to(self.index.entries().len());
    }

    /// Clamp the bookmark to the highest number among the first `count`
    /// held entries.
    pub(super) fn clamp_bookmark_to(&mut self, count: usize) {
        let held = self.index.entries()[..count]
            .iter()
            .flat_map(crate::neutral::carried_parts)
            .filter_map(|part| part.tag)
            .max()
            .unwrap_or(0);
        self.reclaim_bookmark = self.reclaim_bookmark.min(held);
        for pending in &mut self.unconfirmed {
            if let Some(bookmark) = &mut pending.before.reclaim_bookmark {
                *bookmark = (*bookmark).min(held);
                pending.before.notice_reclaim_bookmark = Some(*bookmark);
            }
        }
    }

    /// Whether the history head and cut in `history` differ from the latest
    /// view's only in `m[1]`.
    pub(super) fn only_m1_changes(&self, history: &[EditOp]) -> bool {
        let Some(latest) = &self.latest else {
            return false;
        };
        let shown = |wanted: &EditOp| latest.edits.iter().any(|edit| edit.op == *wanted);
        let mut m1_changed = false;
        for op in history {
            match op {
                EditOp::Insert { message, .. } if message.id == head::M1_ID => {
                    m1_changed |= !shown(op);
                }
                _ if !shown(op) => return false,
                _ => {}
            }
        }
        m1_changed
    }

    /// The head as shown, when the summaries a render needs couldn't all be
    /// read. Summaries missing from `mc.db` are read from there again
    /// before the next build ([`Session::reload_changed_summaries`]); a
    /// failed read is simply tried again.
    fn head_as_shown_for(&mut self, unread: UnreadSummaries) -> Vec<EditOp> {
        match unread {
            UnreadSummaries::Failed(error) => {
                self.head_as_shown(&format!("reading summaries: {error}"))
            }
            UnreadSummaries::Missing(missing) => {
                let why = format!("summaries {missing:?} are not in mc.db");
                self.summaries_missing = Some(missing);
                self.head_as_shown(&why)
            }
        }
    }

    pub(super) fn head_as_shown(&mut self, why: &str) -> Vec<EditOp> {
        self.next_baseline = None;
        if self.agent_head_owner_changed() {
            // A read failure must not replay a head rendered for a different
            // owner. Leave the rebuild pending instead.
            return Vec::new();
        }
        tracing::info!(
            session = %self.key.session,
            reason = %why,
            "ck-mc: session: history head kept as shown"
        );
        self.latest
            .as_ref()
            .map(|view| {
                view.edits
                    .iter()
                    .filter(|edit| head::is_head(&edit.op))
                    .map(|edit| edit.op.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The settings the history head's baseline (`m[0]`) is rendered under,
    /// as they are now.
    pub(super) fn head_shape(&self, settings: &Settings) -> head::Shape {
        let placement = self.workspace_head();
        head::Shape {
            memory_enabled: settings.memory_enabled,
            project_docs_disabled: !settings.project_docs_enabled,
            agent_memory_owner: placement.map(|head| head.agent.clone()),
            agent_memory_workspace: placement.map(|head| head.workspace.clone()),
            memory_budget_tokens: settings.memory_budget_tokens,
            history_budget_tokens: (crate::pass::usable_window(&self.conditions) as f64
                * settings.execute_threshold_percentage
                / 100.0
                * settings.history_budget_percentage) as u64,
            history_budget_percentage_bp: Some(
                (settings.history_budget_percentage * 10_000.0).round() as u64,
            ),
            profile_budget_tokens: Some(settings.profile_budget_tokens),
        }
    }

    pub(super) fn agent_head_owner_changed(&self) -> bool {
        self.baseline.as_ref().is_some_and(|baseline| {
            let shape = baseline.shape.as_ref();
            let previous = (
                shape.and_then(|shape| shape.agent_memory_owner.as_deref()),
                shape.and_then(|shape| shape.agent_memory_workspace.as_deref()),
            );
            let placement = self.workspace_head();
            previous
                != (
                    placement.map(|head| head.agent.as_str()),
                    placement.map(|head| head.workspace.as_str()),
                )
        })
    }

    /// Whether the baseline must be rendered again: under different settings
    /// than these, with memory blocks in an older format
    /// ([`head::MEMORY_FORMAT`]), or from before the settings were recorded.
    pub(super) fn head_shape_changed(&self, settings: &Settings) -> bool {
        self.baseline.as_ref().is_some_and(|baseline| {
            let now = self.head_shape(settings);
            baseline.format_fold_due(now.memory_enabled)
                || baseline
                    .shape
                    .as_ref()
                    .is_none_or(|shape| shape.requires_fold(&now))
        })
    }

    /// Log once per session, at INFO, when the history budget's share of the
    /// window cuts the memory and profile budgets the person set
    /// ([`head::bounded_memory_budgets`]).
    fn log_memory_budget_bound(&mut self, settings: &Settings, history_budget_tokens: u64) {
        if self.logged_memory_budget_bound || !settings.memory_enabled {
            return;
        }
        let configured = settings.memory_budget_tokens + settings.profile_budget_tokens;
        let (memory, profile) = head::bounded_memory_budgets(
            settings.memory_budget_tokens,
            settings.profile_budget_tokens,
            history_budget_tokens,
        );
        if memory + profile < configured {
            self.logged_memory_budget_bound = true;
            tracing::info!(
                session = %self.key.session,
                configured_tokens = configured,
                effective_tokens = memory + profile,
                "ck-mc: session: the memory budget is limited to the history budget's share of the window"
            );
        }
    }
}

pub(super) fn history_local_budget(tokens: u64, model: &str) -> u64 {
    crate::summary::render::history_local_budget(tokens as f64, Some(model)) as u64
}
