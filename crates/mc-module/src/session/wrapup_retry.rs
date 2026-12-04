use super::*;
use crate::summary::account_wait::Party;

const DELAYS_MINUTES: [i64; 6] = [1, 5, 15, 30, 60, 60];

/// Saved with the current target. The target's JSON stays unchanged because
/// command previews hash it and older builds use it to find the last message
/// the wrap-up set out to summarize.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Retry {
    tries: u8,
    next: Option<Deadline>,
    stopped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Deadline {
    pub(crate) at_ms: i64,
    cause: Cause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cause {
    Failure,
    Empty,
    Restored,
    Waiting(Party),
    NumbersFloor,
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
        }
    }
}

impl Retry {
    #[cfg(test)]
    pub(crate) fn arm_fixture(&mut self, now: i64) {
        self.backoff(now, Cause::Failure);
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
        match self.next? {
            Deadline {
                at_ms,
                cause: Cause::Waiting(party),
            } => Some((party, at_ms)),
            _ => None,
        }
    }

    pub(crate) fn paused(&self) -> bool {
        self.stopped || self.tries > 0 || self.next.is_some()
    }

    pub(super) fn started(&mut self, ordinary: bool) {
        self.next = None;
        if ordinary {
            self.stopped = false;
        }
    }

    pub(super) fn published(&mut self) {
        self.tries = 0;
        self.next = None;
    }

    fn backoff(&mut self, now: i64, cause: Cause) {
        self.next = DELAYS_MINUTES
            .get(usize::from(self.tries))
            .map(|minutes| Deadline {
                at_ms: now.saturating_add(minutes * 60_000),
                cause,
            });
        if self.next.is_none() {
            tracing::info!(
                try_number = self.tries,
                cause = cause.name(),
                "ck-mc: wrap-up retry tries spent"
            );
        }
    }
}

impl Session {
    pub(crate) fn wrapup_retry_deadline(&self) -> Option<Deadline> {
        self.wrapup_retry.as_ref()?.next()
    }

    pub(crate) fn stop_wrapup_retry(&mut self) {
        if self.wrapup_target.is_some() {
            self.wrapup_retry.get_or_insert_default().stop();
        }
    }

    pub(crate) fn restore_wrapup_retry_schedule(&mut self, now: i64) {
        if self.wrapup_target.is_none() || self.summarizing || self.has_pending_publication() {
            return;
        }
        let retry = self.wrapup_retry.get_or_insert_default();
        if !retry.stopped && retry.next.is_none() && usize::from(retry.tries) < DELAYS_MINUTES.len()
        {
            if let Some(wait) = self.account_wait.as_ref().filter(|wait| wait.holds(now)) {
                retry.next = Some(Deadline {
                    at_ms: wait.refusal.until_ms,
                    cause: Cause::Waiting(wait.refusal.party()),
                });
            } else {
                retry.backoff(now, Cause::Restored);
            }
        }
    }

    /// An older child may have prevented a newly accepted wrap-up from
    /// starting. If it did not publish, the current target still needs a
    /// wake-up. An account refusal that prevented a model run gives back the
    /// retry slot charged at the deadline.
    pub(super) fn wrapup_without_publication(&mut self, now: i64, cause: Cause) {
        if self.wrapup_target.is_none() {
            return;
        }
        let retry = self.wrapup_retry.get_or_insert_default();
        if retry.stopped {
            return;
        }
        if matches!(cause, Cause::Waiting(_)) && self.wrapup_charged_retry {
            retry.tries = retry.tries.saturating_sub(1);
        }
        let open = usize::from(retry.tries) < DELAYS_MINUTES.len();
        if let Some(wait) = self
            .account_wait
            .as_ref()
            .filter(|wait| open && wait.holds(now))
        {
            retry.next = Some(Deadline {
                at_ms: wait.refusal.until_ms,
                cause: Cause::Waiting(wait.refusal.party()),
            });
        } else if open || self.wrapup_charged_retry {
            retry.backoff(now, cause);
        }
        self.wrapup_charged_retry = false;
    }

    pub(super) fn move_wrapup_deadline_to_wait(&mut self) {
        if self.summarizing || self.has_pending_publication() {
            return;
        }
        if let (Some(retry), Some(wait)) = (&mut self.wrapup_retry, &self.account_wait) {
            if retry.next.is_some() {
                retry.next = Some(Deadline {
                    at_ms: wait.refusal.until_ms,
                    cause: Cause::Waiting(wait.refusal.party()),
                });
            }
        }
    }

    pub(crate) fn fire_wrapup_retry(
        &mut self,
        settings: &Settings,
        deadline: Deadline,
        now: i64,
    ) -> Option<run::Request> {
        if self.summarizing || self.has_pending_publication() {
            return None;
        }
        let retry = self.wrapup_retry.as_mut()?;
        if retry.stopped || retry.next != Some(deadline) || now < deadline.at_ms {
            return None;
        }
        retry.next = None;
        self.wrapup_target.as_ref()?;
        if let Some(wait) = self.account_wait.as_ref().filter(|wait| wait.holds(now)) {
            retry.next = Some(Deadline {
                at_ms: wait.refusal.until_ms,
                cause: Cause::Waiting(wait.refusal.party()),
            });
            return None;
        }
        let numbers_due = self.short_of_numbers_floor();
        let charged = numbers_due || !matches!(deadline.cause, Cause::Waiting(_));
        let retry = self.wrapup_retry.as_mut().expect("armed retry");
        if charged {
            if usize::from(retry.tries) >= DELAYS_MINUTES.len() {
                return None;
            }
            retry.tries += 1;
        }
        if numbers_due {
            retry.backoff(now, Cause::NumbersFloor);
            return None;
        }
        let try_number = retry.tries;
        let request = self
            .command_managed()
            .then(|| self.wrapup_summary_due_at(settings, Some(now)))
            .flatten()?;
        self.wrapup_charged_retry = charged;
        tracing::info!(
            try_number,
            cause = deadline.cause.name(),
            "ck-mc: wrap-up retry started"
        );
        Some(request)
    }
}
