//! The replica task: the engine run against the user's hub, in production.
//!
//! A build with the `memory-replica` feature ([`super::FEATURE`]) starts it
//! with the module ([`start`]); a build without it never does, and nothing
//! contacts the hub. The task:
//! - learns this computer's box id from the module's bus account and asks
//!   ck-bus for a connection to the hub (`HubClient::connect`, a credential
//!   from `ckbus.hub_credential` that the bus client renews). While ck-bus
//!   answers that the hub is unavailable (no hub link, or the vault's
//!   federation signer, the key that signs credentials for the user's
//!   federation account on the hub, isn't there yet), that magic-context
//!   isn't granted the hub, or the connection fails, nothing is sent: the
//!   outbox keeps every change, and the task asks again after
//!   [`retry_after`].
//! - runs the engine's rounds ([`Replica::round`]: join, follow, publish)
//!   over [`NatsHub`] on that connection. Each connection gets a new engine,
//!   which reads the stream to its end before it sends anything, and a new
//!   consumer, made from the stored position. A round that read or sent
//!   something is followed by the next at once; otherwise the next one
//!   waits for a message on the consumer, a memory change on this computer,
//!   or [`IDLE`]. A failed round (the connection lost, a gap in the
//!   consumer's delivery, a busy store, the stream full, a message held
//!   because this computer's vault can't open it yet) is tried again after
//!   [`round_retry`], or at once when Entorhinal's fleet epoch marker
//!   changes, which is when a held message may open
//!   ([`super::epochs`]).
//! - starts again on the new connection when the bus client replaces the
//!   connection, and from the connect step when the connection's credential
//!   maintenance stops (the hub refused it, or it can't be renewed).
//! - logs once per change of state, never per retry: the hub's refusals by
//!   kind, the connection, a round failing for a new reason, and rounds
//!   succeeding again.
//! - stops when the module does ([`ReplicaTask::stop`]): the round under way
//!   is dropped at its next wait, which loses nothing, because every message
//!   is applied in its own transaction with its stream position and an
//!   unconfirmed publish is sent again under the same message id. The
//!   consumer is removed and the hub connection closed.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cortexkit_bus_client::{ConnectionState, HubRef, HubUnavailableReason};
use tokio::sync::{watch, Notify};

use super::epochs::FleetEpochs;
use super::hub::Hub;
use super::hub_gate::HubGate;
use super::move_status::EntorhinalStatus;
use super::nats::{HubStream, JetStream, NatsHub};
use super::seal::Sealer;
use super::sharing::{Recorder, Sharing, State};
use super::Replica;
use crate::context_db::ContextDb;
use crate::entorhinal_changes::{self, MarkerTask, WatchState};

/// How long the task waits between rounds that found nothing to do, when
/// no message and no local change wakes it first.
pub const IDLE: Duration = Duration::from_secs(30);

/// The first wait before asking ck-bus for the hub again. A refusal at
/// start is often ck-bus or the vault still starting, so the first retries
/// come soon.
pub const RETRY_FIRST: Duration = Duration::from_secs(5);

/// The longest wait between asks. What else keeps the hub away (no hub
/// link yet, no signer in the vault for hub credentials yet, the grant
/// missing) changes when the person pairs a computer or ck-bus is updated,
/// so five minutes is soon enough, and each ask is one call to ck-bus.
pub const RETRY_MAX: Duration = Duration::from_secs(300);

/// The first wait after a failed round, and the longest.
pub const ROUND_RETRY_FIRST: Duration = Duration::from_secs(2);
pub const ROUND_RETRY_MAX: Duration = Duration::from_secs(60);

/// How long stopping may wait for the task to end.
const STOP_WAIT: Duration = Duration::from_secs(5);

const REJECT_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const REJECT_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
struct Upkeep {
    next_prune: Option<tokio::time::Instant>,
}

