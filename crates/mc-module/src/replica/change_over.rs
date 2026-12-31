//! Owns the irreversible handoff from the sealed legacy stream to the mailbox.

mod control;
mod floor;
mod legacy;
#[cfg(test)]
mod scripted;
#[cfg(test)]
pub(crate) use scripted::{ScriptedCall, ScriptedManagement};

use std::{sync::Arc, time::Duration};

use mc_db::shared_store::change_over::{self as db_change, OldStream, Stage};
use tokio::{sync::watch, time::Instant};

use crate::{context_db::ContextDb, transport::SharedConsumer};

use super::{
    health::Health,
    hub_gate::HubGate,
    live::{unless_stopped, Live},
    sharing::State,
};

const DAY: i64 = 86_400_000;
const GRACE: i64 = 14 * DAY;
const RETENTION: i64 = 90 * DAY;
const INTERVAL: Duration = Duration::from_secs(600);
pub(crate) const STUCK: &str = "The shared memories on this computer can't move to their new form because the database didn't answer. Chats aren't affected.";
const RETAINED: &str = "The hub still keeps the old form of your shared memories, because parts of it could never be read.";

pub(in crate::replica) use legacy::Legacy;

pub(crate) struct Management {
    consumer: SharedConsumer,
    pause: Duration,
    next: Instant,
    error: Option<String>,
    advertised: Option<bool>,
    retention_due: Option<i64>,
    #[cfg(test)]
    script: Option<ScriptedManagement>,
}

impl Management {
    pub(crate) fn new(consumer: SharedConsumer) -> Self {
        Self {
            consumer,
            pause: Duration::from_secs(5),
            next: Instant::now(),
            error: None,
            advertised: None,
            retention_due: None,
            #[cfg(test)]
            script: None,
        }
    }

    pub(crate) fn next(&self) -> Instant {
        self.next
    }

    pub(crate) fn wake(&mut self) {
        self.next = Instant::now();
    }

    pub(crate) fn retention_due(&self) -> bool {
        self.retention_due.is_some()
    }

    pub(crate) fn allows_mailbox(&self) -> bool {
        self.advertised == Some(true)
    }

    pub(crate) fn mailbox_unsupported(&self) -> bool {
        self.advertised == Some(false)
    }

    async fn capability(&self) -> Option<bool> {
        #[cfg(test)]
        if let Some(script) = &self.script {
            return script.capability();
        }
        let consumer = self.consumer.get().await.ok()?;
        control::capable(consumer).await.ok()
    }

    async fn management_client(&self) -> Result<ManagementClient, String> {
        #[cfg(test)]
        if let Some(script) = &self.script {
            return Ok(ManagementClient::Script(script.clone()));
        }
        self.consumer
            .get()
            .await
            .map(|consumer| ManagementClient::Bus(Arc::clone(consumer)))
    }

    /// Ask this machine, not some other computer that happens to be the hub.
    /// Return true if a successful seal may have just provisioned the mailbox.
    pub(crate) async fn poll(
        &mut self,
        changed_here: bool,
        new_and_empty: bool,
        first_run: i64,
        health: &Health,
    ) -> bool {
        if Instant::now() < self.next {
            return false;
        }
        self.next = Instant::now() + INTERVAL;
        self.retention_due = None;
        match self.capability().await {
            Some(true) => self.advertised = Some(true),
            Some(false) => {
                self.advertised = Some(false);
                health.set_rollout_note(None);
                return false;
            }
            None => return false,
        }
        let Ok(consumer) = self.management_client().await else {
            return false;
        };
        let mut reply = consumer.call(control::Step::Read).await;
        let request_seal = matches!(reply, control::Answer::State(control::State::Old))
            && may_seal(
                changed_here,
                new_and_empty,
                first_run,
                crate::memory_writes::now_ms(),
            );
        if request_seal {
            reply = consumer.call(control::Step::ChangeOver).await;
        }
        let sealed = request_seal
            && matches!(
                reply,
                control::Answer::State(control::State::Changed { .. })
            );
        self.handle(reply, health);
        sealed
    }

    pub(crate) async fn retire(&mut self, complete: bool, health: &Health) {
        let Some(sealed_at) = self.retention_due.take() else {
            return;
        };
        if !complete {
            health.set_rollout_note(Some(RETAINED));
        } else if let Ok(consumer) = self.management_client().await {
            // A head read on the old installation cannot authorize deletion
            // after this Message Bus has reported a different change-over.
            let current = consumer.call(control::Step::Read).await;
            if current
                != control::Answer::State(control::State::Changed {
                    changed_at_ms: sealed_at,
                })
            {
                self.handle(current, health);
                self.retention_due = None;
                return;
            }
            let reply = consumer.call(control::Step::DeleteOld).await;
            self.handle(reply, health);
        }
    }

