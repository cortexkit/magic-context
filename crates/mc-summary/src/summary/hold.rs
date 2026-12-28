//! What stops every model alike for a while, so that no other one is asked
//! and no failure is counted.

use cortexkit_role_budget::{SPENDING_UNSETTLED, SPEND_CHECK_UNAVAILABLE};
use cortexkit_role_llm_runner::run::{states, RunError, RunResult};

use super::account_wait::{AccountWait, SendKind, UNTRUSTED_LIST_WAIT};
use super::run::{backoff, runner_wait, CATALOG_WITHDRAWN, MAX_RETRIES};

/// The runner could not read the newly trusted list yet.
const MODEL_LIST_REFRESH_FAILED: &str = "model_list_refresh_failed";
/// The run was prepared under a different list than the currently trusted one.
const MODEL_LIST_REPLACED: &str = "model_list_replaced";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hold {
    /// The model list can't be trusted at the moment.
    Catalog,
    /// The person set a spending limit, and for a minute nobody could check
    /// it, because the Spending Tracker is away.
    SpendCheck,
    /// The person set a spending limit, and for half a minute the Spending
    /// Tracker had not added up what was spent before.
    Unsettled,
}

impl Hold {
    pub(crate) fn of(code: &str) -> Option<Self> {
        match code {
            CATALOG_WITHDRAWN => Some(Self::Catalog),
            SPEND_CHECK_UNAVAILABLE => Some(Self::SpendCheck),
            SPENDING_UNSETTLED => Some(Self::Unsettled),
            _ => None,
        }
    }

    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Catalog => CATALOG_WITHDRAWN,
            Self::SpendCheck => SPEND_CHECK_UNAVAILABLE,
            Self::Unsettled => SPENDING_UNSETTLED,
        }
    }

    pub(super) fn wait(self, cause: Option<&str>, send: SendKind) -> AccountWait {
        let delay = match (self, cause) {
            // A verified replacement may be usable on the next send. An unverified
            // list can stay untrusted for hours, also when the cause is missing
            // or one we don't recognize.
            (Self::Catalog, Some(MODEL_LIST_REFRESH_FAILED | MODEL_LIST_REPLACED)) => {
                backoff(MAX_RETRIES - 1)
            }
            // A runner has asked the tracker for up to a minute before it
            // gives up.
            _ => UNTRUSTED_LIST_WAIT,
        };
        runner_wait(self.code(), send, delay)
    }

    /// The error of a run that had worked already when the hold ended it.
    pub(super) fn cut_short(self) -> &'static str {
        match self {
            Self::Catalog => "the model catalog was withdrawn before the run could continue",
            Self::SpendCheck => {
                "the spending limits could not be checked before the run could continue"
            }
            Self::Unsettled => "earlier spending was not added up before the run could continue",
        }
    }

    /// The hold that ended `run`, with its error.
    pub(super) fn ended(run: &RunResult) -> Option<(Self, &RunError)> {
        let error = run.error.as_ref().filter(|_| run.state == states::ERROR)?;
        Some((Self::of(&error.provider_code)?, error))
    }
}
