use std::time::Duration;

use mc_share::Activity;

use crate::replica::live::{retry_after, round_retry, Refusal};

pub(super) const HOUR: Duration = Duration::from_secs(3600);
pub(super) const LOCAL_DELAY: Duration = Duration::from_secs(1);
pub(super) const MAX_DB_PAUSE: Duration = Duration::from_millis(50);
const BLOCKED_RECHECK: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Wait {
    /// Continue the same burst, giving chat writers time to take their turn.
    Continue(Duration),
    /// Any kind of activity can start a new burst.
    Ready(Duration),
    /// Only external changes, not writes in our own store, can interrupt this.
    Held(Duration),
}

#[derive(Default)]
pub(super) struct Backoff {
    refused: u32,
    failed: u32,
    exports_refused: u32,
}

impl Backoff {
    pub(super) fn refused(&mut self, reason: &Refusal, random: u128) -> Duration {
        let base = retry_after(reason, self.refused);
        if !matches!(reason, Refusal::NoBox(_)) {
            self.refused = self.refused.saturating_add(1);
        }
        jitter(base, random)
    }

    pub(super) fn connected(&mut self) {
        self.refused = 0;
    }

    pub(super) fn sent(&mut self) {
        self.exports_refused = 0;
    }

    pub(super) fn export_refused(&mut self, random: impl FnOnce() -> u128) -> Option<Duration> {
        let previous = self.exports_refused;
        self.exports_refused = previous.saturating_add(1);
        // A successful dial doesn't show that the export now lets out what the store selects.
        previous.checked_sub(1).map(|attempt| {
            jitter(
                retry_after(&Refusal::Failed(String::new()), attempt),
                random(),
            )
        })
    }

    pub(super) fn next(&mut self, activity: Activity, now_ms: i64, db: Duration) -> Wait {
        if activity != Activity::Retry {
            self.failed = 0;
        }
        match activity {
            Activity::Progress => Wait::Continue(db.min(MAX_DB_PAUSE)),
            Activity::Idle => Wait::Ready(HOUR),
            Activity::WaitUntil(ms) => Wait::Ready(Duration::from_millis(
                ms.saturating_sub(now_ms).max(0) as u64,
            )),
            Activity::Retry => {
                self.failed = self.failed.saturating_add(1);
                Wait::Held(round_retry(self.failed))
            }
            Activity::Blocked => Wait::Held(BLOCKED_RECHECK),
        }
    }
}

fn jitter(base: Duration, random: u128) -> Duration {
    let half_ms = base.as_millis() / 2;
    base + Duration::from_millis((random % (half_ms + 1)) as u64)
}