impl Upkeep {
    fn run(&mut self, db: &ContextDb) {
        let now = tokio::time::Instant::now();
        if self.next_prune.is_some_and(|next| now < next) {
            return;
        }
        let cutoff = crate::memory_writes::now_ms() - REJECT_RETENTION_MS;
        let pruned = db.with_connection(|conn| {
            conn.execute(
                "DELETE FROM replica_rejects WHERE recorded_at < ?1",
                [cutoff],
            )
        });
        self.next_prune = Some(now + REJECT_PRUNE_INTERVAL);
        if let Err(error) = pruned {
            tracing::warn!(%error, "ck-mc: replica: pruning old refusals failed");
        }
    }
}

/// Why the task has no hub to work with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// This computer's box id couldn't be learned from the bus.
    NoBox(String),
    /// ck-bus supplied the reason the hub is unavailable.
    Unavailable(HubUnavailableReason),
    /// ck-bus doesn't grant magic-context the hub.
    NotGranted,
    /// Anything else on the way to a connection.
    Failed(String),
}

impl Refusal {
    fn sharing_state(&self) -> State {
        match self {
            Self::Unavailable(HubUnavailableReason::NotSetUp) => State::NotSetUp,
            Self::Unavailable(HubUnavailableReason::Moving) => State::Moving,
            _ => State::Unreachable,
        }
    }
}

/// How long to wait before asking for the hub again, after `attempt`
/// asks in a row were refused (0 for the first): 5 s, doubling to 5 min.
/// A refused grant waits the longest from the start: only a change to
/// ck-bus lifts it.
pub(crate) fn retry_after(refusal: &Refusal, attempt: u32) -> Duration {
    match refusal {
        Refusal::NotGranted => RETRY_MAX,
        _ => RETRY_FIRST
            .saturating_mul(1 << attempt.min(16))
            .min(RETRY_MAX),
    }
}

/// How long to wait before the next round, after `failures` rounds in a
/// row failed (1 for the first): 2 s, doubling to a minute.
pub(crate) fn round_retry(failures: u32) -> Duration {
    ROUND_RETRY_FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(ROUND_RETRY_MAX)
}

/// Where the hub connection comes from: ck-bus, or a test's script.
#[async_trait]
pub(crate) trait Connect: Send + Sync {
    /// This computer's box id.
    async fn box_id(&self) -> Result<String, String>;

    /// A connection to the hub.
    async fn connect(&self) -> Result<Box<dyn Link>, Refusal>;
}

/// One connection to the hub, kept up by its credential maintenance.
pub(crate) trait Link: Send + Sync {
    /// The JetStream calls on the current connection.
    fn stream(&self) -> Result<StreamLink, Refusal>;

    /// Changes when the connection was replaced; closes when the
    /// connection's credential maintenance stopped.
    fn changes(&self) -> watch::Receiver<u64>;

    /// Observes reconnects even when the connection is not replaced.
    fn connection_state(&self) -> watch::Receiver<ConnectionState>;

    /// The identity of the installed hub, if the service names it.
    fn hub(&self) -> Option<HubRef>;

    /// The credential refusal, if any, cached by the client. This does no I/O.
    fn refusal(&self) -> Option<Refusal>;
}

pub(crate) struct StreamLink {
    pub(crate) stream: Arc<dyn HubStream>,
    pub(crate) hub_id: Option<String>,
}

/// The hub through ck-bus: the box id from the module's bus account, and a
/// hub connection from the bus client, over ck-mc's SDK consumer.
struct Ckbus {
    consumer: crate::transport::SharedConsumer,
    bus: Arc<crate::bus::Bus>,
}

fn refusal(error: cortexkit_bus_client::Error) -> Refusal {
    match error {
        cortexkit_bus_client::Error::HubUnavailable(reason) => Refusal::Unavailable(reason),
        cortexkit_bus_client::Error::HubNotGranted => Refusal::NotGranted,
        other => Refusal::Failed(other.to_string()),
    }
}

#[async_trait]
impl Connect for Ckbus {
    async fn box_id(&self) -> Result<String, String> {
        self.bus.box_id().await
    }

