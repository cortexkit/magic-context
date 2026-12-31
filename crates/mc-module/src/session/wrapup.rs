//! The person's wrap-up command, its anchored target, and when its saved
//! summaries become eligible for the request's history head.

use super::user_commands::{number, outcome_unknown, wall_now, MAX_ANSWERS};
use super::*;
use crate::app_read::summarizer::{Ending, Projection, Wrapup};
use crate::summary::account_wait::{Party, SpendHold};
use crate::summary::no_model::NoModel;
use cortexkit_role_user_commands::{
    ErrorBody, Fact, FactValue, ModuleRunRequest, Preview, RunReply,
};
use sha2::{Digest, Sha256};

/// What a `wrapup` run does, as its preview says it.
const EFFECT: &str = "Older messages become summaries over one or more model runs; they leave the prompt at the next rebuild or with flush.";
const PERSONAL_EFFECT: &str = "Older messages become summaries over one or more model runs; they replace messages in the prompt once, when it's done.";

pub(super) fn effect(personal: bool) -> &'static str {
    if personal {
        PERSONAL_EFFECT
    } else {
        EFFECT
    }
}

/// A person's wrap-up can commit rows while the chat still serves its old
/// history. The sequence bounds survive a process restart and distinguish
/// earlier releases from summaries of a later run of the same wrap-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct History {
    released_through: i64,
    flush_through: i64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pending_flush: bool,
}

impl History {
    fn new(through: i64) -> Self {
        Self {
            released_through: through,
            flush_through: through,
            pending_flush: false,
        }
    }
}

/// The exclusive boundary is anchored to a message id so a revert cannot
/// silently redirect a pending wrapup to different history at the same ordinal.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    pub until: u64,
    pub last_mid: String,
    /// A harness switch asked for this wrap-up. The switch closes the chat as
    /// soon as the wrap-up is finished, so no later request would bring the
    /// summaries into the prompt: once they reach the target, the view that
    /// shows them goes to the runner, and only then does the wrap-up end.
    /// Saved with the target, so a restart in between doesn't lose it, and
    /// left out while unset, so a person's target keeps its JSON. An older
    /// build ignores the member and ends the wrap-up without a view.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub switch: bool,
    /// The host has already compacted this prefix. Its own summary stands
    /// until a view catches up or the host withdraws the boundary.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub host: bool,
}

impl Target {
    /// Whether both end at the same message, whoever asked for them.
    pub(super) fn same_end(&self, until: u64, last_mid: &str) -> bool {
        self.until == until && self.last_mid == last_mid
    }
}

impl Session {
    pub(super) fn person_wrapup(&self) -> bool {
        self.wrapup_target
            .as_ref()
            .is_some_and(|target| !target.switch && !target.host)
    }

    fn newest_summary_sequence(&self) -> i64 {
        self.summaries.last().map_or(-1, |row| row.sequence)
    }

    /// The view records the newest summary read into its frozen history and
    /// which summaries its delta shows. A cut can also cover rows that
    /// rendered no text.
    fn served_summary_sequence(&self) -> i64 {
        let head = self.baseline.as_ref().map_or(-1, |base| {
            base.summary_items
                .iter()
                .filter_map(|item| item.compartment_id.parse::<i64>().ok())
                .max()
                .unwrap_or(-1)
                .max(base.through_sequence)
        });
        let cut = self.cut.map_or(-1, |cut| {
            let end = self
                .summaries
                .partition_point(|row| row.end_message as u64 <= cut);
            self.summaries[..end].last().map_or(-1, |row| row.sequence)
        });
        head.max(cut)
    }

    pub(super) fn wrapup_visible_summaries(&self) -> usize {
        let Some(history) = self.wrapup_history.filter(|_| self.person_wrapup()) else {
            return self.summaries.len();
        };
        if self.newest_summary_sequence() <= history.released_through {
            return self.summaries.len();
        }
        let through = history.released_through.max(self.served_summary_sequence());
        self.summaries
            .partition_point(|row| row.sequence <= through)
    }

    pub(super) fn wrapup_history_ahead_of_store(&self) -> bool {
        self.wrapup_history.is_some_and(|history| {
            self.newest_summary_sequence() < history.released_through.max(history.flush_through)
        })
    }

