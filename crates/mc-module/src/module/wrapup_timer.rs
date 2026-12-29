use crate::session::wrapup_retry::Deadline;
use std::future::Future;
use std::time::Duration;

/// The longest the timer sleeps before it reads the wall clock again.
/// Tokio's clock stands still while the computer sleeps, so one sleep over
/// the whole wait would end late by as long as the computer slept.
const CLOCK_CHECK: Duration = Duration::from_secs(60);

/// A test that installs a mock clock gets it in the session worker and in the
/// summary task the worker starts, so routing refusals and retry decisions
/// read the same time.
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
    waiting: Option<Deadline>,
}

impl Timer {
    pub(super) fn delivered(&mut self) {
        self.observed = None;
        self.waiting = None;
    }

    pub(super) fn set(&mut self, deadline: Option<Deadline>) {
        if self.observed != deadline {
            self.observed = deadline;
            self.waiting = deadline;
        }
    }

    /// The armed deadline, once the wall clock reaches it. Dropping the
    /// wait loses nothing: the next call goes on with the same deadline.
    pub(super) async fn next(&mut self) -> Deadline {
        let Some(deadline) = self.waiting else {
            return std::future::pending().await;
        };
        loop {
            let left = deadline
                .at_ms
                .saturating_sub(crate::summary::account_wait::now_ms());
            if left <= 0 {
                self.waiting = None;
                return deadline;
            }
            tokio::time::sleep(CLOCK_CHECK.min(Duration::from_millis(left as u64))).await;
        }
    }
}

#[cfg(test)]
mod computer_sleep_tests {
    use super::*;
    use crate::session::wrapup_retry::Retry;
    use crate::summary::account_wait::TEST_NOW_MS;
    use std::cell::Cell;

    const START: i64 = 1_800_000_000_000;
    const EIGHT_HOURS: i64 = 8 * 60 * 60_000;

