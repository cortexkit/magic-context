use super::*;
use crate::summary::account_wait::{Party, SpendHold};

const DELAYS_MINUTES: [i64; 6] = [1, 5, 15, 30, 60, 60];
const BUDGET_MS: i64 = 24 * 60 * 60_000;
/// How often in a row a run that a restart cut off is repeated at once. After
/// that the usual delays apply, in case the summary itself ends the program.
const CUT_OFF_REPEATS: u8 = 2;

/// Saved with the current target. The target's JSON stays unchanged because
/// command previews hash it and older builds use it to find the last message
/// the wrap-up set out to summarize.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Retry {
    tries: u8,
    next: Option<Deadline>,
    stopped: bool,
    #[serde(default)]
    expires_ms: Option<i64>,
    #[serde(default)]
    waits: u8,
    #[serde(default)]
    publication_checks: u8,
    #[serde(default)]
    wait: Option<(Party, i64)>,
    /// The spending limit behind `wait`. Left out while there is none, so a
    /// state without it keeps its bytes; an older build ignores the member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spend_limit: Option<SpendHold>,
    /// A run has started and nothing says yet how it ended. When a new
    /// process finds this, a restart cut the run off. This member and the
    /// next one are left out while they say nothing, as `spend_limit` is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    under_way: bool,
    /// The run under way was started by this process.
    #[serde(skip)]
    started_here: bool,
    /// The run under way took a place among the tries. It gives the place back
    /// when it turns out that no model worked on it, also after a restart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    charged: bool,
    /// How many runs in a row a restart cut off.
    #[serde(default, skip_serializing_if = "none")]
    cut_off: u8,
}

fn none(count: &u8) -> bool {
    *count == 0
}

/// How a try to go on with a wrap-up that a restart interrupted ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Resumed {
    /// It goes on, or nothing is left to do for it.
    Settled,
    /// It waits for an account or for a free place until this time.
    WaitsUntil(i64),
    /// Its chat can't be read from the runner yet.
    Unreadable,
}