    fn release_wrapup_history(&mut self, flush: bool) {
        if self.wrapup_history.is_none() || !self.person_wrapup() {
            return;
        }
        let newest = self.newest_summary_sequence();
        let should_flush = flush && self.personal() && newest > self.served_summary_sequence();
        let history = self
            .wrapup_history
            .as_mut()
            .expect("a person's wrap-up history");
        history.released_through = newest;
        if should_flush && newest > history.flush_through {
            history.flush_through = newest;
            history.pending_flush = true;
        }
    }

    /// An undo or a removed summary already changes the history. Release
    /// what survived and do not schedule a second rewrite for that prefix.
    pub(super) fn release_changed_wrapup_history(&mut self) {
        if self.wrapup_history.is_some() {
            self.head_stale |= self.wrapup_visible_summaries() < self.summaries.len();
            self.wrapup_history = Some(History::new(self.newest_summary_sequence()));
        }
    }

    pub(crate) fn wrapup_waiting_history(&mut self, now: i64) {
        if self.wrapup_history.is_none() || !self.person_wrapup() {
            return;
        }
        let retry = self.wrapup_retry.as_ref();
        if retry.is_some_and(wrapup_retry::Retry::stopped) {
            self.release_wrapup_history(true);
        } else if !self.summarizing {
            let waiting = self
                .summarizer_wait()
                .is_some_and(|(party, until)| party == Party::Person || now < until)
                || self.own_app_wait_is_lasting()
                || self.payer_pauses_wrapup(now)
                || !self.summary_way().available();
            if waiting || retry.is_some_and(|retry| retry.releases_history(now)) {
                self.release_wrapup_history(true);
            }
        }
    }

    pub(super) fn wrapup_flush_pending(&self) -> bool {
        self.personal()
            && !self
                .wrapup_target
                .as_ref()
                .is_some_and(|target| target.switch || target.host)
            && self
                .wrapup_history
                .is_some_and(|history| history.pending_flush)
    }

    pub(super) fn release_paused_wrapup_for_pressure(&mut self, settings: &Settings) {
        if self.personal()
            && !self.summarizing
            && self
                .wrapup_retry
                .as_ref()
                .and_then(wrapup_retry::Retry::next)
                .is_some()
            && (self.refused_request_over() || pass::in_force_band(&self.pressure(), settings))
        {
            self.release_wrapup_history(true);
        }
    }

    pub(super) fn take_wrapup_flush(&mut self) -> bool {
        if !self.wrapup_flush_pending() || self.summarizing || !self.command_managed() {
            return false;
        }
        let served = self.served_summary_sequence();
        let planned = self
            .wrapup_history
            .as_mut()
            .expect("the pending wrap-up flush");
        planned.pending_flush = false;
        served < planned.flush_through
    }

    /// The first message a wrapup leaves raw, keeping the newest `keep` raw
    /// messages. When the first kept message sits inside a turn, the cut moves
    /// back to that turn's user prompt so the turn isn't split between summary
    /// and raw text, unless the turn's earlier part is larger than a summary
    /// trigger's budget (bounded to 2,000..48,000 tokens); then it cuts at the
    /// message itself.
    pub(super) fn wrapup_boundary(&self, settings: &Settings, keep: u64) -> u64 {
        let from = self.summarized_through().map_or(1, |n| n + 1);
        let entries = self.index.entries();
        let raw: Vec<_> = entries.iter().filter(|e| e.ordinal >= from).collect();
        if keep >= raw.len() as u64 {
            return from;
        }
        if keep == 0 {
            return raw.last().map_or(from, |e| e.ordinal + 1);
        }
        let candidate = raw[raw.len() - keep as usize].ordinal;
        let budget = trigger::trigger_budget(
            pass::usable_window(&self.conditions),
            settings.execute_threshold_percentage,
        )
        .clamp(2_000, 48_000);
        let prompt = raw
            .iter()
            .rev()
            .find(|e| e.ordinal <= candidate && trigger::is_meaningful_user(e));
        match prompt {
            Some(prompt)
                if raw
                    .iter()
                    .filter(|e| e.ordinal >= prompt.ordinal && e.ordinal < candidate)
                    .map(|e| entry_tokens(e))
                    .sum::<u64>()
                    <= budget =>
            {
                prompt.ordinal
            }
            _ => candidate,
        }
    }

