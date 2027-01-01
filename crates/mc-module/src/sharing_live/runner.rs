use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use futures_util::FutureExt;
use mc_db::shared_store::SqliteStore;
use mc_share::{
    hub::{Hub, Session, SessionId},
    Activity, Engine, Runtime,
};
use tokio::time::Instant;

use crate::{
    context_db::ContextDb,
    replica::{
        change_over::Management,
        epochs::FleetEpochs,
        hub_gate::{Admission, HubGate},
        live::{unless_stopped, Refusal, Reporter, IDLE},
        sharing::{Recorder, Sharing, State},
    },
};

use super::{
    checkpoint::Checkpoint,
    export::Export,
    login::{Candidate, LoginSource, SessionHub},
    report::Health,
    schedule::{Backoff, Wait, MAX_DB_PAUSE},
    session::BoundHub,
    timed_store::{DbTime, TimedStore},
    vault::VaultSeal,
    wakes::{Wake, Wakes},
};

const PAGE: usize = 200;

pub(super) struct Clock;

impl Runtime for Clock {
    fn now_ms(&self) -> i64 {
        crate::memory_writes::now_ms()
    }

    fn random(&mut self) -> u128 {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).expect("OS randomness for shared-memory identities");
        u128::from_ne_bytes(bytes)
    }
}

pub(super) struct Live {
    pub(super) db: Arc<ContextDb>,
    pub(super) gate: Arc<HubGate>,
    pub(super) store: SqliteStore,
    pub(super) seal: VaultSeal,
    pub(super) epochs: Arc<dyn FleetEpochs>,
    pub(super) health: Arc<Health>,
    pub(super) sharing: Arc<Sharing>,
    pub(super) wakes: Wakes,
    pub(super) export: Arc<Export>,
    pub(super) checkpoint: Arc<Checkpoint>,
    pub(super) rollout: Option<Rollout>,
    /// The store's erasure count when its log was last emptied. It begins at
    /// 0, because neither a stop nor a start of the module empties the log.
    pub(super) erasures: i64,
    #[cfg(test)]
    pub(super) trace: Arc<Trace>,
}

