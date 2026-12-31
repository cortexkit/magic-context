//! Account refusals and waits shared by the summarizer and dreamer.
//!
//! A runner's `account_limit_exhausted` or `account_selection_refused` is
//! about an account on one route. Whether it refuses the send, ends the run,
//! or pauses a started run (which we cancel), select again on the same ladder.
//! Routing can pick another account for the same model or fall through to
//! another model. Exclude a model only when the fresh decision repeats the
//! refused account, or one unidentifiable same-model send is refused again.
//! At most four distinct routes can refuse before the work parks.
//! Routing's own refusal parks the work until its reset; the runner's time
//! is only a last resort when the bounded re-select cannot find a usable
//! route or a routing reset. `account_selection_final` remains a failure,
//! except when its cause is `spending_placement_changed` (see `placement.rs`).
//!
//! Capacity holds (`concurrency_full`) still wait, including through a
//! runner's pause, and person-owned waits still use the default duration.
//! Never repeat a prompt in a child whose run began. A first turn or dreamer
//! task starts in a fresh child; a second turn or fact check requeues its
//! unresolved facts for a later summary's second turn, and the session's next
//! summary does not wait for them.
//!
//! A spending limit the person set doesn't fail the work either. Our sends ask
//! the runner to refuse at the limit, since nobody waits in front of them and
//! a card would ask the person about work that is long over. An older runner
//! pauses the run before its next model step and would hold it until the limit
//! starts anew; nothing is on its way to a provider then, so we cancel the
//! run. The limited route counts as a fallback, not as a failure. Where the
//! runner refuses at a known limit and both sides can restrict a decision to
//! local models and subscriptions within allowance, the remaining selects ask
//! for nothing extra. Without another route the work waits. A fresh try keeps
//! the restriction unless the spending limit has reset or has more room.

use std::time::Duration;

use cortexkit_role_budget::{RefuseReason, Scope, SpendLimitReached};
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_llm_runner::awaits::AwaitParty;
use cortexkit_role_llm_runner::errors;
use cortexkit_role_llm_runner::live::run_reasons;
use cortexkit_role_llm_runner::run::{states, RunError, RunReason, RunResult};
use cortexkit_role_routing::report::Outcome;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use mc_db::spend_restrictions::{Limit, Record};
use serde::Deserialize as _;
use serde_json::Value;
use tokio::time::{timeout_at, Instant};

use super::no_model::NoModel;
use super::run::CATALOG_WITHDRAWN;
use crate::client::RunnerClient;
use crate::routing::{self, RouteError, Router};

mod restriction;
pub use mc_db::spend_restrictions::Key as WorkKey;

/// How long summaries wait when the runner names no time. The contract
/// leaves that wait to the caller and only forbids sending again at once.
pub const DEFAULT_WAIT_MS: i64 = 5 * 60 * 1000;
/// The longest wait honoured. A runner may name a weekly quota reset days
/// away, while the account can be topped up or switched long before that:
/// once this has passed, one run is tried, and its answer names the next
/// time if the account is still out.
pub const MAX_WAIT_MS: i64 = 6 * 60 * 60 * 1000;
/// Routing probes reach no model and create no child. They may be retried
/// sooner than runner sends, since a manual reset or sign-in can restore a
/// route before its stated reset time.
pub const MAX_ROUTING_WAIT_MS: i64 = 60 * 60 * 1000;
/// How long work held back by a spending limit waits before it asks again.
const SPEND_LIMIT_RETRY_MS: i64 = 60 * 60 * 1000;
const MAX_RESELECT_WAIT_MS: i64 = 15 * 60 * 1000;
pub(super) const MAX_RETRY_HINT: Duration = Duration::from_secs(30);
pub const ROUTING_NOT_READY: &str = "routing_not_ready";
/// How long to wait for a trusted model list when nothing says that a new
/// one is already there. It can stay untrusted for hours.
pub(super) const UNTRUSTED_LIST_WAIT: Duration = Duration::from_secs(60);
const MAX_REFUSED_ROUTES: usize = 4;
/// The shortest wait. A hint of zero, or a reset time already past (a
/// runner with a stale clock or quota record), would otherwise let every
/// notice start a new summarizer run against the same accounts, with no
/// failure ever counted to slow it down.
pub const MIN_WAIT_MS: i64 = 60 * 1000;
const NIGHTLY_APP_WAIT_MS: i64 = 15 * MIN_WAIT_MS;
/// The first wait after a round in which no model of a person's own app
/// brought a result.
const APP_ROUND_WAIT_MS: i64 = 15 * MIN_WAIT_MS;

/// Which summarizer send met the refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendKind {
    /// The send that asks for the summary itself: the two-pass historian's
    /// first turn.
    TurnOne,
    /// The two-pass historian's second turn, which reconciles candidate
    /// facts with project memory.
    TurnTwo,
    /// A narrow check the second turn runs before revising a memory.
    FactCheck,
    /// The stretch writer asks for a summary of summaries.
    Stretch,
    /// The stretch writer asks its child to shorten the forms it returned.
    StretchShorten,
    /// A dreamer task's run (`crate::dreamer`).
    Dream,
    /// An owner-started summarizer benchmark, never a scheduled run.
    Bench,
}