#[derive(Clone, Copy)]
pub(crate) struct PauseDetails {
    pub(crate) tries: u8,
    pub(crate) next_ms: Option<i64>,
    pub(crate) stopped: bool,
    pub(crate) expires_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Deadline {
    pub(crate) at_ms: i64,
    cause: Cause,
    #[serde(default)]
    delay_ends_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cause {
    Failure,
    Empty,
    Restored,
    Waiting(Party),
    NumbersFloor,
    Publication,
}

impl Cause {
    fn name(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::Empty => "empty",
            Self::Restored => "restored",
            Self::Waiting(Party::Account) => "account",
            Self::Waiting(Party::Person) => "person",
            Self::Waiting(Party::Capacity) => "capacity",
            Self::NumbersFloor => "numbers_floor",
            Self::Publication => "publication",
        }
    }
}

impl Retry {
    pub(super) fn new(now: i64) -> Self {
        Self {
            expires_ms: Some(now.saturating_add(BUDGET_MS)),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn arm_fixture(&mut self, now: i64) {
        self.expires_ms = Some(now.saturating_add(BUDGET_MS));
        self.arm_model(now, Cause::Failure);
    }
    pub(crate) fn stop(&mut self) {
        self.next = None;
        self.stopped = true;
    }

    pub(crate) fn next(&self) -> Option<Deadline> {
        self.next
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped
    }

    pub(crate) fn waiting(&self) -> Option<(Party, i64)> {
        self.wait.or_else(|| match self.next? {
            Deadline {
                at_ms,
                cause: Cause::Waiting(party),
                ..
            } => Some((party, at_ms)),
            _ => None,
        })
    }

    /// The spending limit behind [`Self::waiting`], if that is its cause.
    pub(super) fn spend_limit(&self) -> Option<SpendHold> {
        self.spend_limit
    }

    fn set_wait(&mut self, wait: Option<(Party, i64)>, spend_limit: Option<SpendHold>) {
        // A payer gate, not a wrap-up deadline, owns an indefinite wait.
        let wait = wait.filter(|(_, until)| *until != i64::MAX);
        self.wait = wait;
        self.spend_limit = spend_limit;
    }

    fn paused(&self, now: i64) -> bool {
        self.stopped
            || self.tries > 0
            || self.next.is_some()
            || self.expires_ms.is_none_or(|expires| now >= expires)
    }

    /// Keep the prompt steady through brief retries. A longer or indefinite
    /// pause lets the person use the summaries that have already landed.
    pub(super) fn releases_history(&self, now: i64) -> bool {
        if !self.open(now) || (self.spent() && self.next.is_none()) {
            return true;
        }
        self.next
            .filter(|next| next.at_ms > now)
            .is_some_and(|next| {
                matches!(next.cause, Cause::Waiting(_))
                    || next.at_ms.saturating_sub(now) >= 10 * 60_000
            })
    }

    pub(crate) fn pause_details(&self, now: i64) -> Option<PauseDetails> {
        self.paused(now).then(|| PauseDetails {
            tries: self.tries,
            next_ms: self.next.map(|next| next.at_ms),
            stopped: self.stopped,
            expires_ms: self.expires_ms,
        })
    }

    pub(crate) fn next_attempt(&self, now: i64) -> Option<i64> {
        self.next
            .filter(|next| {
                now < next.at_ms && self.expires_ms.is_none_or(|expires| next.at_ms < expires)
            })
            .map(|next| next.at_ms)
    }

    /// Whether the run under way took a place among the tries.
    pub(super) fn charged(&self) -> bool {
        self.under_way && self.charged
    }

    pub(super) fn charge(&mut self) {
        self.charged = true;
    }

    pub(super) fn started(&mut self, ordinary: bool) {
        self.under_way = true;
        self.started_here = true;
        self.charged = false;
        self.next = None;
        self.set_wait(None, None);
        if ordinary {
            self.stopped = false;
        }
    }

    pub(super) fn published(&mut self, now: i64) {
        self.ended();
        self.tries = 0;
        self.waits = 0;
        self.publication_checks = 0;
        self.set_wait(None, None);
        self.next = None;
        if let Some(expires) = &mut self.expires_ms {
            *expires = (*expires).max(now.saturating_add(BUDGET_MS));
        }
    }

    fn ended(&mut self) {
        self.under_way = false;
        self.charged = false;
        self.cut_off = 0;
    }

    /// Let the run that a restart cut off be made again now. It keeps its
    /// place among the tries, because the model may have worked on it.
    fn repeat_cut_off(&mut self, now: i64) -> bool {
        if self.started_here || !std::mem::take(&mut self.under_way) {
            return false;
        }
        if self.cut_off >= CUT_OFF_REPEATS || self.spent() {
            return false;
        }
        self.cut_off += 1;
        self.next = Some(Deadline {
            at_ms: now,
            cause: Cause::Restored,
            delay_ends_ms: Some(now),
        });
        true
    }

    /// Whether the timer decides when the next run starts, if any does: after
    /// a run that a restart cut off, with a time set, or once the tries or the
    /// time of the wrap-up are used up.
    fn timed(&self, now: i64) -> bool {
        self.under_way
            || self.next.is_some()
            || self.spent()
            || self.expires_ms.is_some_and(|expires| now >= expires)
    }

    fn spent(&self) -> bool {
        usize::from(self.tries) >= DELAYS_MINUTES.len()
    }

    /// Whether another timed try may still be armed.
    pub(super) fn has_tries(&self, now: i64) -> bool {
        self.open(now) && !self.spent()
    }

    fn open(&self, now: i64) -> bool {
        !self.stopped && self.expires_ms.is_some_and(|expires| now < expires)
    }

    fn arm(&mut self, now: i64, delay_index: u8, cause: Cause, floor: Option<i64>) {
        let Some(expires) = self.expires_ms.filter(|_| self.open(now)) else {
            return;
        };
        let delay = DELAYS_MINUTES[usize::from(delay_index).min(DELAYS_MINUTES.len() - 1)];
        let delay_ends_ms = now.saturating_add(delay * 60_000);
        let at_ms = delay_ends_ms.max(floor.unwrap_or(now)).min(expires);
        self.next = Some(Deadline {
            at_ms,
            cause,
            delay_ends_ms: Some(delay_ends_ms),
        });
    }

    fn arm_model(&mut self, now: i64, cause: Cause) {
        if self.spent() {
            tracing::info!(
                try_number = self.tries,
                cause = cause.name(),
                "ck-mc: wrap-up retry tries spent"
            );
            return;
        }
        let delay = if matches!(cause, Cause::Waiting(_)) {
            self.waits
        } else {
            self.tries
        };
        self.arm(now, delay, cause, self.wait.map(|(_, until)| until));
    }
}

/// A failed run or a quiet wrap-up retry may hold the next attempt.
pub(crate) fn paused(failure_hold: bool, retry: Option<&Retry>, now: i64) -> bool {
    failure_hold || retry.is_some_and(|retry| retry.paused(now))
}

impl Session {
    pub(crate) fn wrapup_retry_deadline(&self) -> Option<Deadline> {
        self.summary_way().available().then_some(())?;
        if !self.has_pending_publication() && self.own_app_wait_is_lasting() {
            return None;
        }
        self.wrapup_timer_ready.then_some(())?;
        // No timer while a run is in flight. A sent run clears the deadline
        // when it starts; a followed run leaves it as the restart left it
        // until it ends, so it is not offered while one runs.
        self.following_restart.is_none().then_some(())?;
        self.wrapup_retry.as_ref()?.next()
    }

    /// Why a saved wrap-up did not go on after a restart. The retry timer
    /// starts only once the chat was read, so until then the caller has to try
    /// again.
    pub(crate) fn wrapup_left_waiting(&self, now: i64) -> Resumed {
        use super::wrapup_switch::SwitchWrapupRefusal as Why;
        let retry = self
            .wrapup_target
            .as_ref()
            .and(self.wrapup_retry.as_ref())
            .filter(|retry| retry.open(now));
        let Some(retry) = retry else {
            return Resumed::Settled;
        };
        if self.account_wait.is_none() {
            match retry.waiting() {
                // Time doesn't end a wait for a person.
                Some((Party::Person, _)) => return Resumed::Settled,
                Some((_, until)) if now < until => return Resumed::WaitsUntil(until),
                _ => {}
            }
        }
        match self.switch_unmanaged() {
            Some(Why::IndexNotReady | Why::ViewUnknown | Why::ViewPending) => Resumed::Unreadable,
            _ => Resumed::Settled,
        }
    }

    /// The text of the chat's memory pack isn't there yet: come back for it as
    /// long as the wrap-up may still go on. Until then the timer rests, too.
    pub(crate) fn wrapup_without_pack(&mut self, now: i64) -> Resumed {
        self.wrapup_timer_ready = false;
        match &self.wrapup_retry {
            Some(retry) if retry.open(now) => Resumed::Unreadable,
            _ => Resumed::Settled,
        }
    }

    /// The next run of a wrap-up that a start brings back, unless that is the
    /// timer's ([`Self::restore_wrapup_retry_schedule`]), which counts tries.
    pub(crate) fn resumed_wrapup_summary(
        &mut self,
        settings: &Settings,
        now: i64,
    ) -> Option<run::Request> {
        if self.wrapup_retry.as_ref().is_some_and(|it| it.timed(now)) {
            return None;
        }
        self.pending_wrapup_summary(settings)
    }

    pub(crate) fn stop_wrapup_retry(&mut self) {
        if self.wrapup_target.is_some() {
            self.wrapup_retry.get_or_insert_default().stop();
            self.wrapup_waiting_history(crate::summary::account_wait::now_ms());
        }
    }

    pub(crate) fn restore_wrapup_retry_schedule(&mut self, now: i64) {
        if self.wrapup_target.is_none() || !self.wrapup_timer_ready || self.summarizing {
            return;
        }
        let publication = self.has_pending_publication();
        let app_held = !publication && self.own_app_wait_is_lasting();
        let wait = self.summarizer_wait();
        let spend_limit = self.spend_limit_hold();
        // Once every summary is written, only the view is left to hand over.
        let summary_missing = !self.wrapup_handover_pending();
        let payer_paused = self.payer_pauses_wrapup(now);
        let Some(retry) = &mut self.wrapup_retry else {
            return;
        };
        if app_held || payer_paused || !retry.open(now) {
            retry.next = None;
        } else if retry.next.is_none() {
            if publication {
                retry.arm(now, retry.publication_checks, Cause::Publication, None);
            } else if summary_missing && retry.repeat_cut_off(now) {
                tracing::info!(
                    session = %self.key.session,
                    "ck-mc: a restart cut off a run of the wrap-up; it is made again now"
                );
            } else if !retry.spent() {
                retry.set_wait(wait, spend_limit);
                let cause = wait.map_or(Cause::Restored, |(party, _)| Cause::Waiting(party));
                retry.arm_model(now, cause);
            }
        }
    }

    /// A summary run that was already in flight may have kept a newly
    /// accepted wrap-up from starting. If it did not publish, the current target still needs a
    /// wake-up. An account refusal that prevented a model run gives back the
    /// retry slot charged at the deadline.
    pub(super) fn wrapup_without_publication(&mut self, now: i64, cause: Cause) {
        if self.wrapup_target.is_none() {
            return;
        }
        let wait = self.summarizer_wait();
        let spend_limit = self.spend_limit_hold();
        let payer_paused = self.payer_pauses_wrapup(now);
        let app_held = self.own_app_wait_is_lasting();
        let Some(retry) = &mut self.wrapup_retry else {
            return;
        };
        let charged = retry.charged;
        retry.ended();
        if retry.stopped {
            return;
        }
        retry.publication_checks = 0;
        if matches!(cause, Cause::Waiting(_)) {
            // Only the result of this firing can prove that no model ran.
            // An account hold that postponed it is not evidence of that.
            if charged {
                retry.tries = retry.tries.saturating_sub(1);
                retry.waits = retry.waits.saturating_add(1);
            }
        } else {
            retry.waits = 0;
        }
        retry.set_wait(wait, spend_limit);
        if app_held {
            retry.next = None;
        } else if !payer_paused && (!retry.spent() || charged) {
            retry.arm_model(now, cause);
        }
        self.wrapup_waiting_history(now);
    }

    pub(super) fn payer_pauses_wrapup(&self, now: i64) -> bool {
        !self.wrapup_may_pass_lost_gate()
            && !matches!(
                self.payer_gate(),
                Some(crate::summary::payer::Gate::Timed { .. })
            )
            && self.payer_blocks(now)
    }

    pub(super) fn move_wrapup_deadline_to_wait(&mut self) {
        if self.summarizing || self.has_pending_publication() {
            return;
        }
        let wait = self.summarizer_wait();
        let spend_limit = self.spend_limit_hold();
        let app_held = self.own_app_wait_is_lasting();
        if let Some(retry) = &mut self.wrapup_retry {
            retry.set_wait(wait, spend_limit);
            if app_held {
                retry.next = None;
                return;
            }
            if let (Some(next), Some((_, until)), Some(expires)) =
                (&mut retry.next, wait, retry.expires_ms)
            {
                next.at_ms = next
                    .delay_ends_ms
                    .unwrap_or(next.at_ms)
                    .max(until)
                    .min(expires);
            }
        }
    }

    /// The route floor can move only on a live wrap-up's wait for that exact
    /// refusal. Its independent backoff still holds even on an ordinary
    /// notice, and the retry budget and its expiry are unchanged.
    pub(super) fn wrapup_route_floor(&self, now: i64, until: i64) -> Option<i64> {
        let retry = self.wrapup_retry.as_ref()?;
        let next = retry.next?;
        let delay_ends = next.delay_ends_ms?;
        let expires = retry.expires_ms?;
        let floor = now.max(delay_ends);
        (self.wrapup_timer_ready
            && retry.open(now)
            && !retry.spent()
            && retry.wait == Some((Party::Capacity, until))
            && next.cause == Cause::Waiting(Party::Capacity)
            && floor < next.at_ms
            && next.at_ms == delay_ends.max(until).min(expires))
        .then_some(floor)
    }

    fn take_retry(&mut self, deadline: Deadline, now: i64) -> bool {
        let Some(retry) = self.wrapup_retry.as_mut() else {
            return false;
        };
        if retry.next != Some(deadline) || now < deadline.at_ms {
            return false;
        }
        // Consume a matching due deadline even when something else is in
        // flight. The next eligible job, not this old time, will rearm it.
        retry.next = None;
        retry.open(now) && self.wrapup_target.is_some()
    }

    pub(crate) fn fire_wrapup_publication_retry(&mut self, deadline: Deadline, now: i64) -> bool {
        if !self.has_pending_publication() || !self.take_retry(deadline, now) || self.summarizing {
            return false;
        }
        let retry = self.wrapup_retry.as_mut().expect("consumed a retry");
        retry.publication_checks = retry.publication_checks.saturating_add(1);
        true
    }

    pub(crate) fn fire_wrapup_retry(
        &mut self,
        settings: &Settings,
        deadline: Deadline,
        now: i64,
    ) -> Option<run::Request> {
        if !self.take_retry(deadline, now) || self.summarizing || self.has_pending_publication() {
            return None;
        }
        if self.placement_hold_until(now).is_some()
            || self
                .account_wait
                .as_ref()
                .is_some_and(|wait| wait.holds(now))
        {
            self.restore_wrapup_retry_schedule(now);
            return None;
        }
        let numbers_due = self.short_of_numbers_floor();
        let retry = self.wrapup_retry.as_mut().expect("armed retry");
        if retry.spent() {
            return None;
        }
        retry.tries += 1;
        if numbers_due {
            retry.arm_model(now, Cause::NumbersFloor);
            return None;
        }
        let try_number = retry.tries;
        let request = self
            .command_managed()
            .then(|| self.wrapup_summary_due_at(settings, Some(now)))
            .flatten()?;
        if let Some(retry) = &mut self.wrapup_retry {
            retry.charge();
        }
        tracing::info!(
            try_number,
            cause = deadline.cause.name(),
            "ck-mc: wrap-up retry started"
        );
        Some(request)
    }
}

#[cfg(test)]
mod personal_guard_tests {
    use super::*;
    use crate::summary::account_wait::{AccountWait, SendKind, Waiting};

    #[test]
    fn personal_guard_closed_app_suppresses_an_armed_wrapup_timer() {
        let dir = tempfile::tempdir().unwrap();
        let route = crate::personal::tests::route(
            dir.path(),
            "wrapup",
            true,
            subc_protocol::scope::ScopeKind::Head,
        );
        let mut chat = Session::new(
            &route,
            &crate::personal::tests::head_setup(),
            Features::NONE,
            None,
        );
        chat.chat_scope = route.chat_scope.as_deref().cloned();
        let mut retry = Retry::new(1_800_000_000_000);
        retry.arm_fixture(1_800_000_000_000);
        let deadline = retry.next().unwrap();
        chat.wrapup_retry = Some(retry);
        chat.wrapup_timer_ready = true;
        assert_eq!(chat.wrapup_retry_deadline(), Some(deadline));

        // Keep an armed retry in the fixture; the app-closed wait alone must hide it.
        let wait = AccountWait::own_app_wait(
            "opencode2",
            "app_closed",
            "the app is closed",
            None,
            SendKind::TurnOne,
            1_800_000_000_000,
        )
        .unwrap();
        chat.account_wait = Some(Waiting::new(wait, None));
        assert_eq!(
            chat.wrapup_retry_deadline(),
            None,
            "a closed app must not get a wrap-up timer"
        );
        assert!(chat.release_own_app_wait(false));
        assert_eq!(chat.wrapup_retry_deadline(), Some(deadline));
    }
}
