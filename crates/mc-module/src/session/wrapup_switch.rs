//! `wrapup.start` of the `mc-harness-switch/v1` service, on the chat's own
//! session: the same acceptance as the person's "Summarize history" command
//! with keep 0, without its preview round trip and without its command
//! answer (that record belongs to the person's request id).

use super::*;
use crate::app_read::summarizer::Ending;

/// Why a wrap-up cannot start now, in the code's own terms. The service maps
/// every variant to a wire word in one table
/// ([`crate::harness_switch::wrapup_refusal`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchWrapupRefusal {
    /// The chat never had a compacting Setup: it only ever used tools.
    NotCompacting,
    /// The runner refused this module as its summarizer; that lifts only at
    /// the chat's next Setup.
    Suspended,
    /// The transcript could not be read up to date (the read failed).
    IndexNotReady,
    /// The view the runner applies is not known since a restart: reading it
    /// back failed (the runner refused or was unreachable); a later call
    /// reads again.
    ViewUnknown,
    /// Reading the applied view back is waiting after a failed read; a later
    /// call tries again.
    ViewPending,
    /// The runner's transcript no longer holds the summarized history; only
    /// the chat's next Setup or a read that finds it whole releases that.
    TranscriptBehind,
    /// The summaries have not reached a moved chat's floor yet; the
    /// summarizer's own next run passes it.
    ShortOfMoveFloor,
    /// The summaries have not reached the history the runner serves without
    /// part numbers yet; the summarizer's own next run passes it.
    ShortOfNumbersFloor,
    /// The chat's preset has no summarizer.
    SummarizerDisabled,
    /// The history cannot be cut at its end.
    NoSafeBoundary,
    /// There is no folder to scope a summarizer child to.
    MissingProjectFolder,
    /// The target could not be saved; nothing was accepted.
    SaveFailed,
}

impl SwitchWrapupRefusal {
    /// Every variant, for the test that each has a wire word.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 12] = [
        Self::NotCompacting,
        Self::Suspended,
        Self::IndexNotReady,
        Self::ViewUnknown,
        Self::ViewPending,
        Self::TranscriptBehind,
        Self::ShortOfMoveFloor,
        Self::ShortOfNumbersFloor,
        Self::SummarizerDisabled,
        Self::NoSafeBoundary,
        Self::MissingProjectFolder,
        Self::SaveFailed,
    ];
}

/// What `wrapup.start` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SwitchWrapup {
    /// A wrap-up up to the newest message is the chat's target: accepted now
    /// (`fresh`), or already saved with that very target.
    Scheduled { total_messages: u64, fresh: bool },
    /// Everything is summarized; the last summary ends at this message. The
    /// caller asks nothing more after this answer, so the worker first hands
    /// over the view that shows the summaries, if one is due.
    NothingToDo { through_message_id: Option<String> },
}

impl Session {
    /// Start, or find already started, a wrap-up of everything up to the
    /// chat's newest message. A saved target that is exactly the one this
    /// would set is kept with its retry budget and timer; any other saved
    /// target (a person's wrap-up that keeps messages, or one that ends at an
    /// older message) is replaced, as a second command replaces the first.
    pub(crate) fn switch_wrapup_start(
        &mut self,
        settings: &Settings,
    ) -> Result<SwitchWrapup, SwitchWrapupRefusal> {
        if let Some(why) = self.switch_unmanaged() {
            return Err(why);
        }
        let preview = self.wrapup_preview(settings, 0);
        match preview.reason.as_deref() {
            None => {}
            Some("summarizer_disabled") => return Err(SwitchWrapupRefusal::SummarizerDisabled),
            Some("no_safe_boundary") => return Err(SwitchWrapupRefusal::NoSafeBoundary),
            // With keep 0 "within keep" means the same as nothing raw.
            Some(_) => {
                return Ok(SwitchWrapup::NothingToDo {
                    through_message_id: self.last_summary_end(),
                })
            }
        }
        if self.workdir.is_none() {
            return Err(SwitchWrapupRefusal::MissingProjectFolder);
        }
        let until = self.wrapup_boundary(settings, 0);
        // A person starts a switch, perhaps after raising the limit that
        // stopped the one before.
        self.end_spend_limit_wait();
        let same = self
            .index
            .entries()
            .iter()
            .rev()
            .find(|entry| entry.ordinal < until)
            .is_some_and(|last| {
                self.wrapup_target
                    .as_ref()
                    .is_some_and(|target| target.same_end(until, &last.mid))
            });
        if same {
            if let Some(wrapup) = self
                .summarizer_status
                .as_ref()
                .and_then(|status| status.wrapup.as_ref())
            {
                let total_messages = wrapup.total_messages;
                self.claim_wrapup_for_switch()?;
                return Ok(SwitchWrapup::Scheduled {
                    total_messages,
                    fresh: false,
                });
            }
        }
        let total_messages = self
            .accept_wrapup(settings, 0, true, None)
            .map_err(|error| self.target_not_saved(&error.code))?;
        Ok(SwitchWrapup::Scheduled {
            total_messages,
            fresh: true,
        })
    }

