use crate::session::wrapup_retry::Deadline;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// A mock opt-in clock follows the session worker and its summary child so
/// routing refusals and retry decisions agree on the same virtual epoch.
#[cfg(test)]
pub(super) fn inherit_clock<F: Future>(work: F) -> impl Future<Output = F::Output> {
    use crate::summary::account_wait::TEST_CLOCK;
    let clock = TEST_CLOCK.try_with(|clock| *clock).ok();
    async move {
        if let Some(clock) = clock {
            TEST_CLOCK.scope(clock, work).await
        } else {
            work.await
        }
    }
}

#[cfg(not(test))]
pub(super) fn inherit_clock<F: Future>(work: F) -> F {
    work
}

/// A deadline stays noted after it yields a job: a move may park that job,
/// but the session must not queue another for the same retry while it waits.
#[derive(Default)]
pub(super) struct Timer {
    observed: Option<Deadline>,
    sleep_until: Option<Instant>,
}

impl Timer {
    pub(super) fn delivered(&mut self) {
        self.observed = None;
        self.sleep_until = None;
    }

    pub(super) fn set(&mut self, deadline: Option<Deadline>) {
        if self.observed != deadline {
            self.observed = deadline;
            self.sleep_until = deadline.map(|deadline| {
                let millis = deadline
                    .at_ms
                    .saturating_sub(crate::summary::account_wait::now_ms())
                    .max(0) as u64;
                Instant::now() + Duration::from_millis(millis)
            });
        }
    }

    pub(super) async fn next(&mut self) -> Deadline {
        if let Some(at) = self.sleep_until {
            tokio::time::sleep_until(at).await;
            self.sleep_until = None;
            self.observed.expect("an armed wrap-up retry")
        } else {
            std::future::pending().await
        }
    }
}