impl SendKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::TurnOne | Self::Stretch => "summary turn one",
            Self::TurnTwo | Self::StretchShorten => "summary turn two",
            Self::FactCheck => "memory fact check",
            Self::Dream => "dreamer task",
            Self::Bench => "summary benchmark",
        }
    }

    /// The `session_class` the send that creates its child asks for, where
    /// the runner declares classes: runners keep and back up a class's
    /// sessions by their own policy for it.
    pub fn session_class(self) -> &'static str {
        match self {
            Self::TurnOne
            | Self::TurnTwo
            | Self::FactCheck
            | Self::Stretch
            | Self::StretchShorten => "summary",
            Self::Dream => "dream",
            Self::Bench => "bench",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Party {
    /// Also a spending limit ([`SpendHold`]): it holds runs back the same
    /// way. The party is saved with a wrap-up, and an older build can't read
    /// a saved state that names a party it doesn't know.
    Account,
    Person,
    Capacity,
}

/// A spending limit the person set holds the work back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SpendHold {
    /// When the limit starts anew, as the apps show it: later than the next
    /// try when that is more than an hour away.
    pub ends_ms: i64,
    /// What the other computers spent could not be read, so the limit may
    /// not be reached at all.
    pub totals_unsynced: bool,
    /// The refusal names a wider limit or says no other key has room. This
    /// evidence applies only in the invocation that received the refusal.
    #[serde(skip)]
    pub covered_fallback: bool,
}

/// A live refusal carries the limit's identity until selection applies the cost restriction.
/// Only the compact display information goes into an existing wait journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpendRefusal {
    hold: SpendHold,
    restriction: Option<Limit>,
}

/// What put the send on hold, independent of how the scheduler retries it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    AccountLimit,
    SpendLimit,
    SignIn,
    RunnerCapacity,
    RoutingNotReady,
    NoRoute,
    InitialRouteUnavailable,
    RetryFloor,
    /// The app has to be open before its owner can hand it background work.
    AppClosed,
    /// The runner refused to spend under the request's earlier spending
    /// approval; a new request after a pause checks the current cost.
    PlacementChanged,
}

impl Cause {
    fn runner_wait(code: &str) -> Self {
        if errors::is_account_wait(code) {
            Self::AccountLimit
        } else {
            Self::RunnerCapacity
        }
    }
}

/// A send held back until the account, routing, runner or person is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountWait {
    /// The contract code that named the wait.
    pub code: String,
    /// No summarizer send goes out before this, in milliseconds since the
    /// Unix epoch.
    pub until_ms: i64,
    /// When the refusal was received, in milliseconds since the Unix epoch.
    /// A session ignores a refusal older than its last served summarizer
    /// run: the accounts had room again by then.
    pub at_ms: i64,
    pub send: SendKind,
    pub cause: Cause,
    /// Present only when a runner refused an account, not when routing or a person is waiting.
    /// Boxed, as `no_model` is, to keep the errors that carry a wait small.
    pub refusal: Option<Box<RunnerAccountRefusal>>,
    /// An error ending that needs a person, with the runner's message.
    pub person_ending: Option<String>,
    /// Routing waits because it has no model for the summary, with what it
    /// told the person. Only the run that asked routing first sets it.
    pub no_model: Option<Box<NoModel>>,
    /// What the runner said about the spending limit that is the cause.
    pub spend_limit: Option<Box<SpendRefusal>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerAccountRefusal {
    credential_id: Option<String>,
}

fn runner_refusal(code: &str, credential_id: Option<&str>) -> Option<Box<RunnerAccountRefusal>> {
    errors::is_account_wait(code).then(|| {
        Box::new(RunnerAccountRefusal {
            credential_id: credential_id.map(str::to_owned),
        })
    })
}

fn awaits_person(run: &RunResult) -> bool {
    if let Some(wait) = &run.awaits {
        return wait.party == AwaitParty::Person;
    }
    // Older runners may omit the terminal wait. Use the same party mapping
    // the runner contract uses to populate it, but only for error endings.
    run.state == states::ERROR
        && run
            .error
            .as_ref()
            .is_some_and(|error| errors::expected_party(error) == AwaitParty::Person)
}

impl AccountWait {
    /// A nearly full chat cannot make work available if the app still needs
    /// a change to its settings.
    pub fn own_app_lasting(&self) -> bool {
        self.until_ms == i64::MAX
            && self
                .no_model
                .as_deref()
                .and_then(NoModel::own_app_harness)
                .is_some()
    }

    /// There is no timer for a setting that must change in the app. A Setup
    /// from that app can clear the hold without changing other account waits.
    pub fn own_app_setup(&self) -> Option<&str> {
        let no_model = self.no_model.as_deref()?;
        if !no_model.wake_on_app_setup()
            && !matches!(
                self.code.as_str(),
                "cost_unknown" | "not_runnable" | "tried_out" | "tools_unsupported" | "app_closed"
            )
        {
            return None;
        }
        no_model.own_app_harness()
    }

    fn app_retry_reported(&self) -> bool {
        self.no_model
            .as_deref()
            .is_some_and(NoModel::app_retry_reported)
    }