    async fn connect(&self) -> Result<Box<dyn Link>, Refusal> {
        let consumer = Arc::clone(self.consumer.get().await.map_err(Refusal::Failed)?);
        let options = cortexkit_bus_client::BusClientOptions::new(crate::MODULE_ID)
            .map_err(|error| Refusal::Failed(error.to_string()))?;
        let client = cortexkit_bus_client::HubClient::connect(consumer, options)
            .await
            .map_err(refusal)?;
        Ok(Box::new(HubLink(client)))
    }
}

struct HubLink(cortexkit_bus_client::HubClient);

impl Link for HubLink {
    fn stream(&self) -> Result<StreamLink, Refusal> {
        // JetStream keeps a connection snapshot. Do not label it with the
        // identity of a replacement installed while acquiring the snapshot.
        let before = self.0.hub();
        let stream = Arc::new(JetStream::new(self.0.jetstream().map_err(refusal)?));
        let after = self.0.hub();
        let hub_id = before
            .filter(|hub| Some(hub) == after.as_ref())
            .map(|hub| hub.id().to_owned());
        Ok(StreamLink { stream, hub_id })
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.0.connection_changes()
    }

    fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.0.connection_state()
    }

    fn hub(&self) -> Option<HubRef> {
        self.0.hub()
    }

    fn refusal(&self) -> Option<Refusal> {
        self.0.client().err().map(refusal)
    }
}

fn report_hub_replacement(old: Option<&HubRef>, new: Option<&HubRef>) {
    if old.zip(new).is_some_and(|(old, new)| old.id() != new.id()) {
        tracing::debug!("ck-mc: replica: the installed hub identity changed");
    }
}

/// The running task, until it is stopped.
pub struct ReplicaTask {
    stop: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
    #[cfg(feature = "memory-replica")]
    pub(crate) health: Arc<super::health::Health>,
    #[cfg(test)]
    pub(crate) sharing: Arc<Sharing>,
    /// Entorhinal's marker watches, ended with the task.
    markers: Vec<MarkerTask>,
}

impl ReplicaTask {
    pub(crate) fn spawn(live: Live) -> Self {
        let (stop, stopped) = watch::channel(false);
        Self {
            stop,
            #[cfg(feature = "memory-replica")]
            health: Arc::clone(&live.health),
            #[cfg(test)]
            sharing: Arc::clone(&live.sharing),
            handle: tokio::spawn(live.run(stopped)),
            markers: Vec::new(),
        }
    }

    /// Stop the task and wait for it to end, at most [`STOP_WAIT`].
    pub async fn stop(self) {
        drop(self.markers);
        let _ = self.stop.send(true);
        let mut handle = self.handle;
        if tokio::time::timeout(STOP_WAIT, &mut handle).await.is_err() {
            handle.abort();
            tracing::warn!("ck-mc: replica: the task did not stop in time and was ended");
        }
    }
}

/// Start the replica task on `db`, in a build with the `memory-replica`
/// feature; `None` without it. Memory changes this computer's writers
/// report wake the task's next round.
pub(crate) fn start(
    db: Arc<ContextDb>,
    consumer: crate::transport::SharedConsumer,
    bus: Arc<crate::bus::Bus>,
    sharing: Arc<Sharing>,
) -> Option<ReplicaTask> {
    if !super::switch_from_build() {
        return None;
    }
    let wake = Arc::new(Notify::new());
    db.wake_replica_on_memory_changes(Arc::clone(&wake));
    let sealer = super::seal::Claustrum::over(consumer.clone());
    let epochs = super::epochs::EntorhinalEpochs::over(consumer.clone());
    let epoch_wake = Arc::new(Notify::new());
    let epoch_marker = entorhinal_changes::spawn_marker(
        Arc::clone(&bus),
        Arc::new(WatchState::for_marker(
            "a shared memory waiting for its fleet epoch is read again",
        )),
        super::epochs::EPOCH_MARKER,
        {
            let wake = Arc::clone(&epoch_wake);
            move || wake.notify_one()
        },
    );
    let registry_wake = Arc::new(Notify::new());
    let hub_gate = Arc::new(HubGate::with_join(
        Arc::new(EntorhinalStatus::new(consumer.clone())),
        Arc::new(super::join_status::EntorhinalJoinStatus(consumer.clone())),
        Arc::new(super::join_history::EntorhinalJoinHistory(consumer.clone())),
        Arc::clone(&db),
    ));
    let (key, state, changed) = registry_marker(Arc::clone(&registry_wake), Arc::clone(&hub_gate));
    let registry_marker = entorhinal_changes::spawn_marker(Arc::clone(&bus), state, key, changed);
    let mut task = ReplicaTask::spawn(Live {
        connect: Arc::new(Ckbus { consumer, bus }),
        db,
        sealer,
        epochs,
        wake,
        epoch_wake,
        registry_wake,
        sharing,
        #[cfg(feature = "memory-replica")]
        health: Arc::new(super::health::Health::new(Arc::clone(&hub_gate))),
        hub_gate,
    });
    task.markers = vec![epoch_marker, registry_marker];
    Some(task)
}