    /// Make the chat's wrap-up the harness switch's: a person's that ends at
    /// the same message goes on under the switch's rule, which hands its view
    /// over. Saved before `wrapup.start` answers.
    fn claim_wrapup_for_switch(&mut self) -> Result<(), SwitchWrapupRefusal> {
        let Some(target) = self.wrapup_target.as_mut().filter(|target| !target.switch) else {
            return Ok(());
        };
        target.switch = true;
        let history = self.wrapup_history.take();
        if self.save().is_err() {
            if let Some(target) = &mut self.wrapup_target {
                target.switch = false;
            }
            self.wrapup_history = history;
            return Err(self.target_not_saved("unavailable"));
        }
        Ok(())
    }

    fn target_not_saved(&self, code: &str) -> SwitchWrapupRefusal {
        // Answered `not_ready` with `retry: true`; a store that keeps
        // failing shows here and in `ck doctor`'s log read. Ids and the
        // error's code only, never the store's text.
        tracing::error!(
            runner = %self.key.runner,
            harness = %self.key.harness,
            session = %self.key.session,
            error = %code,
            "ck-mc: harness switch: wrapup.start could not save the wrap-up target"
        );
        SwitchWrapupRefusal::SaveFailed
    }

    /// Whether the summaries reach the target of a harness switch's wrap-up
    /// and only the handover of their view is left before it ends.
    pub(crate) fn switch_view_pending(&self) -> bool {
        self.wrapup_target.as_ref().is_some_and(|target| {
            target.switch && self.summarized_through().map_or(1, |n| n + 1) >= target.until
        })
    }

    /// The scope the chat's last Setup named, for a read made on behalf of a
    /// chat restored from its saved state.
    pub(crate) fn saved_route(&self) -> Route {
        Route {
            session: self.key.clone(),
            project: self.project.clone(),
            workdir: self.workdir.clone(),
            paying_agent: None,
            chat_scope: self
                .chat_scope
                .as_ref()
                .filter(|scope| scope.personal)
                .cloned()
                .map(Arc::new),
            agent_id: self.agent_id.clone(),
        }
    }

    pub(crate) fn features(&self) -> Features {
        self.features
    }

    /// Whether the memory context may lack what only a Setup reads: none is
    /// loaded, or the chat belongs to an agent and no project and doesn't
    /// know the agent's own memories. No saved state records those, and the
    /// chat's Setup may have failed to read them.
    pub(crate) fn lacks_setup_memory_context(&self) -> bool {
        !self.has_memory_context()
            || (self.project.is_none()
                && self.agent_id.is_some()
                && self.workspace_head().is_none())
    }

    /// Whether the runner may hold no view that shows all summaries: the
    /// newest view does not show them, or the runner never said it holds
    /// that view (its answer was lost, or ck-mc restarted since).
    pub(crate) fn switch_view_due(&self) -> bool {
        self.view_unanswered() || self.summaries_await_view()
    }

    fn view_unanswered(&self) -> bool {
        self.unconfirmed
            .last()
            .is_some_and(|pending| !pending.accepted)
    }