    /// Keep the first known opportunity to retry an entry. An app that
    /// gave no time does not displace a retry the owner actually reported.
    pub fn earliest_app_retry(self, other: Option<Self>) -> Self {
        if let Some(other) = other {
            match (self.app_retry_reported(), other.app_retry_reported()) {
                (true, false) => self,
                (false, true) => other,
                (true, true) if other.until_ms < self.until_ms => other,
                _ => self.or_sooner(Some(other)),
            }
        } else {
            self
        }
    }

    /// The app's refusal only says that this round has no model left. If an
    /// earlier entry named a time to retry, that time counts, but let a setup
    /// or settings change release the wait sooner.
    pub fn after_app_exhaustion(self, retry: Option<Self>) -> Self {
        let Some(mut retry) = retry.filter(Self::app_retry_reported) else {
            return self;
        };
        if let Some(model) = &mut retry.no_model {
            model.allow_app_setup_wake();
        }
        retry
    }

    /// Only a closed app is known to have recovered when it sends a notice.
    pub fn own_app_notice(&self) -> Option<&str> {
        (self.code == "app_closed")
            .then(|| self.own_app_setup())
            .flatten()
    }

    pub fn own_app_message(&self) -> Option<&str> {
        self.no_model.as_deref()?.own_app_message()
    }

    /// An unsent app task needs time for its owner to become reachable,
    /// even if the schedule would otherwise become due sooner.
    pub fn own_app_unavailable(&self) -> bool {
        self.cause == Cause::RetryFloor
            && self
                .no_model
                .as_deref()
                .and_then(NoModel::own_app_harness)
                .is_some()
    }

    pub fn own_app_wait(
        harness: &str,
        code: &str,
        message: &str,
        retry_after_secs: Option<f64>,
        send: SendKind,
        now_ms: i64,
    ) -> Option<Self> {
        let (cause, until_ms) = match code {
            "cost_unknown" | "not_runnable" | "tools_unsupported" | "not_found"
            | "chat_deleted" => (Cause::NoRoute, i64::MAX),
            // Every entry was tried in this round. The next round starts with
            // all of them again, so this wait must end by itself.
            "tried_out" => (Cause::NoRoute, now_ms.saturating_add(APP_ROUND_WAIT_MS)),
            "app_closed" => (Cause::AppClosed, i64::MAX),
            "limit" => (Cause::AccountLimit, until(now_ms, retry_after_secs, None)),
            "sign_in" => (Cause::SignIn, until(now_ms, retry_after_secs, None)),
            "offline"
            | "routing_unavailable"
            | "inventory_incomplete"
            | "model_unavailable_now"
            | "conversation_busy"
            | mc_ports::own_app::NEVER_STARTED => (
                Cause::RetryFloor,
                // Give a transient problem time to clear before asking again.
                now_ms.saturating_add(if send == SendKind::Dream {
                    NIGHTLY_APP_WAIT_MS
                } else {
                    MIN_WAIT_MS
                }),
            ),
            _ => return None,
        };
        let app = match harness {
            "opencode" | "opencode2" => "OpenCode",
            "pi" => "Pi",
            other => other,
        };
        let message = if code == "app_closed" {
            format!("Waits until {app} is open again.")
        } else {
            message.to_owned()
        };
        Some(Self {
            code: code.to_owned(),
            until_ms,
            at_ms: now_ms,
            send,
            cause,
            refusal: None,
            person_ending: (code == "sign_in").then(|| message.clone()),
            no_model: Some(Box::new(NoModel::own_app(
                harness,
                code,
                &message,
                retry_after_secs.is_some_and(|secs| secs.is_finite() && secs >= 0.0),
            ))),
            spend_limit: None,
        })
    }

    pub fn own_app_selection(harness: &str, error: &RouteError, send: SendKind) -> Option<Self> {
        let hint = error
            .detail
            .as_ref()
            .and_then(|detail| detail.get("retry_after_ms"))
            .and_then(Value::as_u64);
        Self::own_app_wait(
            harness,
            &error.code,
            &error.message,
            hint.map(|ms| ms as f64 / 1_000.0),
            send,
            now_ms(),
        )
    }

    pub fn party(&self) -> Party {
        match self.cause {
            Cause::AccountLimit | Cause::SpendLimit | Cause::PlacementChanged => Party::Account,
            Cause::SignIn => Party::Person,
            Cause::RunnerCapacity
            | Cause::AppClosed
            | Cause::RoutingNotReady
            | Cause::NoRoute
            | Cause::InitialRouteUnavailable
            | Cause::RetryFloor => Party::Capacity,
        }
    }

    /// The refusal came from an earlier spending approval no longer covering
    /// the request, not from an account limit or a model failure.
    pub fn is_placement_changed(&self) -> bool {
        self.cause == Cause::PlacementChanged
    }

    /// The spending limit that holds the work back, when that is the cause.
    pub fn spend_limit(&self) -> Option<SpendHold> {
        self.spend_limit.as_ref().map(|refusal| refusal.hold)
    }

    /// The wait for work that several routes hold back. A spending limit is
    /// the cause to show, because the person can lift it; of two limits, the
    /// one that ends first. The next try comes as soon as any of the routes
    /// may be ready.
    pub fn or_sooner(mut self, other: Option<Self>) -> Self {
        let Some(mut other) = other else {
            return self;
        };
        let until_ms = self.until_ms.min(other.until_ms);
        if let (Some(hold), Some(others)) = (self.spend_limit(), other.spend_limit()) {
            if others.ends_ms < hold.ends_ms {
                std::mem::swap(&mut self, &mut other);
            }
        }
        self.until_ms = until_ms;
        self
    }

