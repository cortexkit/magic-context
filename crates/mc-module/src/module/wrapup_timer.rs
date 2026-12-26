use crate::session::wrapup_retry::Deadline;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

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