    async fn watch_during_conversion(
        &mut self,
        first_run: i64,
        health: &Health,
    ) -> std::convert::Infallible {
        loop {
            tokio::time::sleep_until(self.next()).await;
            self.poll(false, false, first_run, health).await;
            self.retire(false, health).await;
        }
    }

    fn handle(&mut self, reply: control::Answer, health: &Health) {
        use control::{Answer, State};
        let error = match reply {
            Answer::NotReady(after) => {
                self.next = Instant::now() + after;
                return;
            }
            Answer::State(State::Changing { error }) => error,
            Answer::Refused(error) => Some(error),
            Answer::State(state) => {
                self.pause = Duration::from_secs(5);
                self.error = None;
                self.retention_due = match state {
                    State::Changed { changed_at_ms }
                        if changed_at_ms >= 0
                            && crate::memory_writes::now_ms().saturating_sub(changed_at_ms)
                                >= RETENTION =>
                    {
                        Some(changed_at_ms)
                    }
                    _ => None,
                };
                if self.retention_due.is_none() {
                    health.set_rollout_note(None);
                }
                return;
            }
        };
        if error != self.error {
            if let Some(error) = &error {
                tracing::warn!(%error, "ck-mc: shared memories: the hub could not finish changing formats");
            }
            self.error = error;
        }
        self.next = Instant::now() + self.pause;
        self.pause = (self.pause * 2).min(INTERVAL);
    }
}

enum ManagementClient {
    Bus(Arc<subc_client_rs::SubcConsumer>),
    #[cfg(test)]
    Script(ScriptedManagement),
}

impl ManagementClient {
    async fn call(&self, step: control::Step) -> control::Answer {
        match self {
            Self::Bus(consumer) => control::call(consumer, step).await,
            #[cfg(test)]
            Self::Script(script) => script.call(step),
        }
    }
}

fn may_seal(converted: bool, new_and_empty: bool, first_run: i64, now: i64) -> bool {
    converted || new_and_empty || (first_run > 0 && now.saturating_sub(first_run) >= GRACE)
}

#[derive(Clone, Copy)]
struct FirstRun {
    local: i64,
    hub: i64,
}

impl FirstRun {
    fn can_begin(self, now: i64) -> bool {
        self.local == 0 || now.saturating_sub(self.local) >= DAY
    }

    fn read(conn: &rusqlite::Connection) -> rusqlite::Result<Self> {
        let local = db_change::first_run(conn, crate::memory_writes::now_ms())?;
        // Zero only means there is no local format to roll back to. The
        // fleet's 14 days still count from the day this store was created.
        let hub = if local == 0 {
            conn.query_row(
                "SELECT applied_at FROM schema_migrations WHERE version = 1",
                [],
                |row| row.get(0),
            )?
        } else {
            local
        };
        Ok(Self { local, hub })
    }
}

#[derive(Default)]
struct DbRetry {
    pause: Option<Duration>,
}

impl DbRetry {
    fn failed(&mut self, health: &Health, error: &dyn std::fmt::Display) -> Duration {
        let pause = self.pause.unwrap_or(Duration::from_secs(2));
        if self.pause.is_none() {
            tracing::warn!(%error, "ck-mc: shared memories: changing formats is waiting for the database");
            health.set_rollout_stuck(true);
        }
        self.pause = Some((pause * 2).min(INTERVAL));
        pause
    }

    fn recovered(&mut self, health: &Health) {
        if self.pause.take().is_some() {
            health.set_rollout_stuck(false);
        }
    }
}

fn busy(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
}

pub(super) async fn run(
    live: Live,
    consumer: SharedConsumer,
    bus: Arc<crate::bus::Bus>,
    mut stop: watch::Receiver<bool>,
    markers: Vec<crate::entorhinal_changes::MarkerTask>,
) {
    let db = live.db.clone();
    let gate = live.hub_gate.clone();
    let health = live.health.clone();
    let sharing = live.sharing.clone();
    let mut management = Management::new(consumer.clone());
    let mut retry = DbRetry::default();
    let Some((mut stage, first)) = startup(&db, &health, &mut retry, &mut stop).await else {
        return;
    };
    if stage == Stage::Legacy {
        let mut legacy = Legacy::new(first, management);
        live.run_rollout(stop.clone(), Some(&mut legacy)).await;
        management = legacy.management;
        if *stop.borrow() {
            return;
        }
        let Some((current, _)) = startup(&db, &health, &mut retry, &mut stop).await else {
            return;
        };
        stage = current;
    }
    drop(markers);
    let old = match stage {
        Stage::Done(old) => old,
        Stage::Converting => {
            sharing.set(State::ChangingFormat);
            // Hub status still needs polling if a database retry outlasts
            // a poll interval. Network work may not delay local conversion.
            let old = tokio::select! {
                biased;
                old = convert(&db, &gate, &health, &mut stop) => old,
                never = management.watch_during_conversion(first.hub, &health) => match never {},
            };
            let Some(old) = old else {
                return;
            };
            old
        }
        Stage::Legacy => return,
    };
    sharing.set(State::Unreachable);
    crate::sharing_live::run(db, consumer, bus, sharing, health, management, old, stop).await;
}