    /// Only the initial historian select can prove this wait preceded any
    /// attempt to send. A later selection can report the same refusal code.
    pub(super) fn with_initial_select(mut self) -> Self {
        if self.code == "no_route:no_available_model" {
            self.cause = Cause::InitialRouteUnavailable;
        }
        self
    }

    pub fn disable_route_change_retry(&mut self) {
        if self.cause == Cause::InitialRouteUnavailable {
            self.cause = Cause::NoRoute;
        }
    }

    /// Routing chose nothing for a reason that no other model changes: it is
    /// still starting, or the model list it chooses from is withdrawn. The
    /// caller can wait without counting a failure for the send that was never
    /// made.
    pub fn of_routing_unready(
        error: &routing::RouteError,
        send: SendKind,
        now_ms: i64,
    ) -> Option<Self> {
        let (delay, cause) = match error.code.as_str() {
            ROUTING_NOT_READY => {
                let retry_ms = error
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.get("retry_after_ms"))
                    .and_then(Value::as_u64)
                    .unwrap_or(1_000)
                    .max(1_000);
                (
                    Duration::from_millis(retry_ms).min(MAX_RETRY_HINT),
                    Cause::RoutingNotReady,
                )
            }
            // Routing never names a time for this one.
            CATALOG_WITHDRAWN => (UNTRUSTED_LIST_WAIT, Cause::RetryFloor),
            _ => return None,
        };
        Some(Self {
            code: error.code.clone(),
            until_ms: now_ms.saturating_add(delay.as_millis() as i64),
            at_ms: now_ms,
            send,
            refusal: None,
            cause,
            person_ending: None,
            no_model: None,
            spend_limit: None,
        })
    }

    pub fn back_off_routing_retry(&mut self, prior_refusals: u8) {
        let delay = self.until_ms.saturating_sub(self.at_ms);
        let backed_off = delay
            .saturating_mul(2_i64.saturating_pow(u32::from(prior_refusals)))
            .min(MAX_RETRY_HINT.as_millis() as i64);
        self.until_ms = self.at_ms.saturating_add(backed_off);
    }

    /// Wait twice as long after each further round without a result, up to
    /// [`MAX_WAIT_MS`]. A model that never writes a usable summary is asked,
    /// and possibly paid for, less and less often.
    pub fn back_off_app_round(&mut self, earlier_rounds: u8) {
        self.until_ms = self.at_ms.saturating_add(
            APP_ROUND_WAIT_MS
                .saturating_mul(2_i64.saturating_pow(u32::from(earlier_rounds)))
                .min(MAX_WAIT_MS),
        );
    }

    /// Whether this waits because no model of the app was left to try.
    pub fn app_tried_out(&self) -> bool {
        self.code == "tried_out"
            && self
                .no_model
                .as_deref()
                .and_then(NoModel::own_app_harness)
                .is_some()
    }

    /// Routing can refuse before any child starts. A stated recovery time
    /// wins for any reason; only quota, blocked accounts and full capacity
    /// wait without one. Routing always states a time for full capacity
    /// (`concurrency_full`), but a refusal that leaves it out still means
    /// wait, so it waits [`DEFAULT_WAIT_MS`].
    pub fn of_routing(
        error: &crate::routing::RouteError,
        send: SendKind,
        now_ms: i64,
    ) -> Option<Self> {
        use cortexkit_role_routing::errors::NoRouteReason;

        let detail = error.detail.as_ref().unwrap_or(&Value::Null);
        // Decode independently: a malformed reason must not discard a usable
        // reset, nor a malformed reset hide a known temporary reason.
        let reason = detail
            .get("reason")
            .cloned()
            .and_then(|reason| serde_json::from_value::<NoRouteReason>(reason).ok());
        let reset = detail.get("reset_at_ms").and_then(Value::as_u64);
        if reset.is_none()
            && !matches!(
                reason,
                Some(
                    NoRouteReason::QuotaOrCooldown
                        | NoRouteReason::AccountsBlocked
                        | NoRouteReason::ConcurrencyFull
                )
            )
        {
            return None;
        }
        let cause = match reason.as_ref() {
            Some(NoRouteReason::QuotaOrCooldown) => Cause::AccountLimit,
            _ => Cause::NoRoute,
        };
        let code = match reason {
            Some(reason) => format!("{}:{}", error.code, reason.as_str()),
            None => error.code.clone(),
        };
        Some(Self {
            code,
            until_ms: until(now_ms, None, reset).min(now_ms.saturating_add(MAX_ROUTING_WAIT_MS)),
            at_ms: now_ms,
            send,
            refusal: None,
            cause,
            person_ending: None,
            no_model: None,
            spend_limit: None,
        })
    }

    /// The wait a refused `session.send` names, from the error body's outer
    /// `code` and its `detail`. Only the outer code decides whether it is a
    /// wait (an account wait, routing's full capacity or a spending limit);
    /// the detail only says how long.
    pub fn of_refusal(
        code: &str,
        detail: Option<&Value>,
        send: SendKind,
        now_ms: i64,
    ) -> Option<Self> {
        if code == errors::SPEND_LIMIT_REACHED {
            return Some(Self::of_spend_limit(detail, send, now_ms));
        }
        if !errors::is_wait(code) {
            return None;
        }
        let detail = detail.unwrap_or(&Value::Null);
        let seconds = refusal_retry_after_secs(detail);
        let reset = detail.get("resets_at_ms").and_then(Value::as_u64);
        Some(Self {
            code: code.to_owned(),
            until_ms: until(now_ms, seconds, reset),
            at_ms: now_ms,
            send,
            refusal: runner_refusal(code, detail.get("credential_id").and_then(Value::as_str)),
            cause: Cause::runner_wait(code),
            person_ending: None,
            no_model: None,
            spend_limit: None,
        })
    }

    /// The wait the error of a run that ended `error` names: a send the
    /// runner accepted and then refused at the run's own admission, or a run
    /// whose account ran out, whose route was at full capacity, or which
    /// reached a spending limit, on the way.
    pub fn of_run_error(error: &RunError, send: SendKind, now_ms: i64) -> Option<Self> {
        if error.provider_code == errors::SPEND_LIMIT_REACHED {
            return Some(Self::of_spend_limit(error.detail.as_ref(), send, now_ms));
        }
        if !errors::is_wait(&error.provider_code) {
            return None;
        }
        Some(Self {
            code: error.provider_code.clone(),
            until_ms: until(now_ms, error.retry_after_secs, error.resets_at_ms),
            at_ms: now_ms,
            send,
            // A run error may name an account_ref, but routing's answer
            // names a credential_id. They are not comparable identifiers.
            refusal: runner_refusal(&error.provider_code, None),
            cause: Cause::runner_wait(&error.provider_code),
            person_ending: None,
            no_model: None,
            spend_limit: None,
        })
    }

    /// A person cannot be given a retry deadline. Reuse the bounded default
    /// account wait so a sign-in never spends a summary attempt.
    pub fn of_person(run: &RunResult, send: SendKind, now_ms: i64) -> Option<Self> {
        awaits_person(run).then(|| Self {
            code: run
                .error
                .as_ref()
                .map_or_else(|| "person".to_owned(), |error| error.provider_code.clone()),
            until_ms: until(now_ms, None, None),
            at_ms: now_ms,
            send,
            refusal: None,
            cause: Cause::SignIn,
            person_ending: (run.state == states::ERROR).then(|| {
                run.error
                    .as_ref()
                    .map_or_else(String::new, |error| error.message.clone())
            }),
            no_model: None,
            spend_limit: None,
        })
    }

    /// A caller-owned transient that cannot be retried in this call still
    /// names a floor for the next summary, rather than a failed attempt.
    pub fn retry_at(next_ms: u64, send: SendKind, now_ms: i64) -> Self {
        Self {
            code: errors::TRANSIENT.to_owned(),
            until_ms: until(now_ms, None, Some(next_ms)),
            at_ms: now_ms,
            send,
            refusal: None,
            cause: Cause::RetryFloor,
            person_ending: None,
            no_model: None,
            spend_limit: None,
        }
    }

    pub fn of_ended_run(run: &RunResult, send: SendKind, now_ms: i64) -> Option<Self> {
        // Only the person can lift a limit, but the work doesn't wait for
        // them as it does for a sign-in.
        if let Some(error) = run
            .error
            .as_ref()
            .filter(|error| error.provider_code == errors::SPEND_LIMIT_REACHED)
        {
            return Self::of_run_error(error, send, now_ms);
        }
        Self::of_person(run, send, now_ms).or_else(|| {
            let mut wait = Self::of_run_error(run.error.as_ref()?, send, now_ms)?;
            if let Some(next) = caller_next_ms(run) {
                wait.until_ms = until(now_ms, None, Some(next));
            }
            Some(wait)
        })
    }

    /// The runner refused a send, or ended its run, at a spending limit, and
    /// `detail` names the limit. Without a readable one the hourly try finds
    /// out.
    pub(super) fn of_spend_limit(detail: Option<&Value>, send: SendKind, now_ms: i64) -> Self {
        let reached = detail.and_then(|detail| SpendLimitReached::deserialize(detail).ok());
        let mut wait = Self::of_reached(reached.as_ref(), send, now_ms);
        if let Some(refusal) = &mut wait.spend_limit {
            refusal.hold.covered_fallback = reached.as_ref().is_some_and(|reached| {
                *reached.limit.effective_reason() == RefuseReason::LimitReached
                    && match reached.limit.scope {
                        Scope::Overall | Scope::Project | Scope::Alfonso => true,
                        Scope::SignIn => reached.keys_exhausted,
                        _ => false,
                    }
            });
            if let Some(reached) = reached.filter(|_| refusal.hold.covered_fallback) {
                refusal.restriction =
                    Some(mc_ports::spend::limit_status::refused_limit(&reached.limit));
            }
        }
        wait
    }

    pub(super) fn disallow_covered_fallback(&mut self) {
        if let Some(refusal) = &mut self.spend_limit {
            refusal.hold.covered_fallback = false;
            refusal.restriction = None;
        }
    }

    /// Work held back by a spending limit. The limit's own reset is when the
    /// wait ends, except when only the totals were unreadable: that passes
    /// long before the reset. A reason we don't know counts as a limit that
    /// is reached; the hourly try corrects it.
    fn of_reached(reached: Option<&SpendLimitReached>, send: SendKind, now_ms: i64) -> Self {
        let limit = reached.map(|reached| &reached.limit);
        let totals_unsynced =
            limit.is_some_and(|limit| *limit.effective_reason() == RefuseReason::TotalsUnsynced);
        let next_try = now_ms.saturating_add(SPEND_LIMIT_RETRY_MS);
        let ends_ms = match limit {
            Some(_) if totals_unsynced => now_ms.saturating_add(DEFAULT_WAIT_MS),
            Some(limit) => i64::try_from(limit.resets_at_ms)
                .unwrap_or(i64::MAX)
                .max(now_ms.saturating_add(MIN_WAIT_MS)),
            None => next_try,
        };
        Self {
            code: run_reasons::SPEND_LIMIT.to_owned(),
            until_ms: ends_ms.min(next_try),
            at_ms: now_ms,
            send,
            refusal: None,
            cause: Cause::SpendLimit,
            person_ending: None,
            no_model: None,
            spend_limit: Some(Box::new(SpendRefusal {
                hold: SpendHold {
                    ends_ms,
                    totals_unsynced,
                    covered_fallback: false,
                },
                restriction: None,
            })),
        }
    }

    /// A pause the caller will not wait through. The runner's exact
    /// resume floor takes priority over the error's retry hint or reset.
    /// The typed pause reason distinguishes account limits from capacity.
    /// Older runners that omit it can still name the wait in a provider code.
    pub fn of_paused_run(
        paused: &RunResult,
        resume_not_before_ms: Option<u64>,
        send: SendKind,
        now_ms: i64,
    ) -> Option<Self> {
        let reason = paused.reason.clone().map(RunReason::from);
        if reason == Some(RunReason::SpendLimit) {
            return Some(Self::of_reached(paused.spend_limit.as_ref(), send, now_ms));
        }
        if let Some(wait) = Self::of_person(paused, send, now_ms) {
            return Some(wait);
        }
        let error = paused.error.as_ref();
        let code = error.map(|error| error.provider_code.as_str());
        let code = match reason {
            Some(RunReason::AccountLimit) => code
                .filter(|code| errors::is_account_wait(code))
                .unwrap_or(errors::ACCOUNT_LIMIT_EXHAUSTED),
            Some(RunReason::ConcurrencyFull) => errors::CONCURRENCY_FULL,
            _ => code.filter(|code| errors::is_wait(code))?,
        };
        let until_ms = if let Some(resume) = caller_next_ms(paused).or(resume_not_before_ms) {
            until(now_ms, None, Some(resume))
        } else {
            until(
                now_ms,
                error.and_then(|error| error.retry_after_secs),
                error.and_then(|error| error.resets_at_ms),
            )
        };
        Some(Self {
            code: code.to_owned(),
            at_ms: now_ms,
            until_ms,
            send,
            refusal: runner_refusal(code, None),
            cause: Cause::runner_wait(code),
            person_ending: None,
            no_model: None,
            spend_limit: None,
        })
    }
}