pub(super) fn registry_marker(
    wake: Arc<Notify>,
    gate: Arc<HubGate>,
) -> (&'static str, Arc<WatchState>, impl Fn()) {
    let state =
        WatchState::for_marker_revision("memory sharing checks whether its hub is installed");
    (entorhinal_changes::KEY, Arc::new(state), move || {
        gate.registry_changed();
        wake.notify_one()
    })
}

/// What the task works with.
pub(crate) struct Live {
    pub(crate) connect: Arc<dyn Connect>,
    pub(crate) db: Arc<ContextDb>,
    pub(crate) sealer: Arc<dyn Sealer>,
    /// The hub's fleet epoch record ([`super::epochs`]).
    pub(crate) epochs: Arc<dyn FleetEpochs>,
    /// Signalled by a memory change on this computer.
    pub(crate) wake: Arc<Notify>,
    /// Signalled when Entorhinal's fleet epoch marker changes.
    pub(crate) epoch_wake: Arc<Notify>,
    /// Signalled for every new revision of Entorhinal's registry marker.
    pub(super) registry_wake: Arc<Notify>,
    pub(super) hub_gate: Arc<HubGate>,
    pub(crate) sharing: Arc<Sharing>,
    #[cfg(feature = "memory-replica")]
    pub(crate) health: Arc<super::health::Health>,
}

/// Where the task stands, for logging each change once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Starting,
    NoBox,
    Unavailable,
    NotGranted,
    Failed,
    Connected,
}

/// Logs each change of the task's state once.
struct Reporter {
    phase: Phase,
    /// The reason the last round failed, while rounds keep failing.
    failing: Option<String>,
}

impl Reporter {
    fn new() -> Self {
        Self {
            phase: Phase::Starting,
            failing: None,
        }
    }

    fn refused(&mut self, refusal: &Refusal) {
        let phase = match refusal {
            Refusal::NoBox(_) => Phase::NoBox,
            Refusal::Unavailable(_) => Phase::Unavailable,
            Refusal::NotGranted => Phase::NotGranted,
            Refusal::Failed(_) => Phase::Failed,
        };
        if phase == self.phase {
            return;
        }
        self.phase = phase;
        self.failing = None;
        match refusal {
            Refusal::NoBox(why) => tracing::warn!(
                reason = %why,
                "ck-mc: replica: this computer's box id is unknown; memories are not shared and changes wait in the outbox until the bus names it"
            ),
            Refusal::Unavailable(_) => tracing::info!(
                "ck-mc: replica: the hub is not available (no hub link yet, or the vault's federation signer is not there yet); changes wait in the outbox, and ck-bus is asked again"
            ),
            Refusal::NotGranted => tracing::warn!(
                retry_minutes = %RETRY_MAX.as_secs() / 60,
                "ck-mc: replica: ck-bus does not grant magic-context the hub; changes wait in the outbox and ck-bus is asked again periodically"
            ),
            Refusal::Failed(why) => tracing::warn!(
                error = %why,
                "ck-mc: replica: connecting to the hub failed; changes wait in the outbox and it is tried again"
            ),
        }
    }