    /// The timer's next deadline within `limit` of tokio's clock, while the
    /// wall clock reads `wall`, which only the test moves.
    async fn next_within(timer: &mut Timer, wall: &Cell<i64>, limit: Duration) -> Option<Deadline> {
        let mut next = std::pin::pin!(tokio::time::timeout(limit, timer.next()));
        let due = std::future::poll_fn(|cx| {
            TEST_NOW_MS.sync_scope(wall.get(), || next.as_mut().poll(cx))
        })
        .await;
        due.ok()
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrapup_deadline_that_passed_while_the_computer_slept_is_due_within_a_minute() {
        let mut retry = Retry::default();
        retry.arm_fixture(START);
        let mut deadline = retry.next().unwrap();
        deadline.at_ms = START + EIGHT_HOURS;
        let wall = Cell::new(START);
        let mut timer = Timer::default();
        timer.set(Some(deadline));
        // Tokio's clock alone does not make the deadline due, and an
        // abandoned wait keeps it armed.
        let ten_hours = Duration::from_secs(10 * 60 * 60);
        assert_eq!(next_within(&mut timer, &wall, ten_hours).await, None);

        wall.set(START + EIGHT_HOURS);
        let minute = Duration::from_secs(61);
        assert_eq!(next_within(&mut timer, &wall, minute).await, Some(deadline));
        // It is yielded once.
        timer.set(Some(deadline));
        assert_eq!(next_within(&mut timer, &wall, ten_hours).await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrapup_wait_under_way_notices_that_the_computer_slept() {
        let mut retry = Retry::default();
        retry.arm_fixture(START);
        let mut deadline = retry.next().unwrap();
        deadline.at_ms = START + EIGHT_HOURS;
        let wall = Cell::new(START);
        let mut timer = Timer::default();
        timer.set(Some(deadline));
        let started = tokio::time::Instant::now();
        let slept = async {
            tokio::time::sleep(Duration::from_secs(150)).await;
            wall.set(START + EIGHT_HOURS);
            std::future::pending::<()>().await
        };
        let due = tokio::select! {
            due = next_within(&mut timer, &wall, Duration::from_secs(60 * 60)) => due,
            () = slept => unreachable!(),
        };
        assert_eq!(due, Some(deadline));
        assert!(started.elapsed() <= Duration::from_secs(150 + 61));
    }
}

#[cfg(test)]
mod cold_stop_tests {
    use super::super::stop_saved_wrapup;
    use crate::app_read::{
        summarizer::{Projection, Saved, Wrapup},
        AppRead,
    };
    use crate::session::wrapup::Target;
    use crate::store::{Durable, Store};
    use crate::summary::account_wait::Party;
    use cortexkit_role_compaction::read::SessionRef;
    use futures_util::FutureExt;
    use serde_json::json;

    const T: i64 = 4_000_000_000_000;

    fn freed_chat(party: Party) -> (tempfile::TempDir, Store, AppRead, SessionRef) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("sessions.db");
        let mut store = Store::open(&path).unwrap();
        let key = SessionRef::new("runner", "fixture", "freed");
        let saved = Saved {
            wrapup: Some(Wrapup::new(T - 60_000, 1, 25)),
            ..Default::default()
        };
        store
            .save(
                &key,
                &Durable {
                    wrapup_target: Some(Target {
                        until: 26,
                        last_mid: "m25".into(),
                        switch: false,
                        host: false,
                    }),
                    summarizer_status: Some(saved.clone()),
                    // Only the replica knows about this wait, not the checkpoint.
                    ..Default::default()
                },
            )
            .unwrap();
        let app = AppRead::new(Some(path), None);
        store.notify_saves(app.clone());
        app.summarizer_changed(
            &key,
            Projection {
                saved,
                wait: Some((party, T)),
                ..Default::default()
            },
        );
        app.release(&key);
        (temp, store, app, key)
    }

    #[tokio::test(start_paused = true)]
    async fn cold_stop_keeps_a_freed_chats_timed_wait_until_it_expires() {
        for (party, word) in [(Party::Account, "account"), (Party::Capacity, "capacity")] {
            let (_temp, store, app, key) = freed_chat(party);
            let mut watch = app
                .watch("desktop".into(), json!({"sessions":[key]}))
                .await
                .unwrap();
            assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");
            let before = app.summarizer_read_at(&key, T - 1).await;
            assert_eq!(before["state"], "waiting");
            assert_eq!(before["on"], word);
            assert_eq!(before["until_ms"], T);

            stop_saved_wrapup(&store, &key, store.load(&key).unwrap());
            let retry = store.load(&key).unwrap().wrapup_retry.unwrap();
            assert!(retry.stopped());
            assert!(retry.next().is_none());
            assert!(
                retry.waiting().is_none(),
                "the replica wait is not saved by stopping"
            );
            assert_eq!(
                app.summarizer_read_at(&key, T - 1).await,
                before,
                "{word} before expiry"
            );
            assert!(
                watch.recv().now_or_never().is_none(),
                "the answer did not change at stop"
            );

            let expired = app.summarizer_read_at(&key, T).await;
            assert_eq!(expired["state"], "paused");
            assert!(expired.get("on").is_none());
            assert!(expired.get("until_ms").is_none());
            assert_eq!(expired["wrapup"], before["wrapup"]);
            assert_eq!(
                watch.recv().now_or_never().unwrap().unwrap().unwrap()["sessions"],
                json!([key])
            );
            assert!(watch.recv().now_or_never().is_none());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_save_still_invalidates_a_freed_chats_timed_projection() {
        let (_temp, store, app, key) = freed_chat(Party::Account);
        assert_eq!(app.summarizer_read_at(&key, T - 1).await["until_ms"], T);
        let mut saved = store.load(&key).unwrap();
        saved
            .summarizer_status
            .as_mut()
            .unwrap()
            .unsummarized_messages = Some(41);
        store.save(&key, &saved).unwrap();
        let row = app.summarizer_read_at(&key, T - 1).await;
        assert_eq!(row["unsummarized_messages"], 41);
        assert!(row.get("until_ms").is_none());
        assert_eq!(row["state"], "idle");
    }
}