/// Account recovery for one summary or task batch, independent of ordinary
/// model fallbacks. A new invocation starts with no refused accounts, but
/// can inherit the spending restriction for the work.
#[derive(Default)]
pub struct Reselect<'a> {
    refused: Vec<RefusedRoute>,
    excluded: Option<String>,
    tried: Vec<(String, bool)>,
    covered: Option<AccountWait>,
    work: Option<(&'a crate::context_db::ContextDb, WorkKey)>,
    pending: std::sync::Mutex<Option<Record>>,
}

struct RefusedRoute {
    model: String,
    credential_id: Option<String>,
}

impl Reselect<'_> {
    pub fn exclude(&mut self, model: String) {
        self.tried.push((model, false));
    }

    /// A spending limit on a model says nothing about its other sign-ins.
    /// Return true only on the transition, to allow one more select at the limit.
    /// An unanswered capability check parks the work on the original refusal.
    pub async fn after_spend_refusal<C: Router + RunnerClient>(
        &mut self,
        client: &C,
        model: String,
        wait: &AccountWait,
        runner: Option<&SessionRef>,
        deadline: Instant,
    ) -> Option<bool> {
        self.tried.push((model, true));
        if let Some(covered) = self.covered.take() {
            self.covered = Some(covered.or_sooner(Some(wait.clone())));
            return Some(false);
        }
        if let (Some(runner), Some(limit)) = (
            runner,
            wait.spend_limit
                .as_deref()
                .and_then(|refusal| refusal.restriction.as_ref()),
        ) {
            if restriction::support(client, Some(runner), deadline).await? {
                *self.pending.get_mut().expect("spending restriction") = Some(Record {
                    limit: limit.clone(),
                    asked_at_ms: None,
                });
                self.covered = Some(wait.clone());
                return Some(true);
            }
        }
        Some(false)
    }

    pub fn covered_wait(&self) -> Option<&AccountWait> {
        self.covered.as_ref()
    }

    fn known_repeat(&self, model: &str, answer: &SelectAnswer) -> bool {
        credential(answer).is_some_and(|credential| {
            self.refused.iter().any(|prior| {
                prior.model == model && prior.credential_id.as_deref() == Some(credential)
            })
        })
    }

    pub fn exclusions(&self, mut request: SelectRequest) -> SelectRequest {
        if self.covered.is_some() {
            request.cost = Some(routing::NOTHING_EXTRA);
        }
        for (model, spend_only) in &self.tried {
            if self.covered.is_none() || !spend_only {
                let exclude = request.exclude.get_or_insert_with(Vec::new);
                if !exclude.contains(model) {
                    exclude.push(model.clone());
                }
            }
        }
        if let Some(model) = &self.excluded {
            let exclude = request.exclude.get_or_insert_with(Vec::new);
            if !exclude.contains(model) {
                exclude.push(model.clone());
            }
        }
        request
    }

    pub async fn select_covered<C: Router>(
        &self,
        client: &C,
        mut request: SelectRequest,
        wait: &AccountWait,
        deadline: Instant,
    ) -> Result<SelectAnswer, AccountWait> {
        if Instant::now() >= deadline {
            return Err(wait.clone());
        }
        let pending = self.pending.lock().expect("spending restriction").take();
        if let (Some(record), Some((db, key))) = (pending, &self.work) {
            let now = now_ms();
            if !restriction::expired(&record.limit, now) && key.save(db, &record, now).is_err() {
                return Err(wait.clone());
            }
        }
        request.cost = Some(routing::NOTHING_EXTRA);
        let consumer = request.consumer.clone();
        tracing::info!(target: "mc_module::routing", %consumer, "ck-mc: selecting a route that costs nothing extra");
        let (outcome, selected) = match timeout_at(deadline, client.select(request)).await {
            Ok(Ok(answer))
                if cortexkit_role_routing::cost::check_echo(
                    Some(routing::NOTHING_EXTRA),
                    answer.cost.as_deref(),
                ) =>
            {
                ("selected".into(), Ok(answer))
            }
            Ok(Ok(answer)) => {
                cancel_decision(client, &answer, deadline).await;
                ("missing_cost_echo".into(), Err(wait.clone()))
            }
            Ok(Err(error)) => {
                let reset = error
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.get("reset_at_ms"))
                    .and_then(Value::as_u64);
                let earlier =
                    reset.and_then(|_| AccountWait::of_routing(&error, wait.send, now_ms()));
                (error.code, Err(wait.clone().or_sooner(earlier)))
            }
            Err(_) => ("deadline".into(), Err(wait.clone())),
        };
        tracing::info!(target: "mc_module::routing", %consumer, %outcome, "ck-mc: selection for a route that costs nothing extra ended");
        selected
    }

    /// A nightly task sends to the runner named by its new decision, so check
    /// that runner too. Summaries always send to the chat's own runner, which
    /// was checked when the restriction started.
    pub async fn check_covered_runner<C: Router + RunnerClient>(
        &self,
        client: &C,
        answer: &SelectAnswer,
        runner: &SessionRef,
        deadline: Instant,
    ) -> Result<(), AccountWait> {
        let Some(wait) = &self.covered else {
            return Ok(());
        };
        if matches!(
            timeout_at(deadline, client.decision_accounts_only(runner)).await,
            Ok(Some(true))
        ) {
            return Ok(());
        }
        cancel_decision(client, answer, deadline).await;
        Err(wait.clone())
    }

    /// The caller has settled `refused`. An answer discarded without a send
    /// also needs settling; otherwise its decision can hold routing capacity.
    pub async fn after_refusal<C: Router>(
        &mut self,
        client: &C,
        request: SelectRequest,
        refused: &SelectAnswer,
        wait: AccountWait,
        deadline: Instant,
    ) -> Result<SelectAnswer, AccountWait> {
        let Some(refusal) = &wait.refusal else {
            return Err(wait);
        };
        if self.excluded.is_some() {
            // The exclusion already gave the ladder one last chance.
            return Err(wait);
        }
        let model = mc_ports::own_app::exclusion_key(refused);
        let refused_credential = refusal
            .credential_id
            .as_deref()
            .or_else(|| credential(refused));
        let repeats = self.refused.iter().any(|prior| {
            prior.model == model
                && match (prior.credential_id.as_deref(), refused_credential) {
                    (Some(before), Some(after)) => before == after,
                    // The first unknown answer gets one send. A second refusal
                    // of the same model is enough to try the exclusion.
                    _ => true,
                }
        });
        let model = if repeats {
            model
        } else {
            self.refused.push(RefusedRoute {
                model,
                credential_id: refused_credential.map(str::to_owned),
            });
            if self.refused.len() >= MAX_REFUSED_ROUTES {
                return Err(wait);
            }
            let fresh = self
                .select_account(client, request.clone(), &wait, deadline)
                .await?;
            let model = mc_ports::own_app::exclusion_key(&fresh);
            if !self.known_repeat(&model, &fresh) {
                return Ok(fresh);
            }
            cancel_decision(client, &fresh, deadline).await;
            model
        };
        self.excluded = Some(model.clone());
        let fresh = self
            .select_account(client, self.exclusions(request), &wait, deadline)
            .await?;
        let selected = mc_ports::own_app::exclusion_key(&fresh);
        if selected == model || self.known_repeat(&selected, &fresh) {
            cancel_decision(client, &fresh, deadline).await;
            return Err(wait);
        }
        Ok(fresh)
    }

    async fn select_account<C: Router>(
        &self,
        client: &C,
        request: SelectRequest,
        wait: &AccountWait,
        deadline: Instant,
    ) -> Result<SelectAnswer, AccountWait> {
        if let Some(covered) = &self.covered {
            self.select_covered(client, request, covered, deadline)
                .await
        } else {
            select_again(client, request, wait, deadline).await
        }
    }
}