async fn startup(
    db: &ContextDb,
    health: &Health,
    retry: &mut DbRetry,
    stop: &mut watch::Receiver<bool>,
) -> Option<(Stage, FirstRun)> {
    loop {
        if *stop.borrow() {
            return None;
        }
        let read = db.with_connection(|conn| {
            Ok::<_, rusqlite::Error>((db_change::stage(conn)?, FirstRun::read(conn)?))
        });
        let pause = match read {
            Ok(stage) => {
                retry.recovered(health);
                return Some(stage);
            }
            Err(error) if busy(&error) => Duration::from_millis(10),
            Err(error) => retry.failed(health, &error),
        };
        unless_stopped(stop, tokio::time::sleep(pause)).await?;
    }
}

async fn convert(
    db: &ContextDb,
    gate: &Arc<HubGate>,
    health: &Health,
    stop: &mut watch::Receiver<bool>,
) -> Option<OldStream> {
    let started = Instant::now();
    let eligibility = crate::sharing_live::eligibility(gate.clone());
    let mut pages = 0u64;
    let mut retry = DbRetry::default();
    tracing::info!("ck-mc: shared memories: converting the local store");
    loop {
        if *stop.borrow() {
            return None;
        }
        let pause = match db_change::convert_with_policy(db, 200, Some(eligibility.as_ref())) {
            Ok(progress) => {
                pages += 1;
                if !progress.finished {
                    retry.recovered(health);
                }
                unless_stopped(stop, tokio::time::sleep(progress.pause)).await?;
                if !progress.finished {
                    continue;
                }
                match db_change::finish(db) {
                    Ok(Some(old)) => {
                        retry.recovered(health);
                        tracing::info!(pages, last_seq = old.last_seq, gap = old.gap, elapsed_ms = started.elapsed().as_millis() as u64,
                            "ck-mc: shared memories: conversion finished; starting the mailbox engine");
                        return Some(old);
                    }
                    Ok(None) => {
                        retry.recovered(health);
                        continue;
                    }
                    Err(error) if busy(&error) => progress.pause,
                    Err(error) => retry.failed(health, &error),
                }
            }
            Err(error) if busy(&error) => Duration::from_millis(10),
            Err(error) => retry.failed(health, &error),
        };
        unless_stopped(stop, tokio::time::sleep(pause)).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_converted_store_or_a_fresh_empty_hub_can_skip_fleet_grace() {
        let start = 10 * DAY;
        assert!(may_seal(true, false, start, start));
        assert!(may_seal(false, true, start, start));
        assert!(!may_seal(false, false, start, start + GRACE - 1));
        assert!(may_seal(false, false, start, start + GRACE));
        assert!(!may_seal(false, false, 0, start + GRACE));
        assert!(!may_seal(false, false, -1, start + GRACE));
    }

    #[tokio::test(start_paused = true)]
    async fn retention_does_not_authorize_deletion_before_ninety_days() {
        let now = crate::memory_writes::now_ms();
        let script = ScriptedManagement::new(
            [Some(true), Some(true)],
            [
                ScriptedCall::ReadChanged(now - 89 * DAY),
                ScriptedCall::ReadChanged(now - 90 * DAY),
            ],
        );
        let mut manager = script.manager();
        let health = Health::default();
        manager.poll(true, false, 0, &health).await;
        assert!(!manager.retention_due());
        manager.retire(true, &health).await;
        manager.wake();
        manager.poll(true, false, 0, &health).await;
        assert!(manager.retention_due());
        script.assert_consumed();
    }

    #[tokio::test(start_paused = true)]
    async fn deletion_rechecks_the_seal_identity_after_reading_the_head() {
        let seal = crate::memory_writes::now_ms() - 100 * DAY;
        for unchanged in [false, true] {
            let mut replies = vec![
                ScriptedCall::ReadChanged(seal),
                ScriptedCall::ReadChanged(seal + i64::from(!unchanged)),
            ];
            replies.extend(unchanged.then_some(ScriptedCall::Delete));
            let script = ScriptedManagement::new([Some(true)], replies);
            let mut manager = script.manager();
            let health = Health::default();
            manager.poll(true, false, 0, &health).await;
            assert!(manager.retention_due());
            manager.retire(true, &health).await;
            assert!(!manager.retention_due());
            script.assert_consumed();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_an_explicit_capability_loss_revokes_the_previous_advertisement() {
        let script = ScriptedManagement::new(
            [Some(true), None, Some(false), None],
            [ScriptedCall::ReadNotHub],
        );
        let mut manager = script.manager();
        let health = Health::default();
        for advertised in [true, true, false, false] {
            manager.wake();
            manager.poll(false, false, 0, &health).await;
            assert_eq!(manager.allows_mailbox(), advertised);
        }
        script.assert_consumed();
    }

    #[test]
    fn the_day_to_undo_applies_even_when_the_fleet_is_already_ready() {
        let first = FirstRun {
            local: 5 * DAY,
            hub: 5 * DAY,
        };
        assert!(!first.can_begin(6 * DAY - 1));
        assert!(first.can_begin(6 * DAY));
        assert!(FirstRun {
            local: 0,
            hub: 5 * DAY
        }
        .can_begin(5 * DAY));
    }

    #[tokio::test(start_paused = true)]
    async fn hub_rechecks_slowly_and_uses_the_refusals_own_deadline() {
        use control::{Answer, State};
        let health = Health::default();
        let mut manager = Management::new(SharedConsumer::to("unused-test-bus".into()));
        for seconds in [5, 10, 20, 40, 80, 160, 320, 600, 600] {
            manager.handle(Answer::State(State::Changing { error: None }), &health);
            let delay = Duration::from_secs(seconds);
            assert_eq!(manager.next(), Instant::now() + delay);
            tokio::time::advance(delay).await;
        }
        manager.handle(Answer::NotReady(Duration::from_millis(437)), &health);
        assert_eq!(manager.next(), Instant::now() + Duration::from_millis(437));
        manager.handle(Answer::State(State::NotHub), &health);
        manager.handle(Answer::Refused("unexpected refusal".into()), &health);
        assert_eq!(manager.next(), Instant::now() + Duration::from_secs(5));
    }

    #[tokio::test]
    async fn expired_retention_without_an_open_complete_head_is_only_a_metric() {
        let health = Health::default();
        let mut manager = Management::new(SharedConsumer::to("unused-test-bus".into()));
        manager.handle(
            control::Answer::State(control::State::Changed {
                changed_at_ms: crate::memory_writes::now_ms() - 100 * DAY,
            }),
            &health,
        );
        assert!(manager.retention_due());
        // The socket path in this test does not exist: a missing head must
        // not cause a network request or alter the health headline.
        manager.retire(false, &health).await;
        let mut metrics = serde_json::json!({"headline": []});
        health.rollout_metrics(&mut metrics);
        assert_eq!(metrics["shared_change_over_hub"], RETAINED);
        assert_eq!(metrics["headline"], serde_json::json!([]));
        manager.handle(control::Answer::State(control::State::OldDeleted), &health);
        let mut metrics = serde_json::json!({});
        health.rollout_metrics(&mut metrics);
        assert!(metrics["shared_change_over_hub"].is_null());
    }

    #[test]
    fn fresh_creation_is_distinct_from_the_first_capable_open() {
        let folder = tempfile::tempdir().unwrap();
        let fresh = ContextDb::create(&folder.path().join("fresh.db")).unwrap();
        let times = fresh.with_connection(|conn| FirstRun::read(conn)).unwrap();
        assert_eq!(times.local, 0);
        assert!(times.hub > 0);
        let upgraded = ContextDb::create_for_tests(&folder.path().join("old.db")).unwrap();
        let times = upgraded
            .with_connection(|conn| FirstRun::read(conn))
            .unwrap();
        assert!(times.local > 0);
        assert_eq!(times.hub, times.local);
        assert_eq!(
            upgraded
                .with_connection(|conn| db_change::first_run(conn, times.local + DAY))
                .unwrap(),
            times.local
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_conversion_resumes_without_a_login_and_cannot_reenter_legacy() {
        use crate::replica::hub_gate::UnavailableStatus;

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("mc.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let expected = OldStream {
            last_seq: 42,
            gap: true,
        };
        db_change::begin(&db, expected).unwrap();
        let health = Health::default();
        let gate = Arc::new(HubGate::new(Arc::new(UnavailableStatus)));
        let (_stopped, mut stop) = watch::channel(true);
        assert_eq!(convert(&db, &gate, &health, &mut stop).await, None);
        assert_eq!(
            db.with_connection(|conn| db_change::stage(conn)).unwrap(),
            Stage::Converting
        );
        drop(db);

        let db = ContextDb::open(&path).unwrap();
        let (_running, mut stop) = watch::channel(false);
        assert_eq!(
            convert(&db, &gate, &health, &mut stop).await,
            Some(expected)
        );
        assert_eq!(
            db.with_connection(|conn| db_change::stage(conn)).unwrap(),
            Stage::Done(expected)
        );
        assert!(db
            .with_connection(|conn| db_change::require_legacy(conn))
            .is_err());
    }
}