    pub(crate) fn wrapup_preview(&self, settings: &Settings, keep: u64) -> Preview {
        if !self.command_managed() {
            return self.command_unavailable();
        }
        let from = self.summarized_through().map_or(1, |n| n + 1);
        let until = self.wrapup_boundary(settings, keep);
        let entries = self.index.entries();
        let head: Vec<_> = entries
            .iter()
            .filter(|e| e.ordinal >= from && e.ordinal < until)
            .collect();
        let raw = entries.iter().filter(|e| e.ordinal >= from).count();
        let reason = if !self.summary_way().available() || !self.features.summarizer {
            Some("summarizer_disabled")
        } else if raw == 0 {
            Some("nothing_to_summarize")
        } else if keep >= raw as u64 {
            Some("within_keep")
        } else if head.is_empty() {
            Some("no_safe_boundary")
        } else {
            None
        };
        let now = crate::summary::account_wait::now_ms();
        let wait = self.summarizer_wait();
        let waiting = self.placement_hold_until(now).is_some()
            || wait.is_some_and(|(party, until)| party == Party::Person || now < until);
        let backoff = wrapup_retry::paused(
            self.drain.in_failure_backoff(self.clock()),
            self.wrapup_retry.as_ref(),
            now,
        );
        let running = self.summarizing || self.has_pending_publication();
        // Confirm the person's keep policy, not a moving transcript snapshot.
        // The run resolves its boundary and reports current counts when accepted.
        let stamp = serde_json::json!({
            "keep": keep, "from": from,
            "summaries": self.summaries.revision(), "reason": reason,
            "running": running, "target": self.wrapup_target,
            "wait": waiting, "backoff": backoff,
        });
        let version = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&stamp).expect("wrapup stamp"))
        );
        let mut preview = Preview::new(version, reason.is_none());
        preview.reason = reason.map(str::to_owned);
        if reason.is_none() {
            preview.effect = Some(effect(self.personal()).into());
            let state = if running {
                "building"
            } else if waiting || backoff {
                "paused"
            } else {
                "ready"
            };
            preview.facts = Some(vec![
                number(
                    "To summarize",
                    head.len() as u64,
                    "count",
                    Some(crate::user_commands::Noun::Message),
                    false,
                ),
                number(
                    "Raw history",
                    head.iter().map(|e| entry_tokens(e)).sum(),
                    "tokens",
                    None,
                    true,
                ),
                number(
                    "Stay raw",
                    raw as u64 - head.len() as u64,
                    "count",
                    Some(crate::user_commands::Noun::Message),
                    false,
                ),
                Fact::new("Summarizer", FactValue::state(state)),
            ]);
            // A person's request asks at once whether a spending limit still
            // holds, so it has nothing to wait for.
            if let Some((Party::Account, until)) = wait.filter(|_| {
                self.spend_limit_hold().is_none() && self.placement_hold_until(now).is_none()
            }) {
                preview
                    .facts
                    .as_mut()
                    .expect("available facts")
                    .push(number(
                        "Waits for",
                        until.saturating_sub(now).max(0) as u64,
                        "duration",
                        None,
                        false,
                    ));
            }
        }
        preview
    }

    pub(super) fn wrapup_command_run(
        &mut self,
        settings: &Settings,
        request: &ModuleRunRequest,
        digest: String,
    ) -> Result<RunReply, ErrorBody> {
        let keep = crate::user_commands::messages_to_keep(&request.args)?;
        let preview = self.wrapup_preview(settings, keep);
        if preview.version != request.preview_version {
            return Ok(RunReply::new("preview_stale"));
        }
        if let Some(reason) = preview.reason {
            return Ok(RunReply::new(reason));
        }
        if self.command_answers.len() >= MAX_ANSWERS {
            return Err(ErrorBody::new(
                "command_capacity",
                "Command answer storage is full for this session.",
            ));
        }
        let mut reply = RunReply::new("scheduled");
        reply.facts = preview.facts;
        let answer = crate::store::CommandAnswer {
            request_id: request.request_id.clone(),
            request_digest: digest,
            answer: reply.clone(),
            stored_at: wall_now(),
            principal: cortexkit_role_user_commands::ADMITTED_CALLER.into(),
            caller: request.caller.clone(),
        };
        self.accept_wrapup(settings, keep, false, Some(answer))?;
        self.end_spend_limit_wait();
        Ok(reply)
    }

    /// The person asks for summaries now and may just have raised the limit,
    /// so the next run doesn't wait for the hourly try.
    pub(super) fn end_spend_limit_wait(&mut self) {
        self.wrapup_ask_spend_limit = true;
        if let Some(waiting) = self
            .account_wait
            .as_mut()
            .filter(|waiting| waiting.refusal.spend_limit().is_some())
        {
            waiting.refusal.until_ms = crate::summary::account_wait::now_ms();
        }
    }

    /// The person starting a summary by hand is the next run with a new
    /// spending approval: it need not wait out the ten-minute hold. Ends that
    /// hold so the wrap-up's first run starts at once and checks the current cost.
    fn end_placement_hold_wait(&mut self) {
        self.drain.placement_hold_until_ms = None;
        if self
            .account_wait
            .as_ref()
            .is_some_and(|waiting| waiting.refusal.is_placement_changed())
        {
            self.account_wait = None;
        }
    }

    /// Accept a wrap-up that keeps the newest `keep` messages: the person's
    /// command and the harness switch's `wrapup.start` both come here. Sets
    /// the target and its retry budget, the `summarizer` status, records
    /// `answer` with the person's command, and saves all of it before the
    /// worker can start a run. Answers how many messages the wrap-up covers
    /// (`total_messages` of the status). `switch` marks the target as the
    /// harness switch's; a target that ends where the switch's current one
    /// does keeps the mark, whoever asks again.
    pub(super) fn accept_wrapup(
        &mut self,
        settings: &Settings,
        keep: u64,
        switch: bool,
        answer: Option<crate::store::CommandAnswer>,
    ) -> Result<u64, ErrorBody> {
        let before = self.command_snapshot();
        let until = self.wrapup_boundary(settings, keep);
        let Some(last) = self
            .index
            .entries()
            .iter()
            .rev()
            .find(|e| e.ordinal < until)
        else {
            return Err(outcome_unknown());
        };
        let switch = switch
            || self
                .wrapup_target
                .as_ref()
                .is_some_and(|target| target.switch && target.same_end(until, &last.mid));
        if !switch && (self.wrapup_history.is_none() || !self.person_wrapup()) {
            self.wrapup_history = Some(History::new(self.newest_summary_sequence()));
        } else if switch {
            self.wrapup_history = None;
        }
        self.wrapup_target = Some(Target {
            until,
            last_mid: last.mid.clone(),
            switch,
            host: false,
        });
        let started_ms = crate::summary::account_wait::now_ms();
        self.wrapup_retry = Some(wrapup_retry::Retry::new(started_ms));
        let from = self.summarized_through().map_or(1, |n| n + 1);
        let entries = self.index.entries();
        let first = entries.partition_point(|entry| entry.ordinal < from);
        let end = entries.partition_point(|entry| entry.ordinal < until);
        let total = (end - first) as u64;
        self.summarizer_status.get_or_insert_default().wrapup =
            Some(Wrapup::new(started_ms, entries[first].ordinal, total));
        // A run already under way did not start for this new target.
        self.wrapup_attempt = false;
        if let Some(follow) = &mut self.following_restart {
            follow.wrapup = false;
        }
        let raw = &entries[first..];
        self.refresh_summarizer_status(Some((
            raw.len() as u64,
            raw.iter().map(entry_tokens).sum(),
        )));
        self.no_progress = None;
        if let Some(answer) = answer {
            // Clear the hold before saving the command answer so a restart
            // cannot defer a manual run that was already accepted.
            self.end_placement_hold_wait();
            Arc::make_mut(&mut self.command_answers).push(answer);
        }
        // Save the target and answer before the worker can start any child.
        if self.save().is_err() {
            self.install_command_snapshot(before);
            return Err(outcome_unknown());
        }
        self.wrapup_timer_ready = true;
        Ok(total)
    }

    fn wrapup_can_resume(&self) -> bool {
        self.wrapup_target.is_some()
            && !self.wrapup_retry.as_ref().is_some_and(|retry| {
                retry.stopped()
                    // The running session's account wait can end before the
                    // saved retry deadline. Only use the saved wait when the
                    // live account state is absent after restoring a chat.
                    || (self.account_wait.is_none()
                        && retry.waiting().is_some_and(|(party, until)| {
                            party == Party::Person || crate::summary::account_wait::now_ms() < until
                        }))
            })
    }

    /// Recover the transcript and applied view before resuming an existing
    /// wrap-up, without replacing its target or its retry schedule.
    pub(crate) async fn bring_up_pending_wrapup<C: RunnerClient>(&mut self, client: &C) -> bool {
        if !self.wrapup_can_resume() {
            return false;
        }
        self.switch_bring_up(client).await;
        if self.command_managed() {
            self.wrapup_timer_ready = true;
            true
        } else {
            false
        }
    }

    pub(crate) fn pending_wrapup_summary(&mut self, settings: &Settings) -> Option<run::Request> {
        if !self.command_managed() || !self.wrapup_can_resume() {
            return None;
        }
        self.summary_due(settings)
    }

    pub(super) fn wrapup_summary_due(&mut self, settings: &Settings) -> Option<run::Request> {
        self.wrapup_summary_due_at(settings, None)
    }

    pub(super) fn wrapup_summary_due_at(
        &mut self,
        settings: &Settings,
        retry_at: Option<i64>,
    ) -> Option<run::Request> {
        self.summary_way().available().then_some(())?;
        if self.summarizing || self.has_pending_publication() || !self.features.summarizer {
            return None;
        }
        if self.wrapup_handover_pending() {
            return None;
        }
        let target = self.wrapup_target.as_ref()?;
        let from = self.summarized_through().map_or(1, |n| n + 1);
        if from >= target.until
            || self
                .index
                .at(target.until.saturating_sub(1))
                .is_none_or(|entry| entry.mid != target.last_mid)
        {
            let ending = if from >= target.until {
                Ending::Finished {
                    through_message_id: target.last_mid.clone(),
                }
            } else {
                Ending::HistoryChanged
            };
            self.end_wrapup(ending, crate::summary::account_wait::now_ms());
            return None;
        }
        let target_until = target.until;
        if retry_at.is_none() && self.waits_for_new_history(false) {
            return None;
        }
        let usage = pass::usage(&self.pressure()).unwrap_or(0.0) * 100.0;
        let now = retry_at.unwrap_or_else(crate::summary::account_wait::now_ms);
        let admitted = self.account_wait_admits_for(usage, now, true)?;
        let window = pass::usable_window(&self.conditions);
        let cap = trigger::per_run_cap(window, settings.execute_threshold_percentage, usage);
        let until = trigger::cap_run(
            self.index.entries(),
            entry_removed_tokens,
            from,
            target_until,
            cap,
        );
        let requested = self
            .index
            .entries()
            .iter()
            .filter(|e| e.ordinal >= from && e.ordinal < until)
            .map(entry_removed_tokens)
            .sum();
        let quota = crate::summary::drain::Usage {
            now: self.clock(),
            percentage: usage,
            threshold: settings.execute_threshold_percentage,
            force: pass::in_force_band(&self.pressure(), settings),
            usable: window,
            per_run_cap: cap,
        };
        self.reservation = Some(if retry_at.is_some() {
            self.drain.reserve_wrapup_retry(&quota, requested)
        } else {
            self.drain.reserve_wrapup(&quota, requested)?
        });
        self.note_account_run(admitted, usage);
        self.run_start = Some(RunStart {
            lift: None,
            emergency: usage >= 95.0,
            through: self.summarized_through(),
        });
        let mut request = self.begin_summary(settings, from, until, false, until == target_until);
        self.wrapup_attempt = true;
        if let Some(retry) = &mut self.wrapup_retry {
            retry.started(retry_at.is_none());
        }
        request.trigger = Some("wrapup");
        request.ask_spend_limit_now = std::mem::take(&mut self.wrapup_ask_spend_limit);
        Some(request)
    }

    pub(super) fn end_wrapup(&mut self, ending: Ending, now: i64) {
        self.release_wrapup_history(true);
        self.wrapup_target = None;
        self.wrapup_ask_spend_limit = false;
        self.wrapup_retry = None;
        self.wrapup_attempt = false;
        if let Some(wrapup) = self
            .summarizer_status
            .as_mut()
            .and_then(|status| status.wrapup.as_mut())
        {
            if matches!(ending, Ending::Finished { .. }) {
                wrapup.done_messages = wrapup.total_messages;
            }
            wrapup.end(ending, now);
        }
    }

    /// Nothing between the newest summary and the wrap-up's end has a line to
    /// summarize, as a run up to `until` found. Asking again can't change
    /// that, so the wrap-up ends at that summary, and those messages stay as
    /// they are. `false` when the wrap-up reaches past `until`, or the chat
    /// has no summary to end at.
    pub(super) fn end_wrapup_at_summaries(&mut self, until: u64, now: i64) -> bool {
        let Some(newest) = self.summaries.last() else {
            return false;
        };
        let (through, last_mid) = (newest.end_message as u64, newest.end_message_id.clone());
        let Some(target) = self
            .wrapup_target
            .as_mut()
            .filter(|target| target.until == until && !target.host)
        else {
            return false;
        };
        target.until = through + 1;
        target.last_mid = last_mid;
        if let Some(retry) = &mut self.wrapup_retry {
            retry.published(now);
        }
        tracing::info!(
            session = %self.key.session,
            through_ordinal = through,
            "ck-mc: a wrap-up ends at the newest summary; the messages after it hold nothing to summarize"
        );
        self.advance_wrapup(false, now);
        true
    }

    pub(super) fn advance_wrapup(&mut self, published: bool, now: i64) {
        // Consume attribution only after storage succeeds, including when a
        // child was reattached rather than started by this process.
        let for_current_wrapup = published && std::mem::take(&mut self.wrapup_attempt);
        let Some(target) = &self.wrapup_target else {
            return;
        };
        if for_current_wrapup {
            // The failure hold ends when the drain clock advances, and that
            // clock follows new messages. A timer run can publish without a
            // new message, so clear the hold here: the wrap-up succeeded.
            self.drain.clear_live_failure(self.clock());
        }
        if published {
            if let Some(retry) = &mut self.wrapup_retry {
                retry.published(now);
            }
        }
        let from = self.summarized_through().map_or(1, |n| n + 1);
        if let Some(wrapup) = self
            .summarizer_status
            .as_mut()
            .and_then(|status| status.wrapup.as_mut())
        {
            wrapup.done_messages = wrapup
                .done_messages
                .max(from.saturating_sub(wrapup.from).min(wrapup.total_messages));
            if for_current_wrapup {
                wrapup.runs_done = wrapup.runs_done.saturating_add(1);
            }
        }
        // A harness switch's wrap-up ends only once its view was handed over
        // ([`Session::hand_over_switch_view`]).
        if from >= target.until && !target.switch && !target.host {
            let ending = Ending::Finished {
                through_message_id: target.last_mid.clone(),
            };
            self.end_wrapup(ending, now);
        }
    }

    pub(crate) fn refresh_summarizer_status(&mut self, counts: Option<(u64, u64)>) {
        let paused = self.drain.in_failure_backoff(self.clock());
        let saved = self.summarizer_status.get_or_insert_default();
        if let Some((messages, tokens)) = counts {
            saved.unsummarized_messages = Some(messages);
            saved.unsummarized_tokens = Some(tokens);
        }
        saved.paused = paused;
        saved.legacy_pause = None;
        // A refusal explains a pause or a wait. Once neither is left, or the
        // chat has no summarizer, a later pause must not show the old reason.
        if saved.no_model.is_some()
            && (!self.features.summarizer
                || self
                    .summarizer_projection()
                    .is_idle(crate::summary::account_wait::now_ms()))
        {
            self.set_no_model(None);
        }
    }

    /// Record why the newest summary run had no model, or that it ended for
    /// another reason.
    pub(super) fn set_no_model(&mut self, no_model: Option<&NoModel>) {
        if no_model.is_some() || self.summarizer_status.is_some() {
            self.summarizer_status.get_or_insert_default().no_model = no_model.cloned();
        }
    }

    pub(super) fn restore_wrapup_progress(&mut self, now: i64) {
        let Some(target) = &self.wrapup_target else {
            return;
        };
        let from = self.summarized_through().map_or(1, |n| n + 1);
        // An older writer saved the endpoint but not the original start.
        // Only the work still uncovered when Setup sees it can count here.
        self.summarizer_status
            .get_or_insert_default()
            .wrapup
            .get_or_insert_with(|| Wrapup::new(now, from, target.until.saturating_sub(from)));
        if self.wrapup_history.is_none() && self.person_wrapup() {
            // An older writer did not distinguish held summaries from shown
            // summaries. Preserve what it may already have handed over.
            self.wrapup_history = Some(History::new(self.newest_summary_sequence()));
        }
    }

    pub(crate) fn settle_wrapup_status(&mut self) {
        if self
            .summarizer_status
            .as_ref()
            .and_then(|status| status.wrapup.as_ref())
            .is_none()
        {
            return;
        }
        let now = crate::summary::account_wait::now_ms();
        if self.wrapup_target.is_some() && !self.features.summarizer {
            self.end_wrapup(Ending::SummarizerOff, now);
            return;
        }
        self.advance_wrapup(false, now);
        // Everything it was to summarize is summarized, so a cut past its
        // last message is no change of history.
        if self.wrapup_handover_pending() {
            return;
        }
        if self.index_ready
            && self.wrapup_target.as_ref().is_some_and(|target| {
                self.index
                    .at(target.until.saturating_sub(1))
                    .is_none_or(|entry| entry.mid != target.last_mid)
            })
        {
            self.end_wrapup(Ending::HistoryChanged, now);
        }
    }

    pub(crate) fn record_summarizer_pre_user(&mut self, now: i64) -> bool {
        self.summarizer_status
            .as_mut()
            .and_then(|status| status.wrapup.as_mut())
            .is_some_and(|wrapup| wrapup.pre_user(now))
    }

    pub(crate) fn summarizer_projection(&self) -> Projection {
        let saved = self.summarizer_status.clone().unwrap_or_default();
        let failure_at_ms = (saved.paused && self.drain.in_failure_backoff(self.clock()))
            .then_some(self.drain.failure_at);
        let spend_limit = self.spend_limit_hold();
        // The person has just asked again, and the run that finds out whether
        // the limit still holds has not started. Until it does, the row leaves
        // out the earlier refusal: Alfonso stops a harness switch when it reads
        // one, and would take it for the answer to this request.
        let asked_again = spend_limit.is_some() && self.wrapup_ask_spend_limit;
        let spend_limit = spend_limit.filter(|_| !asked_again);
        let placement_hold = self.placement_hold_until(crate::summary::account_wait::now_ms());
        Projection {
            saved,
            failure_at_ms,
            // A failed refresh doesn't erase the last successful checkpoint,
            // but its counts no longer describe the live transcript.
            hide_counts: !self.index_ready,
            running: self.summarizing || self.has_pending_publication(),
            // Runs may be tried again before the limit starts anew; the apps
            // show how long the limit itself holds.
            wait: if placement_hold.is_some() {
                None
            } else {
                self.summarizer_wait()
                    .filter(|(party, _)| !asked_again || *party != Party::Account)
                    .map(|(party, until)| (party, spend_limit.map_or(until, |hold| hold.ends_ms)))
            },
            spend_limit,
            placement_hold_until_ms: placement_hold,
            retry: self.wrapup_retry.clone(),
            timer_live: self.wrapup_timer_ready,
        }
    }

    /// The spending limit behind [`Self::summarizer_wait`], if that is its
    /// cause.
    pub(super) fn spend_limit_hold(&self) -> Option<SpendHold> {
        if self.following_restart.is_some() {
            return None;
        }
        match &self.account_wait {
            Some(waiting) => waiting.refusal.spend_limit(),
            None => self.wrapup_retry.as_ref()?.spend_limit(),
        }
    }

    pub(super) fn summarizer_wait(&self) -> Option<(Party, i64)> {
        // No wait is shown while a followed run is in flight: the run is the
        // retry of what the chat waited for. A sent run marks the wait it
        // retries when it starts; a followed run changes nothing in the chat
        // until it ends, so its wait is left out here instead.
        if self.following_restart.is_some() {
            return None;
        }
        use crate::summary::payer::Gate;
        match self.payer_gate() {
            Some(Gate::Setup | Gate::Resting) => return Some((Party::Capacity, i64::MAX)),
            Some(Gate::Timed { until_ms }) => return Some((Party::Capacity, until_ms)),
            _ => {}
        }
        if let Some(until) = self.placement_hold_until(crate::summary::account_wait::now_ms()) {
            return Some((Party::Account, until));
        }
        self.account_wait
            .as_ref()
            .and_then(|wait| {
                let party = wait.refusal.party();
                (!wait.retried || party != Party::Person).then_some((party, wait.refusal.until_ms))
            })
            .or_else(|| {
                self.wrapup_retry
                    .as_ref()
                    .and_then(wrapup_retry::Retry::waiting)
            })
    }
}