pub(super) struct Rollout {
    pub(super) old: mc_db::shared_store::change_over::OldStream,
    pub(super) management: Management,
    pub(super) health: Arc<crate::replica::health::Health>,
    pub(super) hub: Option<String>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct Trace {
    pub(super) steps: std::sync::atomic::AtomicUsize,
    pub(super) store_retries: std::sync::atomic::AtomicUsize,
    pub(super) wakes: std::sync::atomic::AtomicUsize,
    pub(super) idle: AtomicBool,
    pub(super) deferred: AtomicBool,
}

enum End {
    Wake(Wake),
    Held,
    ExportRefused,
    SessionLost(Duration),
}

impl Live {
    pub(super) async fn run(mut self, mut login: impl LoginSource, mut clock: impl Runtime) {
        let mut reporter = Reporter::new(Arc::new(crate::replica::health::Health::new(
            self.gate.clone(),
        )));
        let mut recorder = Recorder::default();
        let mut backoff = Backoff::default();
        self.wakes.login = login.changes();
        if !self.startup().await {
            return;
        }
        let mut why = Wake::Registry;
        loop {
            if why == Wake::Stop {
                return;
            }
            if why == Wake::Registry {
                if let Err(cause) = self.reconsider().await {
                    // A login change can interrupt a paged sweep. Its new
                    // session still needs the old eligibility changes.
                    if cause == Wake::Login {
                        self.wakes.registry.notify_one();
                    }
                    why = cause;
                    continue;
                }
            }
            if let Err(cause) = self.prepare(why).await {
                why = cause;
                continue;
            }
            self.health
                .sample(&mut self.store, clock.now_ms(), why == Wake::Registry);
            if let Some(rollout) = self.rollout.as_mut() {
                if unless_stopped(
                    &mut self.wakes.stop,
                    rollout.management.poll(true, false, 0, &rollout.health),
                )
                .await
                .is_none()
                {
                    return;
                }
            }
            let Some(answer) =
                crate::replica::live::unless_stopped(&mut self.wakes.stop, login.candidate()).await
            else {
                return;
            };
            self.wakes.login = login.changes();
            let mut mailbox_missing = false;
            let mut mailbox_unconfirmed = false;
            let refusal = match answer {
                Err(refusal) => refusal,
                Ok(mut candidate) => {
                    if let Some(rollout) = self.rollout.as_mut() {
                        if rollout.hub.as_deref() != Some(&candidate.hub_id) || why == Wake::Login {
                            rollout.hub = Some(candidate.hub_id.clone());
                            rollout.management.wake();
                        }
                    }
                    let connection = if let Some(rollout) = self
                        .rollout
                        .as_ref()
                        .filter(|rollout| !rollout.management.allows_mailbox())
                    {
                        mailbox_missing = rollout.management.mailbox_unsupported();
                        mailbox_unconfirmed = !mailbox_missing;
                        Err(ConnectEnd::Failed)
                    } else {
                        self.connect(&mut candidate).await
                    };
                    match connection {
                        Ok(id) => {
                            backoff.connected();
                            reporter.connected();
                            let end = self
                                .serve(
                                    &mut candidate,
                                    id,
                                    &mut clock,
                                    &mut backoff,
                                    &mut reporter,
                                    &mut recorder,
                                )
                                .await;
                            candidate.transport.close().await;
                            why = match end {
                                End::Wake(cause) => cause,
                                End::Held => self.wait_gate(&mut recorder).await,
                                End::ExportRefused => {
                                    if let Some(pause) = backoff.export_refused(|| clock.random()) {
                                        let deadline =
                                            self.management_deadline(Instant::now() + pause);
                                        let wake = self.wait_to_redial(deadline, &clock).await;
                                        if wake == Wake::Stop {
                                            return;
                                        }
                                    }
                                    Wake::Registry
                                }
                                End::SessionLost(delay) => {
                                    self.observe(&mut recorder, State::Unreachable);
                                    let deadline = self.management_deadline(Instant::now() + delay);
                                    self.wakes.wait(deadline, &mut None, false, true).await
                                }
                            };
                            continue;
                        }
                        Err(end) => {
                            candidate.transport.close().await;
                            match end {
                                ConnectEnd::Interrupted(cause) => {
                                    why = cause;
                                    continue;
                                }
                                ConnectEnd::Held => {
                                    why = self.wait_gate(&mut recorder).await;
                                    continue;
                                }
                                ConnectEnd::Failed => {
                                    mailbox_missing |= candidate.transport.mailbox_missing();
                                    Refusal::Failed("shared-memory session could not open".into())
                                }
                            }
                        }
                    }
                }
            };
            let state = if mailbox_missing {
                State::HubOutdated
            } else {
                refusal.sharing_state()
            };
            if let Some(rollout) = self.rollout.as_mut() {
                if !matches!(state, State::HubOutdated) && !mailbox_unconfirmed {
                    rollout.hub = None;
                }
                if unless_stopped(
                    &mut self.wakes.stop,
                    rollout.management.retire(false, &rollout.health),
                )
                .await
                .is_none()
                {
                    return;
                }
            }
            self.observe(&mut recorder, state);
            reporter.refused(&refusal);
            let pause = backoff.refused(&refusal, clock.random());
            let deadline = login.retry_at().unwrap_or_else(|| Instant::now() + pause);
            let deadline = self.management_deadline(deadline);
            why = self.wait_to_redial(deadline, &clock).await;
        }
    }

    fn observe(&self, recorder: &mut Recorder, state: State) {
        self.health.set_state(state);
        self.sharing.set(state);
        recorder.observe(&self.db, state);
    }

    /// A deletion for good that came from another computer overwrote the
    /// text in the store, but the log still has older pages with it.
    fn empty_log_after_erasures(&mut self) {
        let count = self
            .db
            .with_connection(|conn| mc_db::shared_store::erasure_generation(conn));
        let Ok(count) = count else { return };
        if count != self.erasures {
            self.erasures = count;
            crate::retire::wal::reset_erased_context(&self.db.path);
        }
    }

    async fn wait_gate(&mut self, recorder: &mut Recorder) -> Wake {
        self.observe(recorder, State::Moving);
        let deadline = self.management_deadline(Instant::now() + IDLE);
        self.wakes.wait(deadline, &mut None, false, true).await
    }