    /// Give the runner the view that shows the chat's summaries, for a
    /// harness switch, and end the wrap-up that waited for it. Without this
    /// they would wait for the next request that rewrites the prompt anyway,
    /// and a chat being closed for a switch sends none: the runner could seal
    /// its history only up to the old view's cut. The switch writes the whole
    /// prompt anew in any case, so this view is a full rebuild, as after a
    /// changed prefix: a first or new baseline, the cut at the end of the
    /// summaries, queued drops and routine clean-up.
    ///
    /// The runner's answer decides nothing here. An accepted view is applied
    /// at the switch's freeze, a refused one is rolled back and the switch
    /// goes on with the old cut, and one without an answer within the runner
    /// call's timeout stays handed over, as for every other view. A chat whose
    /// transcript or applied view can't be read now is tried again on the
    /// wrap-up's retry timer; once that gives up, the wrap-up ends without a
    /// view.
    /// Returns whether a new view checkpoint was saved, even if the runner
    /// then refused the view.
    pub(crate) async fn hand_over_switch_view<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) -> bool {
        use SwitchWrapupRefusal as Why;
        self.switch_bring_up(client).await;
        if self.view_unanswered() && self.switch_unmanaged().is_none() {
            self.offer_unconfirmed_again(client, StatedView::Older)
                .await;
            // A refusal of a view that cut puts the old cut back, and the
            // messages after it are read again.
            self.switch_bring_up(client).await;
        }
        let now = crate::summary::account_wait::now_ms();
        let mut saved_view = false;
        match self.switch_unmanaged() {
            None => {
                if self.summaries_await_view() {
                    saved_view = self.publish_switch_view(client, settings).await;
                }
                // The chat began to move while the view was built: whoever
                // moves it owns it now, and the wrap-up stays as saved.
                if self.build_move_hold.take().is_some() {
                    return saved_view;
                }
            }
            Some(Why::IndexNotReady | Why::ViewUnknown | Why::ViewPending)
                if self.switch_view_pending()
                    && self
                        .wrapup_retry
                        .as_ref()
                        .is_some_and(|retry| retry.has_tries(now)) =>
            {
                self.wrapup_timer_ready = true;
                return false;
            }
            Some(why) => tracing::warn!(
                session = %self.key.session,
                reason = ?why,
                "ck-mc: harness switch: no view shows the wrap-up's summaries; the switch goes on with the old cut"
            ),
        }
        if self.switch_view_pending() {
            if let Some(target) = &self.wrapup_target {
                let ending = Ending::Finished {
                    through_message_id: target.last_mid.clone(),
                };
                self.end_wrapup(ending, now);
            }
        }
        saved_view
    }

    pub(super) async fn publish_switch_view<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
    ) -> bool {
        self.read_texts_for_build(client).await;
        let (fold_due, latched) = (self.fold_due, self.emergency_latched);
        self.fold_due = true;
        // A `ctx_keep` waiting for the next rebuild lands in this one.
        let kept = self.ready_keep(false).cloned();
        let (view, _) = self.build(settings, None, true, kept.as_ref());
        let (delivered, saved, _) = match view {
            Some(view) => self.publish_recorded(client, view).await,
            None => (false, None, None),
        };
        if !delivered {
            // Only the switch asked for this rebuild. Left due, the fold
            // would rewrite the cached prompt on a later pass that would
            // otherwise only add to it.
            self.fold_due &= fold_due;
            self.emergency_latched = latched;
        }
        saved.is_some()
    }

    /// The reason the runner gave when it refused this module as the chat's
    /// summarizer, while the session stays suspended for it.
    pub(crate) fn suspended_reason(&self) -> Option<String> {
        self.suspended
            .then(|| self.suspended_reason.clone())
            .flatten()
    }

    /// Why commands can't act on the session now, one variant per condition
    /// of [`Session::command_unmanaged`], in the same order.
    pub(super) fn switch_unmanaged(&self) -> Option<SwitchWrapupRefusal> {
        Some(if !self.compacting() || !self.management.managed() {
            SwitchWrapupRefusal::NotCompacting
        } else if self.suspended {
            SwitchWrapupRefusal::Suspended
        } else if !self.index_ready {
            SwitchWrapupRefusal::IndexNotReady
        } else if self.latest_unknown {
            if self.adoption_retry.is_some() || self.waiting_for_adoption() {
                SwitchWrapupRefusal::ViewPending
            } else {
                SwitchWrapupRefusal::ViewUnknown
            }
        } else if self.transcript_behind.is_some() {
            SwitchWrapupRefusal::TranscriptBehind
        } else if self.short_of_move_floor() {
            SwitchWrapupRefusal::ShortOfMoveFloor
        } else if self.short_of_numbers_floor() {
            SwitchWrapupRefusal::ShortOfNumbersFloor
        } else {
            return None;
        })
    }

    /// Bring a chat restored from its saved state (or one whose transcript
    /// read failed) up to date before `wrapup.start` decides: read the
    /// transcript again and adopt the view the runner applies when ck-mc
    /// does not know it. Reads only; it publishes nothing and starts no run.
    pub(crate) async fn switch_bring_up<C: RunnerClient>(&mut self, client: &C) {
        if !self.compacting() || self.suspended || (self.index_ready && !self.latest_unknown) {
            return;
        }
        // An adoption waiting after a failed read keeps its backoff: this
        // call reads nothing and leaves the wait as it is.
        if self.waiting_for_adoption() {
            return;
        }
        self.read_again_and_adopt(client, |session| session.latest_unknown)
            .await;
    }
}

/// What a session worker answers the harness switch's `wrapup.start`.
#[derive(Debug)]
pub(crate) enum SwitchWrapupAnswer {
    Done(SwitchWrapup),
    /// Why it cannot start, and the runner's reason when the runner refused
    /// this module as the chat's summarizer.
    Refused(SwitchWrapupRefusal, Option<String>),
    /// No worker held the chat and the store has no saved state of it.
    Unknown,
    /// The move gate holds the chat: its own refusal.
    Gated(cortexkit_role_compaction::wire::Refusal),
    /// The chat's summaries could not be read again after a resume; the
    /// next job tries the read again.
    SummariesUnread,
}
