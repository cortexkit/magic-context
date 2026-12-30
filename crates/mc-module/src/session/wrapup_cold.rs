//! A person's "Summarize history" (the `wrapup` command) for a chat that is
//! not in memory: the module holds its saved state, but no worker.
//!
//! The preview stays a local, bounded read: it answers from the chat's
//! saved row and from how many summaries it has (and the newest one's end),
//! without a worker and without asking the runner anything. What only the
//! transcript can tell (how many messages are not summarized yet, and their
//! size) is left out. Its version is a digest of exactly what it read.
//!
//! The run that follows restores the chat, computes the same digest from
//! what it restored, and when the preview's version matches, brings the
//! chat up to date with the reads `wrapup.start` uses (nothing is sent to
//! the runner) and goes on as a run for a chat in memory. Any change in
//! between is `preview_stale`, as for every other preview.

use super::*;
use crate::context_db::NewestCompartment;
use crate::session::wrapup_switch::SwitchWrapupRefusal;
use crate::summary::account_wait::Party;
use cortexkit_role_user_commands::{
    ErrorBody, Fact, FactValue, ModuleRunRequest, Preview, RunReply,
};
use sha2::{Digest, Sha256};

/// The run outcome for a state that ends by itself (a read of the runner
/// failed or is still pending, or the chat has to run once first): nothing
/// was started and nothing is wrong with the chat; the person tries again.
pub(crate) const NOT_READY: &str = "not_ready";

/// Whether a reason commands can't act on a chat ends by itself: the
/// transcript or applied view is not read yet (or failed), the transcript is
/// behind the summaries until the chat runs, or the summaries of a chat
/// moved here have not yet reached the message the move requires them to
/// cover (the summarizer's own next run gets there).
pub(super) fn ends_by_itself(why: SwitchWrapupRefusal) -> bool {
    use SwitchWrapupRefusal as Why;
    match why {
        Why::IndexNotReady
        | Why::ViewUnknown
        | Why::ViewPending
        | Why::TranscriptBehind
        | Why::ShortOfMoveFloor => true,
        Why::NotCompacting
        | Why::Suspended
        | Why::ShortOfNumbersFloor
        | Why::SummarizerDisabled
        | Why::NoSafeBoundary
        | Why::MissingProjectFolder
        | Why::SaveFailed => false,
    }
}

/// The run outcome after the bring-up of a chat that was not in memory,
/// when commands still can't act on it.
fn cold_run_outcome(why: SwitchWrapupRefusal) -> &'static str {
    if ends_by_itself(why) {
        NOT_READY
    } else if why == SwitchWrapupRefusal::ShortOfNumbersFloor {
        "waiting_for_numbers_summary"
    } else {
        // Never set up as this chat's summarizer, or the runner refused it:
        // the chat is not this module's to summarize.
        "not_managed"
    }
}

fn summarizer_on(saved: &crate::store::Durable) -> bool {
    saved
        .compaction
        .as_ref()
        .is_some_and(|(features, _)| features.summarizer)
}

/// The version of a cold `wrapup` preview: a digest of everything the
/// preview read, so the run can tell whether any of it changed.
pub(crate) fn cold_wrapup_version(
    saved: &crate::store::Durable,
    summaries: NewestCompartment,
    keep: u64,
) -> String {
    let stamp = serde_json::json!({
        "keep": keep,
        "summarizer": summarizer_on(saved),
        "summaries": summaries,
        "target": saved.wrapup_target,
        "retry": saved.wrapup_retry,
        "status": saved.summarizer_status,
    });
    format!(
        "cold:{:x}",
        Sha256::digest(serde_json::to_vec(&stamp).expect("wrapup stamp"))
    )
}

/// The `wrapup` preview of a chat no worker holds, from its saved state and
/// what [`cold_wrapup_version`] reads of its summaries. Refused as a chat in
/// memory would be when the chat has no summarizer; otherwise Run is
/// offered, with the summarizer's state as the one fact.
pub(crate) fn cold_wrapup_preview(
    saved: &crate::store::Durable,
    summaries: NewestCompartment,
    keep: u64,
) -> Preview {
    let personal = saved
        .chat_scope
        .as_ref()
        .is_some_and(|scope| scope.personal);
    let reason = (!crate::personal::way(personal, crate::personal::Work::Summary).available()
        || !summarizer_on(saved))
    .then_some("summarizer_disabled");
    let mut preview = Preview::new(
        cold_wrapup_version(saved, summaries, keep),
        reason.is_none(),
    );
    preview.reason = reason.map(str::to_owned);
    if reason.is_none() {
        preview.effect = Some(super::wrapup::effect(personal).into());
        let now = crate::summary::account_wait::now_ms();
        let waiting = saved
            .wrapup_retry
            .as_ref()
            .and_then(super::wrapup_retry::Retry::waiting)
            .is_some_and(|(party, until)| party == Party::Person || now < until);
        let state = if waiting { "paused" } else { "ready" };
        preview.facts = Some(vec![Fact::new("Summarizer", FactValue::state(state))]);
    }
    preview
}

impl Session {
    /// How many summaries the session holds and its newest one, as
    /// [`crate::context_db::ContextDb::newest_compartment`] reads them.
    pub(crate) fn newest_summary(&self) -> NewestCompartment {
        let index = self.summary_index();
        NewestCompartment {
            count: index.len() as u64,
            sequence: index.last().map(|summary| summary.sequence),
            end_message: index.last().map(|summary| summary.end_message),
        }
    }

    /// A `wrapup` run of a chat restored from `saved` in this very job,
    /// against a preview made while it was not in memory. `None` when the
    /// request's version is not that preview's: the ordinary run answers it
    /// (as `preview_stale`, or as the preview it does match).
    pub(crate) async fn cold_wrapup_command_run<C: RunnerClient>(
        &mut self,
        client: &C,
        settings: &Settings,
        request: &ModuleRunRequest,
        saved: &crate::store::Durable,
    ) -> Option<Result<RunReply, ErrorBody>> {
        let keep = match crate::user_commands::messages_to_keep(&request.args) {
            Ok(keep) => keep,
            Err(error) => return Some(Err(error)),
        };
        if cold_wrapup_version(saved, self.newest_summary(), keep) != request.preview_version {
            return None;
        }
        let digest = match serde_jcs::to_vec(request) {
            Ok(body) => format!("{:x}", Sha256::digest(body)),
            Err(_) => return Some(Err(crate::user_commands::invalid("request"))),
        };
        if let Some(answer) = self.command_replay(request, &digest) {
            return Some(Ok(answer));
        }
        self.switch_bring_up(client).await;
        if let Some(why) = self.switch_unmanaged() {
            return Some(Ok(RunReply::new(cold_run_outcome(why))));
        }
        // Brought up, the chat is in memory: the run goes on as one for a
        // chat in memory, against the preview it would show now. The answer
        // is kept under the request the person's app sent.
        let mut warm = request.clone();
        warm.preview_version = self.wrapup_preview(settings, keep).version;
        Some(self.wrapup_command_run(settings, &warm, digest))
    }
}