    fn connected(&mut self) {
        if self.phase != Phase::Connected {
            self.phase = Phase::Connected;
            tracing::info!(
                "ck-mc: replica: connected to the hub; this computer follows and publishes the memory stream"
            );
        }
    }

    fn round(&mut self, outcome: &Result<Option<usize>, String>) {
        match outcome {
            Ok(None) => {}
            Ok(Some(_)) => {
                if self.failing.take().is_some() {
                    tracing::info!("ck-mc: replica: rounds succeed again");
                }
            }
            Err(error) => {
                if self.failing.as_deref() != Some(error.as_str()) {
                    tracing::warn!(%error, "ck-mc: replica: a round failed; it is tried again");
                    self.failing = Some(error.clone());
                }
            }
        }
    }
}

/// Wait until the task is told to stop, or its handle is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// `work`'s output, or `None` if the task is told to stop first.
async fn unless_stopped<T>(
    stop: &mut watch::Receiver<bool>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = stopped(stop) => None,
        output = work => Some(output),
    }
}

/// How one connection's rounds ended.
enum Ended {
    Stopped,
    /// The connection was replaced: start again on the new one.
    Replaced,
    /// The connection's credential maintenance stopped.
    Closed,
}

impl Live {
    pub(crate) async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut report = Reporter::new();
        let mut upkeep = Upkeep::default();
        let mut recorder = Recorder::default();
        let mut box_id: Option<String> = None;
        let mut attempt = 0;
        loop {
            upkeep.run(&self.db);
            #[cfg(feature = "memory-replica")]
            self.health.refresh(&self.db);
            let refusal = match unless_stopped(&mut stop, self.connect(&mut box_id)).await {
                None => return,
                Some(Err(refusal)) => refusal,
                Some(Ok((box_id, link))) => {
                    attempt = 0;
                    // Watch while rounds are in flight without cancelling a
                    // read or send just to update the status surfaces.
                    let result = tokio::select! {
                        biased;
                        never = self.observe_link(link.as_ref(), &mut recorder) => match never {},
                        result = self.serve(&box_id, link.as_ref(), &mut report, &mut upkeep, &mut stop) => result,
                    };
                    match result {
                        None => return,
                        Some(refusal) => refusal,
                    }
                }
            };
            self.observe(&mut recorder, refusal.sharing_state());
            report.refused(&refusal);
            let pause = retry_after(&refusal, attempt);
            attempt = attempt.saturating_add(1);
            if unless_stopped(&mut stop, tokio::time::sleep(pause))
                .await
                .is_none()
            {
                return;
            }
        }
    }

    fn observe(&self, recorder: &mut Recorder, state: State) {
        self.sharing.set(state);
        recorder.observe(&self.db, state);
    }

    async fn observe_link(&self, link: &dyn Link, recorder: &mut Recorder) -> Infallible {
        let mut changes = link.changes();
        changes.borrow_and_update();
        let mut connection = link.connection_state();
        let mut hub = link.hub();
        loop {
            let connected = *connection.borrow_and_update() == ConnectionState::Connected;
            let state = match link.refusal() {
                Some(refusal) => refusal.sharing_state(),
                None if connected => State::On,
                None => State::Unreachable,
            };
            self.observe(recorder, state);
            tokio::select! {
                changed = changes.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let next = link.hub();
                    report_hub_replacement(hub.as_ref(), next.as_ref());
                    hub = next;
                }
                changed = connection.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                // A credential refusal can gain a more specific reason while
                // the connection is still in the same outage. Read the cached
                // refusal again, but never read the hub identity on this timer.
                () = tokio::time::sleep(IDLE) => {}
            }
        }
        // The serving loop handles stopped credential maintenance.
        std::future::pending().await
    }

    /// The box id, learned once, and a hub connection.
    async fn connect(
        &self,
        box_id: &mut Option<String>,
    ) -> Result<(String, Box<dyn Link>), Refusal> {
        let id = match box_id {
            Some(id) => id.clone(),
            None => {
                let id = self.connect.box_id().await.map_err(Refusal::NoBox)?;
                box_id.insert(id).clone()
            }
        };
        Ok((id, self.connect.connect().await?))
    }

    /// Run rounds on `link` until the task is told to stop (`None`) or the
    /// link ends, with what refused it.
    async fn serve(
        &self,
        box_id: &str,
        link: &dyn Link,
        report: &mut Reporter,
        upkeep: &mut Upkeep,
        stop: &mut watch::Receiver<bool>,
    ) -> Option<Refusal> {
        let mut changes = link.changes();
        changes.borrow_and_update();
        loop {
            let stream = match link.stream() {
                Ok(stream) => stream,
                Err(refusal) => return Some(refusal),
            };
            report.connected();
            let hub = Arc::new(NatsHub::new(stream.stream));
            let replica = Replica::new(
                Arc::clone(&self.db),
                Arc::clone(&hub) as Arc<dyn Hub>,
                Arc::clone(&self.sealer),
                box_id.to_owned(),
            )
            .with_epochs(Arc::clone(&self.epochs));
            let ended = self
                .rounds(
                    &replica,
                    (&hub, stream.hub_id.as_deref()),
                    report,
                    upkeep,
                    &mut changes,
                    stop,
                )
                .await;
            hub.close().await;
            match ended {
                Ended::Stopped => return None,
                Ended::Replaced => {
                    tracing::debug!("ck-mc: replica: the hub connection was replaced");
                }
                Ended::Closed => {
                    return Some(link.stream().err().unwrap_or_else(|| {
                        Refusal::Failed(
                            "the hub connection's credential maintenance stopped".into(),
                        )
                    }))
                }
            }
        }
    }

    /// Rounds on one connection until it is replaced or closed, or the
    /// task is told to stop.
    async fn rounds(
        &self,
        replica: &Replica,
        stream: (&NatsHub, Option<&str>),
        report: &mut Reporter,
        upkeep: &mut Upkeep,
        changes: &mut watch::Receiver<u64>,
        stop: &mut watch::Receiver<bool>,
    ) -> Ended {
        let ended = |changed: Result<(), watch::error::RecvError>| match changed {
            Ok(()) => Ended::Replaced,
            Err(_) => Ended::Closed,
        };
        let mut failures = 0;
        loop {
            upkeep.run(&self.db);
            #[cfg(feature = "memory-replica")]
            self.health.refresh(&self.db);
            let outcome = tokio::select! {
                biased;
                () = stopped(stop) => return Ended::Stopped,
                changed = changes.changed() => return ended(changed),
                outcome = replica.round(&self.hub_gate, stream.1) => outcome,
            };
            report.round(&outcome);
            // After a failed round only time brings the next one, so a
            // stream that stays full or a store that stays busy is not
            // retried at the pace of local writes. A change of the fleet
            // epoch record does, as a message held for its epoch may open
            // now.
            let (retry, normal_idle) = match outcome {
                // While held, ride the existing idle timer as a fallback
                // if the registry notification was missed. Stream activity
                // and local memory writes need not prompt a status retry.
                Ok(None) => (None, false),
                Ok(Some(0)) => {
                    failures = 0;
                    (None, true)
                }
                Ok(Some(_)) => {
                    failures = 0;
                    continue;
                }
                Err(_) => {
                    failures += 1;
                    (Some(round_retry(failures)), false)
                }
            };
            tokio::select! {
                biased;
                () = stopped(stop) => return Ended::Stopped,
                changed = changes.changed() => return ended(changed),
                () = self.wake.notified(), if normal_idle => {}
                () = stream.0.arrival(), if normal_idle => {}
                () = self.epoch_wake.notified() => {}
                () = self.registry_wake.notified() => {}
                () = tokio::time::sleep(retry.unwrap_or(IDLE)) => {}
            }
        }
    }
}
