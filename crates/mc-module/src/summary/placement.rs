//! A send or run refused because the spending approval it started with no
//! longer covers it: another key or a new price moved the request outside
//! what the person approved. The runner marks that `account_selection_final`
//! with the structured cause `spending_placement_changed`.
//!
//! Unlike every other `account_selection_final`, this refusal says nothing
//! against the model or its route: they were never asked. Repeating the send
//! under the old approval or moving straight to the next model of the plan
//! would spend money on the same work under an approval the runner just
//! refused to honour. So the attempt stops where it stands and new automatic
//! runs hold back for ten minutes. After that a new run is a new request with
//! a fresh spending check at the price of that day, and a person who asks for
//! a summary by hand may start one at once.

use cortexkit_role_llm_runner::errors;
use cortexkit_role_llm_runner::run::{states, RunError, RunResult, RunStatus};
use serde_json::Value;

use super::account_wait::{now_ms, AccountWait, Cause, SendKind};
use super::run::{Failure, SummaryError};
use crate::client::ClientError;

/// The structured `cause` a runner puts on an `account_selection_final`
/// refusal when the request's earlier spending approval no longer covers it.
/// `cortexkit-role-llm-runner` 0.10.83 predates this cause and has no constant
/// for it, so it is named here until the runner crate carries one.
pub(crate) const CODE: &str = "spending_placement_changed";

/// What the person reads on a chat's summarizer state while this hold lasts.
pub(crate) const SUMMARY_MESSAGE: &str =
    "The earlier spending approval no longer covers this summary. The next one asks for the current cost.";

/// The sentence part for a nightly task, which is not one summary.
pub(crate) const TASK_MESSAGE: &str =
    "The earlier spending approval no longer covers this task. The next one asks for the current cost.";

/// How long automatic runs hold back after a refusal for a changed approval.
pub(crate) const HOLD_MS: i64 = 10 * 60 * 1000;

/// Whether a refused `session.send` (or a permanent refusal of a retried
/// `session.send`) is this refusal. Only an established refusal counts: when
/// delivery is unknown the earlier send may still run, so its normal handling
/// stands. Compares codes only, never the English `message`.
pub(crate) fn is_send_refusal(error: &ClientError) -> bool {
    !error.outcome_unknown
        && error.code.as_deref() == Some(errors::ACCOUNT_SELECTION_FINAL)
        && error
            .detail
            .as_ref()
            .and_then(|detail| detail.get("cause"))
            .and_then(Value::as_str)
            == Some(CODE)
}

/// Whether a run's structured error carries this cause. `run.result`'s
/// `error`, `run.status`'s `error` and the `error` unit of `session.subscribe`
/// all deserialize to `RunError` and share this check. Never reads `message`.
pub(crate) fn is_run_error(error: &RunError) -> bool {
    error.provider_code == errors::ACCOUNT_SELECTION_FINAL && error.cause.as_deref() == Some(CODE)
}

pub(crate) fn in_result(result: &RunResult) -> bool {
    result.state == states::ERROR && result.error.as_ref().is_some_and(is_run_error)
}

pub(crate) fn in_status(status: &RunStatus) -> bool {
    status.state == states::ERROR && status.error.as_ref().is_some_and(is_run_error)
}

/// The hold a placement-changed refusal leaves, shaped for `NeverRan`'s
/// scheduler: no route refusal to reselect on, no person wait, no spending
/// limit. `cause` marks where it came from so the session and the row keep
/// its own reason and ten-minute floor.
pub(crate) fn account_wait(send: SendKind) -> AccountWait {
    let at_ms = now_ms();
    AccountWait {
        code: CODE.to_owned(),
        until_ms: at_ms.saturating_add(HOLD_MS),
        at_ms,
        send,
        refusal: None,
        cause: Cause::PlacementChanged,
        person_ending: None,
        no_model: None,
        spend_limit: None,
    }
}

/// The error returned out of a summarizer send so no caller retries it on the
/// same model, walks to another model, reselects a route or books a failure.
pub(crate) fn summary_error(send: SendKind) -> SummaryError {
    SummaryError::NeverRan(account_wait(send))
}

/// The placement hold inside a summary error, when that is how it ended.
pub(crate) fn error_wait(error: &SummaryError) -> Option<&AccountWait> {
    let wait = match error {
        SummaryError::AccountWait(wait) | SummaryError::NeverRan(wait) => wait,
        SummaryError::PaidThenWait { wait, .. } => wait,
        _ => return None,
    };
    wait.is_placement_changed().then_some(wait)
}

pub(crate) fn is_summary_error(error: &SummaryError) -> bool {
    error_wait(error).is_some()
}

/// The placement hold inside one model attempt's failure, when present.
pub(super) fn failure_wait(failure: &Failure) -> Option<&AccountWait> {
    match failure {
        Failure::AccountWait(wait) | Failure::NeverRan(wait) => {
            wait.is_placement_changed().then_some(wait)
        }
        Failure::PaidThenWait { wait, .. } => wait.is_placement_changed().then_some(wait),
        _ => None,
    }
}

/// A nightly task's `error` text in the form a wait with a message already
/// uses in that member (`<code>: <message>`).
pub(crate) fn task_error_text() -> String {
    format!("{CODE}: {TASK_MESSAGE}")
}

/// A nightly task's placement hold ends at its next scheduled slot, never
/// earlier. Without a schedule (a run asked for by hand) the caller's
/// fallback stands and settling leaves the task not due by itself.
pub(crate) fn next_schedule_wait_ms(schedule: &str, fallback_ms: i64) -> i64 {
    crate::dreamer::cron::next_due(schedule, now_ms()).unwrap_or(fallback_ms)
}