    fn management_deadline(&self, deadline: Instant) -> Instant {
        self.rollout
            .as_ref()
            .map_or(deadline, |rollout| deadline.min(rollout.management.next()))
    }

    async fn wait_to_redial(&mut self, deadline: Instant, clock: &impl Runtime) -> Wake {
        loop {
            let why = self.wakes.wait(deadline, &mut None, true, true).await;
            if why != Wake::Local {
                return why;
            }
            // A person can still see their waiting changes while the bus
            // refuses the login, without those writes hammering the bus.
            if let Err(cause) = self.prepare(Wake::Local).await {
                return cause;
            }
            self.health.sample(&mut self.store, clock.now_ms(), false);
        }
    }

    async fn connect<H: SessionHub>(
        &mut self,
        candidate: &mut Candidate<H>,
    ) -> Result<SessionId, ConnectEnd> {
        let gate = Admission::new(&self.gate, Some(&candidate.hub_id));
        tokio::select! {
            biased;
            wake = self.wakes.control() => Err(ConnectEnd::Interrupted(wake)),
            result = async {
                gate.boundary().await.map_err(|_| ConnectEnd::Held)?;
                candidate.transport.connect().await.map_err(|_| ConnectEnd::Failed)
            } => result,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve<H: SessionHub>(
        &mut self,
        candidate: &mut Candidate<H>,
        id: SessionId,
        clock: &mut impl Runtime,
        backoff: &mut Backoff,
        reporter: &mut Reporter,
        recorder: &mut Recorder,
    ) -> End {
        let ended = AtomicBool::new(false);
        let export = self.export.clone();
        let mut arrivals = Some(candidate.transport.arrivals());
        let mut hub = BoundHub {
            transport: &mut candidate.transport,
            id,
            ended: &ended,
            export: &export,
        };
        let mut engine = Engine::new(candidate.box_id.clone());
        if let Some(rollout) = &self.rollout {
            engine = engine.with_old_stream(rollout.old.last_seq, !rollout.old.gap);
        }
        let gate = self.gate.clone();
        let admission = Admission::new(&gate, Some(&candidate.hub_id));
        let mut why = Wake::Timer;
        let mut space_sample = None::<Instant>;

        'burst: loop {
            if let Err(cause) = self.prepare(why).await {
                return End::Wake(cause);
            }
            let admitted = tokio::select! {
                biased;
                cause = self.wakes.control() => return End::Wake(cause),
                result = admission.boundary() => result.is_ok(),
            };
            if !admitted {
                return End::Held;
            }
            self.observe(recorder, State::On);
            tokio::select! {
                biased;
                cause = self.wakes.control() => return End::Wake(cause),
                () = self.seal.refresh(self.epochs.as_ref()) => {},
            }
            if why == Wake::Key {
                engine.check_now();
            }

            loop {
                if let Some(rollout) = self.rollout.as_mut() {
                    let control = async {
                        rollout
                            .management
                            .poll(true, false, 0, &rollout.health)
                            .await;
                        if !rollout.management.allows_mailbox() {
                            return false;
                        }
                        if rollout.management.retention_due() {
                            let mut session = hub.session(id);
                            let complete = match session.head().await {
                                Ok(Some(head)) => {
                                    mc_share::wire::open_head(&self.seal, &head.bytes)
                                        .await
                                        .ok()
                                        .and_then(|(_, head)| head.old_stream)
                                        .is_some_and(|old| old["complete"].as_bool() == Some(true))
                                }
                                _ => false,
                            };
                            let current = complete
                                && admission.boundary().await.is_ok()
                                && !ended.load(Ordering::Relaxed);
                            rollout.management.retire(current, &rollout.health).await;
                        }
                        true
                    };
                    tokio::select! {
                        biased;
                        cause = self.wakes.control() => return End::Wake(cause),
                        allowed = control => if !allowed { return End::Wake(Wake::Login); }
                    }
                }
                let time = DbTime::new();
                let paced_before = self.checkpoint.waited();
                #[cfg(test)]
                self.trace.steps.fetch_add(1, Ordering::Relaxed);
                let mut store = TimedStore {
                    store: &mut self.store,
                    time: &time,
                    export: &self.export,
                    checkpoint: &self.checkpoint,
                };
                self.checkpoint
                    .controls(Some(self.wakes.checkpoint_controls()));
                let result = tokio::select! {
                    biased;
                    cause = self.wakes.control() => Err(cause),
                    result = engine.step(&mut hub, &mut store, &self.seal, clock) => Ok(result),
                };
                self.checkpoint.controls(None);
                if self.export.take_send() {
                    backoff.sent();
                }
                let activity = match result {
                    Err(cause) => return End::Wake(cause),
                    Ok(activity) => activity,
                };
                // A synchronous checkpoint may have interrupted the engine
                // before the select could see the signal. Handle that wake
                // before treating the engine's Retry as a failed operation.
                if let Some(cause) = self.wakes.control().now_or_never() {
                    return End::Wake(cause);
                }
                if self.wakes.key.notified().now_or_never().is_some() {
                    why = Wake::Key;
                    continue 'burst;
                }
                if self.export.take_refusal() {
                    return End::ExportRefused;
                }
                let paced = self.checkpoint.waited().saturating_sub(paced_before);
                let next = backoff.next(
                    activity,
                    clock.now_ms(),
                    time.elapsed().saturating_sub(paced),
                );
                if let Some(reason) = engine.failure_reason() {
                    #[cfg(test)]
                    if activity == Activity::Retry && reason.starts_with("the local") {
                        self.trace.store_retries.fetch_add(1, Ordering::Relaxed);
                    }
                    reporter.round(&Err(reason.into()));
                } else {
                    reporter.round(&Ok(Some(0)));
                }
                if ended.load(Ordering::Relaxed) {
                    // Best-effort cleanup need not turn a completed engine
                    // operation into a retry, but its socket is still gone.
                    let delay = match (activity, next) {
                        (Activity::Retry, Wait::Held(delay)) => delay,
                        _ => crate::replica::live::ROUND_RETRY_FIRST,
                    };
                    return End::SessionLost(delay);
                }
                self.health.sample(&mut self.store, clock.now_ms(), false);
                let (delay, local, arrival) = match next {
                    Wait::Continue(pause) => {
                        if let Some(cause) = self.wakes.pause(pause).await {
                            return End::Wake(cause);
                        }
                        if self.wakes.key.notified().now_or_never().is_some() {
                            why = Wake::Key;
                            continue 'burst;
                        }
                        continue;
                    }
                    Wait::Ready(delay) => (delay, true, true),
                    // A failed step keeps its backoff even under incoming
                    // mail. The unread arrival watch supplies one look
                    // afterward. Key, registry, login and stop still wake
                    // us; a session already known to have ended exits above.
                    // A session end signalled only by the arrival watch waits
                    // for the deadline. The transport rejects requests for
                    // that expired session, including queued ones.
                    Wait::Held(delay) => (delay, false, activity == Activity::Blocked),
                };
                let deadline = Instant::now() + delay;
                let deadline = self
                    .rollout
                    .as_ref()
                    .map_or(deadline, |rollout| deadline.min(rollout.management.next()));
                if activity != Activity::Retry
                    && space_sample.is_none_or(|at| at.elapsed() >= super::report::SAMPLE_INTERVAL)
                {
                    // This is an optional observation, not an engine request.
                    // Never let an unanswered sample stall the next burst.
                    let mut session = hub.session(id);
                    let space = tokio::select! {
                        biased;
                        cause = self.wakes.control() => return End::Wake(cause),
                        result = tokio::time::timeout(Duration::from_millis(100), session.file_space()) => result,
                    };
                    space_sample = Some(Instant::now());
                    if let Ok(Ok(space)) = space {
                        self.health.record_space(space);
                    }
                    if ended.load(Ordering::Relaxed) {
                        return End::SessionLost(crate::replica::live::ROUND_RETRY_FIRST);
                    }
                }
                self.empty_log_after_erasures();
                #[cfg(test)]
                {
                    self.trace
                        .idle
                        .store(activity == Activity::Idle, Ordering::Relaxed);
                    self.trace.deferred.store(
                        matches!(activity, Activity::WaitUntil(_)),
                        Ordering::Relaxed,
                    );
                }
                let mut no_arrivals = None;
                why = self
                    .wakes
                    .wait(
                        deadline,
                        if arrival {
                            &mut arrivals
                        } else {
                            &mut no_arrivals
                        },
                        local,
                        true,
                    )
                    .await;
                #[cfg(test)]
                {
                    self.trace.idle.store(false, Ordering::Relaxed);
                    self.trace.deferred.store(false, Ordering::Relaxed);
                    self.trace.wakes.fetch_add(1, Ordering::Relaxed);
                }
                if matches!(why, Wake::Stop | Wake::Login | Wake::Registry) {
                    return End::Wake(why);
                }
                if why == Wake::Timer && activity == Activity::Idle {
                    engine.check_now();
                }
                continue 'burst;
            }
        }
    }

    async fn startup(&mut self) -> bool {
        let mut failures = 0u32;
        loop {
            let started = Instant::now();
            let delay = match self.store.retry_undisplayed(PAGE) {
                Ok(0) => break,
                Ok(_) => {
                    failures = 0;
                    started.elapsed().min(MAX_DB_PAUSE)
                }
                Err(_) => {
                    failures = failures.saturating_add(1);
                    crate::replica::live::round_retry(failures)
                }
            };
            if unless_stopped(&mut self.wakes.stop, tokio::time::sleep(delay))
                .await
                .is_none()
            {
                return false;
            }
        }
        loop {
            let started = Instant::now();
            let delay = match self.store.settle_local(PAGE) {
                Ok(0) => return true,
                Ok(_) => {
                    failures = 0;
                    started.elapsed().min(MAX_DB_PAUSE)
                }
                Err(_) => {
                    failures = failures.saturating_add(1);
                    crate::replica::live::round_retry(failures)
                }
            };
            if unless_stopped(&mut self.wakes.stop, tokio::time::sleep(delay))
                .await
                .is_none()
            {
                return false;
            }
        }
    }

    async fn reconsider(&mut self) -> Result<(), Wake> {
        self.store.reset_export_eligibility();
        let mut cursor = None;
        let mut failures = 0u32;
        loop {
            let started = Instant::now();
            let pause = match self.store.reconsider_private(cursor.as_deref(), PAGE) {
                Ok(None) => return Ok(()),
                Ok(next) => {
                    cursor = next;
                    failures = 0;
                    started.elapsed().min(MAX_DB_PAUSE)
                }
                Err(_) => {
                    failures = failures.saturating_add(1);
                    crate::replica::live::round_retry(failures)
                }
            };
            if let Some(cause) = self.wakes.pause(pause).await {
                return Err(cause);
            }
        }
    }

    pub(super) async fn prepare(&mut self, why: Wake) -> Result<(), Wake> {
        if why == Wake::Local {
            if let Err(cause) = self
                .pages(|store, _: &mut ()| store.settle_local(PAGE).map(|rows| rows != 0))
                .await
            {
                if cause != Wake::Stop {
                    // This burst consumed the local change notification.
                    // Ask the replacement session to settle any remaining notes.
                    self.wakes.local.notify_one();
                }
                return Err(cause);
            }
        }
        self.pages(|store, cursor: &mut Option<String>| {
            *cursor = store.check_pending_eligibility(cursor.as_deref(), PAGE)?;
            Ok(cursor.is_some())
        })
        .await
    }

    async fn pages<T: Default>(
        &mut self,
        mut page: impl FnMut(&mut SqliteStore, &mut T) -> Result<bool, mc_share::store::Unavailable>,
    ) -> Result<(), Wake> {
        let mut cursor = T::default();
        let mut failures = 0u32;
        loop {
            if let Some(cause) = self.wakes.control().now_or_never() {
                return Err(cause);
            }
            let started = Instant::now();
            let pause = match page(&mut self.store, &mut cursor) {
                Ok(false) => return Ok(()),
                Ok(true) => {
                    failures = 0;
                    started.elapsed().min(MAX_DB_PAUSE)
                }
                Err(_) => {
                    failures = failures.saturating_add(1);
                    crate::replica::live::round_retry(failures)
                }
            };
            if let Some(cause) = self.wakes.pause(pause).await {
                return Err(cause);
            }
        }
    }
}

enum ConnectEnd {
    Interrupted(Wake),
    Held,
    Failed,
}