fn credential(answer: &SelectAnswer) -> Option<&str> {
    answer.runner.auth.as_ref()?.credential_id.as_deref()
}

async fn cancel_decision<C: Router>(client: &C, answer: &SelectAnswer, deadline: Instant) {
    let report = routing::report(&answer.decision_id, Outcome::Cancelled, None);
    let _ = timeout_at(deadline, client.report(report)).await;
}

async fn select_again<C: Router>(
    client: &C,
    request: SelectRequest,
    fallback: &AccountWait,
    deadline: Instant,
) -> Result<SelectAnswer, AccountWait> {
    if Instant::now() >= deadline {
        return Err(fallback.clone());
    }
    match timeout_at(deadline, client.select(request)).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(error)) => {
            let now = now_ms();
            let reset = error
                .detail
                .as_ref()
                .and_then(|detail| detail.get("reset_at_ms"))
                .and_then(Value::as_u64);
            if let (Some(reset), Some(mut wait)) =
                (reset, AccountWait::of_routing(&error, fallback.send, now))
            {
                let reset = i64::try_from(reset).unwrap_or(i64::MAX);
                if reset > now {
                    wait.until_ms = reset.min(now.saturating_add(MAX_RESELECT_WAIT_MS));
                }
                return Err(wait);
            }
            Err(fallback.clone())
        }
        Err(_) => Err(fallback.clone()),
    }
}

