use crate::client::ClientError;
use cortexkit_role_budget::{Period, RefuseReason, Scope, SpendLimit, SpendLimitReached};
use cortexkit_role_llm_runner::errors::SPEND_LIMIT_REACHED;
use cortexkit_role_llm_runner::run::{states, RunReason, RunResult};

/// The limit that starts anew at `resets_at_ms`, as every answer names it.
pub(super) fn reached(resets_at_ms: i64, reason: Option<RefuseReason>) -> SpendLimitReached {
    let mut limit = SpendLimit::new(
        Scope::Overall,
        Period::Day,
        1_000_000_000,
        1_000_000_000,
        resets_at_ms as u64,
    );
    limit.reason = reason;
    SpendLimitReached::new(limit)
}

/// `run.result` while the limit, which starts anew at `resets_at_ms`, holds.
pub fn paused(resets_at_ms: i64, reason: Option<RefuseReason>) -> RunResult {
    let mut paused = RunResult::new("r1", states::PAUSED);
    paused.reason = Some(RunReason::SpendLimit.into());
    paused.with_spend_limit(reached(resets_at_ms, reason).with_card_id("example-card"))
}

/// The refusal of a send that asked not to wait.
pub fn refused(resets_at_ms: i64) -> ClientError {
    let mut error = ClientError::refused(SPEND_LIMIT_REACHED, "the limit is reached");
    error.detail = Some(serde_json::to_value(reached(resets_at_ms, None)).unwrap());
    error
}
