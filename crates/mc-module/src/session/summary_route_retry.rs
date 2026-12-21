use super::{QuietCarry, Session};
use crate::pass::Settings;
use crate::summary::{account_wait, run};

/// A routing wait's identity, mirrored in the live worker slot for dispatch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Wait {
    refused_at_ms: i64,
    until_ms: i64,
    wrapup_deadline: Option<super::wrapup_retry::Deadline>,
}

impl Wait {
    pub(crate) fn matches_hint(self, observed_at_ms: i64, now: i64) -> bool {
        // Equal stamps cannot tell whether the refusal preceded receipt.
        self.refused_at_ms < observed_at_ms && observed_at_ms <= now && now < self.until_ms
    }
}

impl QuietCarry {
    pub(crate) fn summary_route_wait(&self, now: i64) -> Option<Wait> {
        self.0.summary_route_wait(now)
    }
}

impl Session {
    pub(crate) fn summary_route_wait(&self, now: i64) -> Option<Wait> {
        let waiting = self.account_wait.as_ref()?;
        if waiting.refusal.cause != account_wait::Cause::InitialRouteUnavailable
            || waiting.retried
            || !self.features.summarizer
            || !self.compacting()
            || self.suspended
            || !self.index_ready
            || self.latest_unknown
            || self.transcript_behind.is_some()
            || self.summarizing
            || self.has_pending_publication()
        {
            return None;
        }
        let until_ms = waiting.refusal.until_ms;
        if self.wrapup_target.is_some() {
            self.wrapup_route_floor(now, until_ms)?;
        }
        Some(Wait {
            refused_at_ms: waiting.refusal.at_ms,
            until_ms,
            wrapup_deadline: self.wrapup_retry_deadline(),
        })
    }

    /// A stop leaves the ordinary retry floor intact, but a routing hint
    /// can no longer wake the wait that the person stopped. True if the
    /// stopped attempt's result may still arrive at the worker.
    pub(crate) fn stop_summary_route_retry(&mut self) -> bool {
        if let Some(waiting) = &mut self.account_wait {
            waiting.refusal.disable_route_change_retry();
        }
        self.summarizing
    }

    /// Re-evaluate the blocked turn one through its ordinary scheduler. A
    /// wrap-up uses its existing timer instead; only its routing floor moves.
    /// `Some(None)` leaves a changed wrap-up schedule to save.
    pub(crate) fn retry_summary_route(
        &mut self,
        settings: &Settings,
        expected: Wait,
        observed_at_ms: i64,
        now: i64,
    ) -> Option<Option<run::Request>> {
        if !expected.matches_hint(observed_at_ms, now)
            || self.summary_route_wait(now) != Some(expected)
        {
            return None;
        }
        if self.wrapup_target.is_some() {
            let floor = self.wrapup_route_floor(now, expected.until_ms)?;
            let wait = &mut self.account_wait.as_mut()?.refusal;
            wait.until_ms = floor;
            wait.disable_route_change_retry();
            self.move_wrapup_deadline_to_wait();
            return Some(None);
        }

        // If the original work is no longer due, keep its wait for the next
        // ordinary notice, rather than lifting it for work not yet waiting.
        self.account_wait.as_mut()?.refusal.until_ms = now;
        let request = self.summary_due(settings);
        if let Some(waiting) = &mut self.account_wait {
            waiting.refusal.until_ms = expected.until_ms;
        }
        request.map(Some)
    }
}