/// Only a caller-owned wait changes the caller's retry floor. Runner-owned
/// times describe work the runner will do, not permission to send again.
pub fn caller_next_ms(run: &RunResult) -> Option<u64> {
    run.awaits
        .as_ref()
        .filter(|wait| wait.party == AwaitParty::Caller)
        .and_then(|wait| wait.next_ms)
}

/// Read a refusal's relative hint, preferring fractional seconds to the
/// whole-second member when both are present.
pub(super) fn refusal_retry_after_secs(detail: &Value) -> Option<f64> {
    detail
        .get("retry_after_secs")
        .and_then(Value::as_f64)
        .or_else(|| detail.get("retry_after_s").and_then(Value::as_f64))
}

/// When summaries may be sent again after a refusal received at `now_ms`.
/// The contract puts the relative hint first, because routing names when to
/// ask again and a quota reset can be later than a useful probe; then the
/// reset instant; then the caller's own wait. The result is at least
/// [`MIN_WAIT_MS`] and at most [`MAX_WAIT_MS`] after `now_ms`.
pub fn until(now_ms: i64, retry_after_secs: Option<f64>, resets_at_ms: Option<u64>) -> i64 {
    let named = match (
        retry_after_secs.filter(|seconds| seconds.is_finite() && *seconds >= 0.0),
        resets_at_ms,
    ) {
        (Some(seconds), _) => {
            now_ms.saturating_add((seconds * 1000.0).ceil().min(i64::MAX as f64) as i64)
        }
        (None, Some(reset)) => i64::try_from(reset).unwrap_or(i64::MAX),
        (None, None) => now_ms.saturating_add(DEFAULT_WAIT_MS),
    };
    named.clamp(
        now_ms.saturating_add(MIN_WAIT_MS),
        now_ms.saturating_add(MAX_WAIT_MS),
    )
}

