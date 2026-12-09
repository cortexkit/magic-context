//! `wrapup.start` of the `mc-harness-switch/v1` service, on the chat's own
//! session: the same acceptance as the person's "Summarize history" command
//! with keep 0, without its preview round trip and without its command
//! answer (that record belongs to the person's request id).

use super::wrapup::Target;
use super::*;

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
    /// Everything is summarized; the last summary ends at this message.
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
        let same = self
            .index
            .entries()
            .iter()
            .rev()
            .find(|entry| entry.ordinal < until)
            .is_some_and(|last| {
                self.wrapup_target
                    == Some(Target {
                        until,
                        last_mid: last.mid.clone(),
                    })
            });
        if same {
            if let Some(wrapup) = self
                .summarizer_status
                .as_ref()
                .and_then(|status| status.wrapup.as_ref())
            {
                return Ok(SwitchWrapup::Scheduled {
                    total_messages: wrapup.total_messages,
                    fresh: false,
                });
            }
        }
        let total_messages = self.accept_wrapup(settings, 0, None).map_err(|error| {
            // Answered `not_ready` with `retry: true`; a store that keeps
            // failing shows here and in `ck doctor`'s log read. Ids and the
            // error's code only, never the store's text.
            tracing::error!(
                runner = %self.key.runner,
                harness = %self.key.harness,
                session = %self.key.session,
                error = %error.code,
                "ck-mc: harness switch: wrapup.start could not save the wrap-up target"
            );
            SwitchWrapupRefusal::SaveFailed
        })?;
        Ok(SwitchWrapup::Scheduled {
            total_messages,
            fresh: true,
        })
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
        Some(if !self.compacting() {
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