/// What a session keeps while its summaries wait for an account. It lives in
/// memory only: after a restart the wait is forgotten, and the next trigger
/// tries once and gets a fresh answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub refusal: AccountWait,
    /// An admitted run supersedes the sign-in indication. The scheduler may
    /// still need the old refusal to bound further emergency attempts.
    pub retried: bool,
    /// A run skipped because of this wait has been logged.
    pub skip_logged: bool,
    /// The newest message when a run last started inside this wait at
    /// emergency usage. Another such run needs newer history, so a session
    /// whose turns cannot proceed does not ask again on every pass.
    pub emergency_at: Option<String>,
}

impl Waiting {
    pub fn new(refusal: AccountWait, emergency_at: Option<String>) -> Self {
        Self {
            refusal,
            retried: false,
            skip_logged: false,
            emergency_at,
        }
    }

    pub fn holds(&self, now_ms: i64) -> bool {
        now_ms < self.refusal.until_ms
    }
}

#[cfg(any(test, feature = "test-support"))]
tokio::task_local! {
    pub static TEST_NOW_MS: i64;
    pub static TEST_CLOCK: (i64, tokio::time::Instant);
}

/// The wall clock in milliseconds since the Unix epoch, the clock the
/// runner's reset times use.
pub fn now_ms() -> i64 {
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(now) = TEST_NOW_MS.try_with(|now| *now) {
        return now;
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Ok(now) =
        TEST_CLOCK.try_with(|(epoch, start)| epoch + start.elapsed().as_millis() as i64)
    {
        return now;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
#[path = "account_wait_vectors_tests.rs"]
mod vectors_tests;
