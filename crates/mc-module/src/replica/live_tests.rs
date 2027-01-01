//! The replica task ([`super::live`]): it waits while the hub is refused,
//! starts again from the stored position on each new connection, logs each
//! change of state once, and stops with the module. The hub is a stream
//! held in memory that delivers to its consumers as a server does.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use cortexkit_bus_client::{ConnectionState, HubRef, HubUnavailableReason};
use cortexkit_bus_trait::{RegisterEntry, RegisterUpdate, Revision, WatchEvent};
use tokio::sync::{watch, Notify};
use tokio::time::Instant;

use super::hub::{Ack, HubMessage, StreamInfo, StreamSpace};
use super::hub_gate::{HubGate, HubStatus, MoveStatus};
use super::live::{
    registry_marker, retry_after, round_retry, Connect, Link, Live, Refusal, ReplicaTask,
    StreamLink, IDLE, RETRY_MAX,
};
use super::nats::{Delivered, Delivery, Fault, Following, HubStream, NatsHub, HEARTBEAT};
use super::test_support::{box_of, TestSealer, Vault, KEY};
use super::Replica;
use crate::context_db::ContextDb;

/// A stream held in memory.
struct Server {
    state: Mutex<ServerState>,
    /// The start of each consumer the task under test made, in order (the
    /// other computer's consumers are not counted).
    follows: Arc<Mutex<Vec<u64>>>,
    /// The newest stored sequence, which consumers wait on.
    stored: watch::Sender<u64>,
    /// Whether publishes are refused as a full stream's are.
    full: AtomicBool,
    info_reads: Mutex<Vec<Instant>>,
    space: Mutex<StreamSpace>,
    unanswered_info: Mutex<Option<Arc<Notify>>>,
    publishes: AtomicUsize,
    closed: AtomicUsize,
    #[cfg(feature = "memory-replica")]
    rollout: AtomicBool,
    #[cfg(feature = "memory-replica")]
    get_calls: AtomicUsize,
}

#[derive(Default)]
struct ServerState {
    messages: Vec<HubMessage>,
    ids: HashMap<String, u64>,
}

impl Server {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            follows: Arc::default(),
            stored: watch::channel(0).0,
            full: AtomicBool::new(false),
            info_reads: Mutex::default(),
            space: Mutex::default(),
            unanswered_info: Mutex::default(),
            publishes: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            #[cfg(feature = "memory-replica")]
            rollout: AtomicBool::new(false),
            #[cfg(feature = "memory-replica")]
            get_calls: AtomicUsize::new(0),
        })
    }

    fn messages(&self) -> usize {
        self.state.lock().unwrap().messages.len()
    }

    fn follows(&self) -> Vec<u64> {
        self.follows.lock().unwrap().clone()
    }

    fn set_space(&self, used_bytes: u64, limit_bytes: u64) {
        *self.space.lock().unwrap() = StreamSpace {
            used_bytes,
            limit_bytes: std::num::NonZeroU64::new(limit_bytes),
        };
    }

    /// The stream as the task under test reaches it.
    fn stream(self: &Arc<Self>) -> Arc<dyn HubStream> {
        Arc::new(Stream(Arc::clone(self), Arc::clone(&self.follows)))
    }

    /// The stream as the other computer reaches it.
    fn other_stream(self: &Arc<Self>) -> Arc<dyn HubStream> {
        Arc::new(Stream(Arc::clone(self), Arc::default()))
    }
}

/// The stream, and where the consumers made on it are recorded.
struct Stream(Arc<Server>, Arc<Mutex<Vec<u64>>>);

#[async_trait]
impl HubStream for Stream {
    async fn publish(
        &self,
        subject: &str,
        message_id: &str,
        payload: Vec<u8>,
    ) -> Result<Ack, Fault> {
        self.0.publishes.fetch_add(1, Ordering::SeqCst);
        let mut state = self.0.state.lock().unwrap();
        if let Some(seq) = state.ids.get(message_id) {
            return Ok(Ack {
                seq: *seq,
                duplicate: true,
            });
        }
        if self.0.full.load(Ordering::SeqCst) {
            return Err(Fault::BytesFull("maximum bytes exceeded".into()));
        }
        let seq = state.messages.len() as u64 + 1;
        state.messages.push(HubMessage {
            seq,
            subject: subject.to_owned(),
            message_id: Some(message_id.to_owned()),
            payload,
        });
        state.ids.insert(message_id.to_owned(), seq);
        drop(state);
        self.0.stored.send_replace(seq);
        Ok(Ack {
            seq,
            duplicate: false,
        })
    }

    async fn info(&self) -> Result<StreamInfo, Fault> {
        self.0.info_reads.lock().unwrap().push(Instant::now());
        let unanswered = self.0.unanswered_info.lock().unwrap().take();
        if let Some(timeout) = unanswered {
            timeout.notified().await;
            return Err(Fault::Failed("the hub did not answer".into()));
        }
        Ok(StreamInfo {
            created: "the live test stream".into(),
            last_seq: self.0.messages() as u64,
            space: *self.0.space.lock().unwrap(),
        })
    }

    async fn get(&self, seq: u64) -> Result<Option<HubMessage>, Fault> {
        #[cfg(feature = "memory-replica")]
        self.0.get_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .0
            .state
            .lock()
            .unwrap()
            .messages
            .iter()
            .find(|m| m.seq == seq)
            .cloned())
    }

    async fn follow(&self, start: u64) -> Result<Following, Fault> {
        self.1.lock().unwrap().push(start);
        let state = self.0.state.lock().unwrap();
        let pending = state.messages.iter().filter(|m| m.seq >= start).count() as u64;
        Ok(Following {
            pending,
            delivery: Box::new(Consumer {
                server: Arc::clone(&self.0),
                stored: self.0.stored.subscribe(),
                next_seq: start,
                consumer_seq: 0,
                quiet_since: Instant::now(),
            }),
        })
    }

    #[cfg(feature = "memory-replica")]
    async fn rollout_info(&self, stream: &str) -> Result<Option<super::nats::RolloutInfo>, Fault> {
        use super::nats::{RolloutInfo, STREAM};
        use cortexkit_bus_naming::federation::HUB_MEMORY_BOX_STREAM;

        if !self.0.rollout.load(Ordering::SeqCst) {
            return Ok(None);
        }
        match stream {
            STREAM => Ok(Some(RolloutInfo {
                info: self.info().await?,
                messages: self.0.messages() as u64,
                sealed: true,
            })),
            HUB_MEMORY_BOX_STREAM => Ok(Some(RolloutInfo {
                info: StreamInfo {
                    created: "the live test mailbox".into(),
                    last_seq: 0,
                    space: Default::default(),
                },
                messages: 0,
                sealed: false,
            })),
            _ => panic!("unexpected rollout stream {stream}"),
        }
    }
}

/// A consumer of [`Server`]: every message from its start on, then a
/// heartbeat each [`HEARTBEAT`] it has nothing to send.
struct Consumer {
    server: Arc<Server>,
    stored: watch::Receiver<u64>,
    next_seq: u64,
    consumer_seq: u64,
    quiet_since: Instant,
}

impl Consumer {
    fn take(&mut self) -> Option<Delivered> {
        let state = self.server.state.lock().unwrap();
        let message = state
            .messages
            .iter()
            .find(|m| m.seq >= self.next_seq)?
            .clone();
        self.next_seq = message.seq + 1;
        self.consumer_seq += 1;
        self.quiet_since = Instant::now();
        let pending = state
            .messages
            .iter()
            .filter(|m| m.seq >= self.next_seq)
            .count() as u64;
        Some(Delivered::Message {
            message,
            consumer_seq: self.consumer_seq,
            pending,
        })
    }
}

#[async_trait]
impl Delivery for Consumer {
    async fn next(&mut self, wait: Duration) -> Result<Option<Delivered>, Fault> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(delivered) = self.take() {
                return Ok(Some(delivered));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let beat = self.quiet_since + HEARTBEAT;
            tokio::select! {
                _ = self.stored.changed() => {}
                () = tokio::time::sleep_until(deadline.min(beat)) => {
                    if Instant::now() >= beat {
                        self.quiet_since = Instant::now();
                        return Ok(Some(Delivered::Heartbeat {
                            last_consumer_seq: Some(self.consumer_seq),
                            flow_control: None,
                        }));
                    }
                }
            }
        }
    }

    async fn answer(&mut self, _subject: &str) -> Result<(), Fault> {
        Ok(())
    }

    async fn close(self: Box<Self>) {
        self.server.closed.fetch_add(1, Ordering::SeqCst);
    }
}

/// One connection handed out, which a test can replace or close.
struct LinkState {
    changes: Mutex<Option<watch::Sender<u64>>>,
    refused: Mutex<Option<Refusal>>,
    connection: watch::Sender<ConnectionState>,
    hub_reads: AtomicUsize,
}

impl LinkState {
    /// The bus client replaced the connection.
    fn replace(&self) {
        if let Some(changes) = self.changes.lock().unwrap().as_ref() {
            changes.send_modify(|count| *count += 1);
        }
    }

    /// The connection's credential maintenance stopped after `refusal`.
    fn close(&self, refusal: Refusal) {
        *self.refused.lock().unwrap() = Some(refusal);
        self.changes.lock().unwrap().take();
    }
}

struct FakeLink {
    state: Arc<LinkState>,
    changes: watch::Receiver<u64>,
    server: Arc<Server>,
}

impl Link for FakeLink {
    fn stream(&self) -> Result<StreamLink, Refusal> {
        match self.state.refused.lock().unwrap().clone() {
            Some(refusal) => Err(refusal),
            None => Ok(StreamLink {
                stream: self.server.stream(),
                hub_id: Some(TEST_HUB.into()),
            }),
        }
    }

    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.clone()
    }

    fn connection_state(&self) -> watch::Receiver<ConnectionState> {
        self.state.connection.subscribe()
    }

    fn hub(&self) -> Option<HubRef> {
        self.state.hub_reads.fetch_add(1, Ordering::SeqCst);
        None
    }

    fn refusal(&self) -> Option<Refusal> {
        self.state.refused.lock().unwrap().clone()
    }
}

/// ck-bus as a script: the refusals to answer first, then connections.
struct Fake {
    server: Arc<Server>,
    refusals: Mutex<VecDeque<Refusal>>,
    /// When each ask came, and how many messages the stream held then.
    asked: Mutex<Vec<(Instant, usize)>>,
    links: Mutex<Vec<Arc<LinkState>>>,
    /// How many more asks for the box id find no local bus.
    without_bus: AtomicUsize,
}

impl Fake {
    fn new(server: &Arc<Server>, refusals: Vec<Refusal>) -> Arc<Self> {
        Arc::new(Self {
            server: Arc::clone(server),
            refusals: Mutex::new(refusals.into()),
            asked: Mutex::default(),
            links: Mutex::default(),
            without_bus: AtomicUsize::new(0),
        })
    }

    fn asks(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    /// The time between one ask and the next.
    fn gaps(&self) -> Vec<Duration> {
        let asked = self.asked.lock().unwrap();
        asked.windows(2).map(|pair| pair[1].0 - pair[0].0).collect()
    }

    fn link(&self, n: usize) -> Arc<LinkState> {
        Arc::clone(&self.links.lock().unwrap()[n])
    }
}

#[async_trait]
impl Connect for Fake {
    async fn box_id(&self) -> Result<String, String> {
        let left = self.without_bus.load(Ordering::SeqCst);
        if left > 0 {
            self.without_bus.store(left - 1, Ordering::SeqCst);
            return Err("no bus".into());
        }
        Ok(box_of(1))
    }

    async fn connect(&self) -> Result<Box<dyn Link>, Refusal> {
        self.asked
            .lock()
            .unwrap()
            .push((Instant::now(), self.server.messages()));
        if let Some(refusal) = self.refusals.lock().unwrap().pop_front() {
            return Err(refusal);
        }
        let (changes, receiver) = watch::channel(0);
        let state = Arc::new(LinkState {
            changes: Mutex::new(Some(changes)),
            refused: Mutex::new(None),
            connection: watch::channel(ConnectionState::Connected).0,
            hub_reads: AtomicUsize::new(0),
        });
        self.links.lock().unwrap().push(Arc::clone(&state));
        Ok(Box::new(FakeLink {
            state,
            changes: receiver,
            server: Arc::clone(&self.server),
        }))
    }
}

fn store() -> (Arc<ContextDb>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    (db, dir)
}

/// Write a project memory of `pj-a` as a writer outside the engine would.
fn remember(db: &ContextDb, content: &str) {
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES ('project', 'pj-a', 'swe:architecture', 'ARCHITECTURE', ?1, ?2, 1, 1, 1, 1)",
            rusqlite::params![content, crate::memory_writes::normalized_hash(content)],
        )
        .unwrap()
    });
}

fn memories(db: &ContextDb) -> i64 {
    db.with_connection(|conn| {
        conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .unwrap()
    })
}

fn outbox(db: &ContextDb) -> Vec<String> {
    db.with_connection(|conn| {
        conn.prepare("SELECT state FROM replica_outbox ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    })
}

/// Whether every outbox row was sent: published, or settled and gone
/// once the stream delivered it back.
fn sent(db: &ContextDb) -> bool {
    outbox(db).iter().all(|state| state == "published")
}

/// Wait, in the test's paused time, until `what` holds.
async fn until(what: impl Fn() -> bool) {
    let start = Instant::now();
    while !what() {
        assert!(
            start.elapsed() < Duration::from_secs(3600),
            "never happened"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

const TEST_HUB: &str = "fixture hub";

struct TestMoveStatus {
    installed: AtomicBool,
    reads: AtomicUsize,
}

impl TestMoveStatus {
    fn new(installed: bool) -> Arc<Self> {
        Arc::new(Self {
            installed: AtomicBool::new(installed),
            reads: AtomicUsize::new(0),
        })
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MoveStatus for TestMoveStatus {
    async fn read(&self) -> Option<HubStatus> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Some(HubStatus {
            state: if self.installed.load(Ordering::SeqCst) {
                "installed"
            } else {
                "join_pending"
            }
            .into(),
            installed_hub_id: Some(TEST_HUB.into()),
        })
    }
}

fn start(fake: &Arc<Fake>, db: &Arc<ContextDb>, wake: &Arc<Notify>) -> ReplicaTask {
    start_with_status(
        fake,
        db,
        wake,
        Arc::new(Notify::new()),
        Arc::new(HubGate::new(TestMoveStatus::new(true))),
    )
}

fn start_with_status(
    fake: &Arc<Fake>,
    db: &Arc<ContextDb>,
    wake: &Arc<Notify>,
    registry_wake: Arc<Notify>,
    hub_gate: Arc<HubGate>,
) -> ReplicaTask {
    ReplicaTask::spawn(live_with_status(fake, db, wake, registry_wake, hub_gate))
}

fn live_with_status(
    fake: &Arc<Fake>,
    db: &Arc<ContextDb>,
    wake: &Arc<Notify>,
    registry_wake: Arc<Notify>,
    hub_gate: Arc<HubGate>,
) -> Live {
    Live {
        connect: Arc::clone(fake) as Arc<dyn Connect>,
        db: Arc::clone(db),
        sealer: TestSealer::new(KEY, 1),
        epochs: Arc::new(super::epochs::UnknownEpochs),
        wake: Arc::clone(wake),
        epoch_wake: Arc::new(Notify::new()),
        registry_wake,
        sharing: Arc::default(),
        #[cfg(feature = "memory-replica")]
        health: Arc::new(super::health::Health::new(Arc::clone(&hub_gate))),
        hub_gate,
    }
}

/// Another computer on the same stream, publishing through the hub
/// without a task of its own.
async fn other_computer_shares(server: &Arc<Server>, db: &Arc<ContextDb>) {
    let replica = Replica::new(
        Arc::clone(db),
        Arc::new(NatsHub::new(server.other_stream())),
        TestSealer::new(KEY, 1),
        box_of(2),
    );
    while replica.run_round().await.unwrap() > 0 {}
}

#[cfg(feature = "memory-replica")]
fn live_rollout(server: &Arc<Server>, db: &Arc<ContextDb>) -> (Live, super::change_over::Legacy) {
    use super::change_over::{Legacy, ScriptedCall, ScriptedManagement};

    let fake = Fake::new(server, vec![]);
    let live = live_with_status(
        &fake,
        db,
        &Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(HubGate::new(TestMoveStatus::new(true))),
    );
    let script = ScriptedManagement::new([Some(true), Some(true)], [ScriptedCall::ReadNotHub]);
    // On the first day of a capable install, the task can drain but must
    // leave the database format untouched so an undo is still possible.
    let rollout = Legacy::fixture(crate::memory_writes::now_ms(), script.manager());
    (live, rollout)
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn change_over_live_loop_drains_but_never_attempts_an_old_send() {
    let server = Server::new();
    let (writer, _writer_dir) = store();
    remember(&writer, "From the old hub before the seal.");
    other_computer_shares(&server, &writer).await;
    let calls = server.publishes.load(Ordering::SeqCst);
    server.rollout.store(true, Ordering::SeqCst);
    server.full.store(true, Ordering::SeqCst);
    let (db, _dir) = store();
    remember(&db, "This must stay pending during the drain.");
    let (live, mut rollout) = live_rollout(&server, &db);
    let (stop, receiver) = watch::channel(false);
    let running = tokio::spawn(async move { live.run_rollout(receiver, Some(&mut rollout)).await });
    until(|| memories(&db) == 2).await;
    // An ordinary round would attempt to send the local memory now, even though
    // the sealed stream refuses it. Sleeping lets the loop run until it's idle;
    // only advancing the clock would end the test before that round.
    tokio::time::sleep(Duration::from_secs(5)).await;
    stop.send_replace(true);
    running.await.unwrap();
    assert_eq!(server.publishes.load(Ordering::SeqCst), calls);
    assert_eq!(outbox(&db), ["pending"]);
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn change_over_live_loop_reopens_rereads_when_a_key_arrives_while_idle() {
    let server = Server::new();
    let (writer, _writer_dir) = store();
    remember(&writer, "Recover this row when the key arrives.");
    let source = Replica::new(
        writer,
        Arc::new(NatsHub::new(server.other_stream())),
        TestSealer::new(KEY, 2),
        box_of(2),
    );
    while source.run_round().await.unwrap() > 0 {}
    server.rollout.store(true, Ordering::SeqCst);
    let (db, _dir) = store();
    db.with_connection(|conn| conn.execute_batch(
        "UPDATE replica_state SET stream_seq=1,stream_created='the live test stream';
         INSERT INTO replica_rejects(stream_seq,subject,reason,recorded_at) VALUES (1,'memory','unread by ck-mc old: unknown body',1);"
    )).unwrap();
    let (mut live, mut rollout) = live_rollout(&server, &db);
    let key = live.epoch_wake.clone();
    let vault = Vault::new(&[1], ("fleet_epoch_unavailable", "transient"));
    live.sealer = vault.clone();
    let before = server.get_calls.load(Ordering::SeqCst);
    let (stop, receiver) = watch::channel(false);
    let running = tokio::spawn(async move { live.run_rollout(receiver, Some(&mut rollout)).await });
    until(|| server.get_calls.load(Ordering::SeqCst) >= before + 2).await;
    assert_eq!(memories(&db), 0);
    tokio::time::advance(Duration::from_secs(1)).await;
    vault.receive(2);
    key.notify_one();
    tokio::time::timeout(Duration::from_secs(5), until(|| memories(&db) == 1))
        .await
        .expect("the idle loop must reopen the previous unread row on key notification");
    stop.send_replace(true);
    running.await.unwrap();
}

#[test]
fn the_hub_is_asked_again_after_five_seconds_doubling_to_five_minutes() {
    let seconds = |refusal: &Refusal| {
        (0..8)
            .map(|attempt| retry_after(refusal, attempt).as_secs())
            .collect::<Vec<_>>()
    };
    for refusal in [
        Refusal::Unavailable(HubUnavailableReason::Unreachable),
        Refusal::Failed("timed out".into()),
    ] {
        assert_eq!(seconds(&refusal), [5, 10, 20, 40, 80, 160, 300, 300]);
    }
    assert_eq!(seconds(&Refusal::NotGranted), [300; 8]);
    assert_eq!(seconds(&Refusal::NoBox("no bus".into())), [10; 8]);
    assert_eq!(
        (1..8).map(|n| round_retry(n).as_secs()).collect::<Vec<_>>(),
        [2, 4, 8, 16, 32, 60, 60]
    );
}

#[tokio::test(start_paused = true)]
async fn change_over_stops_the_old_live_task_before_it_asks_for_a_box() {
    use mc_db::shared_store::change_over::{begin, OldStream};

    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    begin(
        &db,
        OldStream {
            last_seq: 0,
            gap: false,
        },
    )
    .unwrap();
    let live = live_with_status(
        &fake,
        &db,
        &Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(HubGate::new(TestMoveStatus::new(true))),
    );
    let (_stop, receiver) = watch::channel(false);

    tokio::time::timeout(Duration::from_secs(1), live.run(receiver))
        .await
        .expect("the legacy task must exit without waiting for its stop signal");
    assert_eq!(fake.asks(), 0);
}

/// After a restart the vault can stay closed for hours. The hub is asked
/// within ten seconds of the bus being there, and then as after any start.
#[tokio::test(start_paused = true)]
async fn a_long_wait_for_the_local_bus_does_not_make_the_waits_for_the_hub_longer() {
    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::Failed("timed out".into()); 2]);
    fake.without_bus.store(100, Ordering::SeqCst);
    let (db, _dir) = store();
    let begun = Instant::now();
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 3).await;
    assert_eq!(
        fake.asked.lock().unwrap()[0].0 - begun,
        Duration::from_secs(1_000)
    );
    assert_eq!(
        fake.gaps(),
        [Duration::from_secs(5), Duration::from_secs(10)]
    );
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn while_the_hub_is_unavailable_nothing_is_sent_and_the_wait_is_logged_once() {
    let log = crate::test_log::capture();
    let server = Server::new();
    let fake = Fake::new(
        &server,
        vec![Refusal::Unavailable(HubUnavailableReason::Unreachable); 4],
    );
    let (db, _dir) = store();
    remember(&db, "Tabs, not spaces.");
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 5).await;
    assert_eq!(
        fake.gaps(),
        [5, 10, 20, 40].map(Duration::from_secs),
        "five seconds, doubling"
    );
    assert!(
        fake.asked
            .lock()
            .unwrap()
            .iter()
            .all(|(_, stored)| *stored == 0),
        "nothing was sent before the hub was there"
    );
    until(|| server.messages() == 1).await;
    task.stop().await;
    assert!(sent(&db), "{:?}", outbox(&db));
    assert_eq!(log.count("the hub is not available"), 1, "{}", log.text());
    assert_eq!(log.count("connected to the hub"), 1, "{}", log.text());
}

#[tokio::test(start_paused = true)]
async fn a_refused_grant_is_asked_about_every_five_minutes_and_stopping_does_not_wait_for_it() {
    let log = crate::test_log::capture();
    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted; 3]);
    let (db, _dir) = store();
    remember(&db, "Tabs, not spaces.");
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 3).await;
    assert_eq!(fake.gaps(), [RETRY_MAX, RETRY_MAX]);
    let stopping = Instant::now();
    task.stop().await;
    assert!(stopping.elapsed() < Duration::from_secs(1));
    tokio::time::sleep(RETRY_MAX * 2).await;
    assert_eq!(fake.asks(), 3, "a stopped task asks no more");
    assert_eq!(server.messages(), 0);
    assert_eq!(outbox(&db), ["pending"]);
    assert_eq!(
        log.count("does not grant magic-context the hub"),
        1,
        "{}",
        log.text()
    );
}

#[tokio::test(start_paused = true)]
async fn a_new_connection_reads_on_from_the_stored_position() {
    let server = Server::new();
    server.set_space(200, 400);
    let (b, _b_dir) = store();
    for content in ["One.", "Two.", "Three."] {
        remember(&b, content);
    }
    other_computer_shares(&server, &b).await;
    assert_eq!(server.messages(), 3);
    let fake = Fake::new(&server, Vec::new());
    let (a, _a_dir) = store();
    let task = start(&fake, &a, &Arc::new(Notify::new()));
    until(|| memories(&a) == 3).await;
    assert_eq!(server.follows(), [1]);
    let store_id = || a.with_connection(|conn| super::store_id(conn).unwrap());
    let original = store_id();
    server.set_space(300, 600);
    fake.link(0).replace();
    until(|| server.follows().len() == 2).await;
    assert_eq!(
        server.follows(),
        [1, 4],
        "changed sizes do not reset the position"
    );
    assert_eq!(
        store_id(),
        original,
        "the same creation time keeps the store id"
    );
    #[cfg(feature = "memory-replica")]
    assert_eq!(task.health.space().unwrap().space.used_bytes, 300);
    remember(&b, "Four.");
    other_computer_shares(&server, &b).await;
    until(|| memories(&a) == 4).await;
    task.stop().await;
    assert_eq!(server.follows(), [1, 4]);
    assert_eq!(memories(&a), 4, "nothing applied twice");
    assert_eq!(fake.asks(), 1, "a replaced connection needs no new ask");
    assert_eq!(server.closed.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn when_the_connections_maintenance_stops_the_hub_is_asked_for_again() {
    let log = crate::test_log::capture();
    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| server.follows().len() == 1).await;
    let closed = Instant::now();
    fake.link(0)
        .close(Refusal::Unavailable(HubUnavailableReason::Unreachable));
    until(|| server.follows().len() == 2).await;
    task.stop().await;
    assert_eq!(fake.asks(), 2);
    assert_eq!(
        fake.asked.lock().unwrap()[1].0 - closed,
        Duration::from_secs(5)
    );
    assert_eq!(log.count("the hub is not available"), 1, "{}", log.text());
    assert_eq!(log.count("connected to the hub"), 2, "{}", log.text());
}

/// Neither computer keeps the text of a memory that was deleted for good: not
/// the one that only learns of it, where no command empties the log, and not
/// the one that deleted it, where the text had left through the outbox long
/// before. Its words leave the search index, too.
#[tokio::test(start_paused = true)]
async fn a_deletion_for_good_leaves_the_text_in_no_file_of_either_computer() {
    use crate::memory_writes::person;
    const SECRET: &str = "zqbarnropezq";
    fn copies(db: &ContextDb) -> usize {
        let count = |file: std::path::PathBuf| {
            let bytes = std::fs::read(file).unwrap_or_default();
            let text = SECRET.as_bytes();
            bytes.windows(text.len()).filter(|at| *at == text).count()
        };
        count(db.path.clone()) + count(db.path.with_extension("db-wal"))
    }

    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let ((here, _dir), (there, _other_dir)) = (store(), store());
    let task = start(&fake, &here, &Arc::new(Notify::new()));
    for content in ["Tabs, not spaces.", SECRET, "The barn door sticks."] {
        remember(&there, content);
        other_computer_shares(&server, &there).await;
    }
    until(|| memories(&here) == 3).await;
    assert!(copies(&here) > 0 && copies(&there) > 0);

    let owner = person::OwnerRef {
        level: "project".into(),
        owner_id: "pj-a".into(),
    };
    let rows = [there.with_connection(|conn| {
        let id = conn
            .query_row(
                "SELECT id FROM memories WHERE content = ?1",
                [SECRET],
                |row| row.get(0),
            )
            .unwrap();
        let row = crate::memory_writes::get_memory(conn, id).unwrap().unwrap();
        person::DeleteTarget::from(&row)
    })];
    let approval =
        crate::user_commands::delete_approval::approve_memories_for_test(&owner, &rows, "barn")
            .await;
    there
        .with_connection(|conn| person::delete(conn, &owner, &rows, approval, "barn"))
        .unwrap();
    crate::retire::wal::reset_erased_context(&there.path);
    other_computer_shares(&server, &there).await;
    until(|| memories(&here) == 2).await;
    // Every look reads both files, which is too slow for the many that `until` takes.
    for _ in 0..200 {
        if copies(&here) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!((copies(&here), copies(&there)), (0, 0));
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_memory_change_here_starts_the_next_round_at_once() {
    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let wake = Arc::new(Notify::new());
    db.wake_replica_on_memory_changes(Arc::clone(&wake));
    let task = start(&fake, &db, &wake);
    until(|| server.follows().len() == 1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let written = Instant::now();
    remember(&db, "Tabs, not spaces.");
    db.changed(crate::app_read::Change::project_memories("pj-a"));
    until(|| server.messages() == 1).await;
    assert!(written.elapsed() < IDLE / 10, "{:?}", written.elapsed());
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_full_stream_is_logged_once_and_its_end_once() {
    let log = crate::test_log::capture();
    let server = Server::new();
    server.set_space(96, 100);
    server.full.store(true, Ordering::SeqCst);
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    remember(&db, "Tabs, not spaces.");
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| server.publishes.load(Ordering::SeqCst) >= 1).await;
    #[cfg(feature = "memory-replica")]
    {
        let report = health_report_with_sharing(task.health.clone(), task.sharing.get());
        assert_eq!(report.status, subc_client_rs::HealthStatus::Degraded);
        assert_eq!(report.summary.as_deref(), Some("Changes to memories no longer reach your other computers, because the hub's space for shared memories is full."));
    }
    until(|| server.publishes.load(Ordering::SeqCst) >= 5).await;
    assert_eq!(outbox(&db), ["sending"], "the row waits");
    assert_eq!(server.messages(), 0);
    server.full.store(false, Ordering::SeqCst);
    until(|| server.messages() == 1).await;
    until(|| sent(&db)).await;
    #[cfg(feature = "memory-replica")]
    assert!(
        health_report_with_sharing(task.health.clone(), task.sharing.get())
            .summary
            .unwrap()
            .starts_with("The hub is almost out of space")
    );
    task.stop().await;
    assert_eq!(log.count(super::nats::STREAM_FULL), 1, "{}", log.text());
    assert_eq!(log.count("rounds succeed again"), 1, "{}", log.text());
}

#[tokio::test(start_paused = true)]
async fn stopping_ends_the_task_and_removes_the_consumer() {
    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| server.follows().len() == 1).await;
    let stopping = Instant::now();
    task.stop().await;
    assert!(stopping.elapsed() < Duration::from_secs(1));
    assert_eq!(server.closed.load(Ordering::SeqCst), 1);
    tokio::time::sleep(IDLE * 10).await;
    assert_eq!(server.follows(), [1], "a stopped task reads no more");
    assert_eq!(fake.asks(), 1);
}

/// A message held because this computer's vault doesn't hold its epoch yet
/// is read again as soon as Entorhinal's fleet epoch marker changes, not
/// only after the growing pause between failed rounds.
#[tokio::test(start_paused = true)]
async fn a_held_message_is_read_again_when_the_epoch_marker_changes() {
    let server = Server::new();
    let (b, _b_dir) = store();
    remember(&b, "Sealed under epoch two.");
    let other = Replica::new(
        Arc::clone(&b),
        Arc::new(NatsHub::new(server.other_stream())),
        Vault::new(&[2], ("fleet_epoch_unavailable", "transient")),
        box_of(2),
    );
    while other.run_round().await.unwrap() > 0 {}
    assert_eq!(server.messages(), 1);
    let fake = Fake::new(&server, Vec::new());
    let (a, _a_dir) = store();
    let vault = Vault::new(&[1], ("fleet_epoch_unavailable", "transient"));
    let epoch_wake = Arc::new(Notify::new());
    let task = ReplicaTask::spawn(Live {
        connect: Arc::clone(&fake) as Arc<dyn Connect>,
        db: Arc::clone(&a),
        sealer: Arc::clone(&vault) as _,
        epochs: Arc::new(super::epochs::UnknownEpochs),
        wake: Arc::new(Notify::new()),
        epoch_wake: Arc::clone(&epoch_wake),
        registry_wake: Arc::new(Notify::new()),
        hub_gate: Arc::new(HubGate::new(TestMoveStatus::new(true))),
        sharing: Arc::default(),
        #[cfg(feature = "memory-replica")]
        health: Arc::default(),
    });
    // Four failed rounds: the next would wait sixteen seconds.
    until(|| vault.opens.load(Ordering::SeqCst) >= 4).await;
    assert_eq!(memories(&a), 0, "the held message is not applied");
    vault.receive(2);
    let marked = Instant::now();
    epoch_wake.notify_one();
    until(|| memories(&a) == 1).await;
    assert!(
        marked.elapsed() < Duration::from_secs(1),
        "{:?}",
        marked.elapsed()
    );
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_registry_revision_wakes_a_hub_hold_even_with_unchanged_bytes() {
    let log = crate::test_log::capture();
    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    remember(&db, "Waiting during the join.");
    let status = TestMoveStatus::new(false);
    let gate = Arc::new(HubGate::new(status.clone()));
    let wake = Arc::new(Notify::new());
    let (key, watch, changed) = registry_marker(Arc::clone(&wake), gate.clone());
    assert_eq!(key, "registry");
    let put = |key: &str, rev| {
        crate::entorhinal_changes::observe(
            &watch,
            "registry",
            WatchEvent::Update(RegisterUpdate::Put(RegisterEntry {
                key: key.to_owned(),
                value: b"same registry marker bytes".to_vec(),
                revision: Revision(rev),
            })),
            &changed,
        );
    };
    put(key, 1);
    let task = start_with_status(&fake, &db, &Arc::new(Notify::new()), wake, gate);
    until(|| status.reads() >= 2).await;
    assert_eq!(server.messages(), 0);

    status.installed.store(true, Ordering::SeqCst);
    let reads = status.reads();
    put("fleet_epoch", 2);
    put(key, 1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        status.reads(),
        reads,
        "unrelated key and duplicate revision do not wake"
    );
    let marked = Instant::now();
    put(key, 2);
    until(|| server.messages() == 1).await;
    assert!(
        marked.elapsed() < Duration::from_secs(1),
        "did not wait for the idle timer"
    );
    task.stop().await;
    assert_eq!(
        log.count("memory sharing is waiting for the installed hub"),
        1,
        "{}",
        log.text()
    );
    assert_eq!(
        log.count("memory sharing resumed for the installed hub"),
        1,
        "{}",
        log.text()
    );
    assert_eq!(log.count("a round failed"), 0, "{}", log.text());
    let text = log.text();
    assert!(
        text.contains("join_pending")
            && text.contains("stream_hub_id")
            && text.contains("installed_hub_id"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_hub_hold_rechecks_on_idle_without_a_marker_and_adds_no_steady_timer() {
    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    remember(&db, "Waiting for a status recheck.");
    let status = TestMoveStatus::new(false);
    let started = Instant::now();
    let task = start_with_status(
        &fake,
        &db,
        &Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(HubGate::new(status.clone())),
    );
    until(|| status.reads() == 1).await;
    assert_eq!(server.messages(), 0);
    assert!(server.info_reads.lock().unwrap().is_empty());
    status.installed.store(true, Ordering::SeqCst);
    tokio::time::sleep_until(started + IDLE - Duration::from_secs(1)).await;
    assert_eq!(status.reads(), 1);
    assert_eq!(server.messages(), 0);
    until(|| server.messages() == 1 && outbox(&db).is_empty()).await;
    assert!(
        started.elapsed() < IDLE + Duration::from_secs(1),
        "no marker was delivered"
    );

    // Let the first empty round finish counting its send boundary before
    // measuring how long the task idles after it.
    let startup_reads = 1 + 4 + 3 + 3; // hold, join and send, read-back, empty round
    until(|| status.reads() >= startup_reads).await;
    let idle = Instant::now();
    let reads = status.reads();
    tokio::time::sleep(IDLE - Duration::from_secs(1)).await;
    assert_eq!(
        status.reads(),
        reads,
        "there is no extra status timer after admission"
    );
    until(|| status.reads() >= reads + 3).await;
    assert_eq!(
        status.reads(),
        reads + 3,
        "the ordinary idle round reads status at admission and both batch boundaries"
    );
    assert!(idle.elapsed() < IDLE + Duration::from_secs(1));
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
fn health_report(health: Arc<super::health::Health>) -> subc_client_rs::HealthReport {
    health_report_with_sharing(health, super::sharing::State::default())
}

#[cfg(feature = "memory-replica")]
pub(super) fn health_report_with_sharing(
    health: Arc<super::health::Health>,
    sharing: super::sharing::State,
) -> subc_client_rs::HealthReport {
    crate::health::Health {
        context_found_version: Some(i64::from(crate::context_db::SCHEMA_VERSION)),
        sessions_found_version: Some(crate::store::SCHEMA_VERSION),
        session_count: 0,
        refused_reads: None,
        dreamer_enabled: false,
        bus_connected: false,
        bus_unreachable: false,
        sharing,
        settings_source: crate::config::SettingsSource::Unmanaged,
        join_history_conflict: None,
        replica: Some(health),
    }
    .report()
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn hub_space_warning_disappears_when_the_link_is_unreachable() {
    use super::sharing::State;

    let server = Server::new();
    server.set_space(96, 100);
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| !server.follows().is_empty()).await;
    let report = || health_report_with_sharing(task.health.clone(), task.sharing.get());
    assert_eq!(task.sharing.get(), State::On);
    assert!(report().summary.unwrap().contains("(96%)"));

    fake.link(0)
        .connection
        .send_replace(ConnectionState::Reconnecting { since_unix_ms: 1 });
    until(|| task.sharing.get() == State::Unreachable).await;
    let unreachable = report();
    assert_eq!(unreachable.metrics.unwrap()["replica_hub_used_bytes"], 96);
    assert_eq!(unreachable.summary, None);
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn hub_space_warning_disappears_during_a_new_hub_hold() {
    use super::sharing::State;

    let server = Server::new();
    server.set_space(96, 100);
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let status = TestMoveStatus::new(true);
    let gate = Arc::new(HubGate::new(status.clone()));
    let registry_wake = Arc::new(Notify::new());
    let task = start_with_status(
        &fake,
        &db,
        &Arc::new(Notify::new()),
        registry_wake.clone(),
        gate.clone(),
    );
    until(|| !server.follows().is_empty()).await;
    let report = || health_report_with_sharing(task.health.clone(), task.sharing.get());
    assert!(report().summary.unwrap().contains("(96%)"));

    status.installed.store(false, Ordering::SeqCst);
    gate.registry_changed();
    registry_wake.notify_one();
    until(|| task.health.hub_hold_age().is_some()).await;
    assert_eq!(task.sharing.get(), State::On);
    let held = report();
    let metrics = held.metrics.unwrap();
    assert_eq!(metrics["replica_hub_used_bytes"], 96);
    assert_eq!(metrics["replica_hub_state_holds"], 1);
    assert_eq!(held.summary, None);
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn stopping_the_task_clears_the_reported_full_stream() {
    use super::sharing::State;

    let server = Server::new();
    server.full.store(true, Ordering::SeqCst);
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    remember(&db, "A change the full hub refused.");
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    let health = task.health.clone();
    let sharing = task.sharing.clone();
    until(|| server.publishes.load(Ordering::SeqCst) != 0).await;
    assert_eq!(sharing.get(), State::On);
    assert!(health_report_with_sharing(health.clone(), sharing.get())
        .summary
        .unwrap()
        .contains("space for shared memories is full"));

    task.stop().await;
    assert_eq!(sharing.get(), State::On);
    assert_eq!(
        health_report_with_sharing(health, sharing.get()).summary,
        None
    );
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn hub_space_warnings_use_the_reported_limit_and_round_down() {
    use super::sharing::State;
    use subc_client_rs::HealthStatus;

    let caution = |percent| {
        format!("The hub has used {percent}% of the space for shared memories. When it is full, changes to memories no longer reach your other computers.")
    };
    let almost_full = |percent| {
        format!("The hub is almost out of space for shared memories ({percent}%). When it is full, changes to memories no longer reach your other computers.")
    };
    for (used, limit, expected) in [
        (749, 1000, None),
        (750, 1000, Some(caution(75))),
        (789, 1000, Some(caution(78))),
        (949, 1000, Some(caution(94))),
        (950, 1000, Some(almost_full(95))),
        (969, 1000, Some(almost_full(96))),
        (969, 0, None),
    ] {
        let server = Server::new();
        server.set_space(used, limit);
        let fake = Fake::new(&server, Vec::new());
        let (db, _dir) = store();
        let task = start(&fake, &db, &Arc::new(Notify::new()));
        until(|| !server.follows().is_empty()).await;
        let report = health_report_with_sharing(task.health.clone(), task.sharing.get());
        assert_eq!(task.sharing.get(), State::On);
        assert_eq!(
            report.status,
            if expected.is_some() {
                HealthStatus::Degraded
            } else {
                HealthStatus::Ok
            }
        );
        assert_eq!(report.summary, expected);
        let metrics = report.metrics.unwrap();
        assert_eq!(metrics["replica_hub_used_bytes"], used);
        assert_eq!(
            metrics["replica_hub_limit_bytes"],
            serde_json::json!((limit != 0).then_some(limit))
        );
        assert_eq!(metrics["replica_hub_space_sample_age_seconds"], 0);

        let off = health_report_with_sharing(task.health.clone(), State::Disabled);
        assert_eq!(off.status, HealthStatus::Ok);
        assert_eq!(off.summary, None);
        let metrics = off.metrics.unwrap();
        assert_eq!(
            metrics.get("replica_hub_used_bytes"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            metrics.get("replica_hub_limit_bytes"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            metrics.get("replica_hub_space_sample_age_seconds"),
            Some(&serde_json::Value::Null)
        );
        task.stop().await;
    }
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn hourly_space_probes_never_hold_a_round_and_missing_answers_keep_the_sample() {
    const HOUR: Duration = Duration::from_secs(60 * 60);
    let server = Server::new();
    server.set_space(789, 1000);
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let wake = Arc::new(Notify::new());
    let task = start(&fake, &db, &wake);
    let report = || health_report_with_sharing(task.health.clone(), task.sharing.get());
    until(|| !server.follows().is_empty()).await;
    let info_reads = || server.info_reads.lock().unwrap().clone();
    let startup = info_reads();
    assert_eq!(
        startup.len(),
        2,
        "the join and new consumer still check the stream"
    );
    let started = *startup.last().unwrap();

    server.set_space(969, 1000);
    let unanswered = Arc::new(Notify::new());
    *server.unanswered_info.lock().unwrap() = Some(unanswered.clone());
    tokio::time::sleep_until(started + HOUR - Duration::from_secs(1)).await;
    assert_eq!(info_reads(), startup, "idle rounds must not probe early");
    tokio::time::sleep_until(started + HOUR).await;
    remember(&db, "With the optional read still pending.");
    wake.notify_one();
    until(|| info_reads().len() >= 3).await;
    until(|| server.messages() == 1 && sent(&db)).await;
    let second = info_reads()[2];
    assert!(second - started >= HOUR);

    unanswered.notify_one();
    remember(&db, "After the optional read failed.");
    wake.notify_one();
    until(|| server.messages() == 2 && sent(&db)).await;
    assert_eq!(
        info_reads().len(),
        3,
        "a failed probe still counts for its hour"
    );
    let old = report();
    assert!(old.summary.unwrap().starts_with("The hub has used 78%"));
    let old = old.metrics.unwrap();
    assert_eq!(old["replica_hub_used_bytes"], 789);
    assert_eq!(old["replica_hub_limit_bytes"], 1000);
    assert!(
        old["replica_hub_space_sample_age_seconds"]
            .as_u64()
            .unwrap()
            >= HOUR.as_secs()
    );
    assert!(task.health.failure().is_none());

    tokio::time::sleep_until(second + HOUR).await;
    wake.notify_one();
    until(|| info_reads().len() >= 4).await;
    let refreshed = report();
    assert!(refreshed
        .summary
        .unwrap()
        .starts_with("The hub is almost out of space for shared memories (96%)"));
    let refreshed = refreshed.metrics.unwrap();
    assert_eq!(refreshed["replica_hub_used_bytes"], 969);
    assert_eq!(refreshed["replica_hub_space_sample_age_seconds"], 0);
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn stopping_a_failing_task_clears_the_health_streak() {
    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    let health = Arc::clone(&task.health);
    until(|| health.failure().is_some()).await;
    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(
        health_report(health.clone()).metrics.unwrap()["replica_failing_seconds"]
            .as_u64()
            .unwrap()
            >= 30
    );

    task.stop().await;
    assert_eq!(
        health_report(health.clone()).metrics.unwrap()["replica_failing_seconds"],
        0
    );
    assert!(health.failure().is_none());
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn restarting_a_failed_task_starts_and_stays_healthy() {
    use subc_client_rs::HealthStatus;

    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    remember(&db, "Tabs, not spaces.");
    let status = TestMoveStatus::new(false);
    let gate = Arc::new(HubGate::new(status.clone()));
    let registry_wake = Arc::new(Notify::new());
    let live = || {
        live_with_status(
            &fake,
            &db,
            &Arc::new(Notify::new()),
            registry_wake.clone(),
            gate.clone(),
        )
    };
    let first = ReplicaTask::spawn(live());
    let health = Arc::clone(&first.health);
    until(|| health.failure().is_some()).await;
    first.stop().await;
    tokio::time::advance(Duration::from_secs(3601)).await;

    let next = ReplicaTask::spawn(Live {
        health: health.clone(),
        ..live()
    });
    until(|| status.reads() > 0).await;
    assert!(!sent(&db), "the next run has only held its first round");
    let report = health_report(health.clone());
    assert_eq!(report.status, HealthStatus::Ok, "{:?}", report.detail);
    assert_eq!(report.metrics.unwrap()["replica_failing_seconds"], 0);

    status.installed.store(true, Ordering::SeqCst);
    registry_wake.notify_one();
    until(|| sent(&db)).await;
    let report = health_report(health);
    assert_eq!(report.status, HealthStatus::Ok, "{:?}", report.detail);
    assert_eq!(report.metrics.unwrap()["replica_failing_seconds"], 0);
    next.stop().await;
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn health_shows_only_authentication_rejects_in_the_headline_without_degrading() {
    use subc_client_rs::HealthStatus;

    let (db, _dir) = store();
    let record = |seq: i64, reason: &str| {
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO replica_rejects (stream_seq, subject, reason, recorded_at)
                 VALUES (?1, 'fixture', ?2, 1)",
                rusqlite::params![seq, reason],
            )
            .unwrap();
        });
    };
    record(1, "not a sealed envelope");
    let health = Arc::new(super::health::Health::default());
    let metrics = || {
        health.refresh(&db);
        let report = health_report(health.clone());
        assert_eq!(report.status, HealthStatus::Ok);
        assert_eq!(report.detail, None);
        report.metrics.unwrap()
    };
    let headline = |metrics: &serde_json::Value| {
        metrics["headline"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "replica_auth_rejects")
    };
    let before = metrics();
    assert_eq!(before["replica_auth_rejects"], 0);
    assert!(!headline(&before));

    record(
        2,
        "not opened: fleet_epoch_open_failed under epoch 1, which this computer's vault holds",
    );
    record(
        3,
        "not opened: fleet_epoch_open_failed under epoch 8, which this computer's vault holds",
    );
    tokio::time::advance(IDLE).await;
    let after = metrics();
    assert_eq!(after["replica"]["reject_count"], 3);
    assert_eq!(after["replica_auth_rejects"], 2);
    assert!(headline(&after));
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn a_hub_hold_shows_on_health_and_degrades_only_after_an_hour() {
    use subc_client_rs::HealthStatus;

    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let status = TestMoveStatus::new(false);
    let task = start_with_status(
        &fake,
        &db,
        &Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(HubGate::new(status.clone())),
    );
    until(|| status.reads() > 0).await;
    let health = || health_report(Arc::clone(&task.health));
    let report = health();
    assert_eq!(report.status, HealthStatus::Ok);
    assert_eq!(report.metrics.unwrap()["replica_hub_state_holds"], 1);

    for (advance, expected) in [
        (59 * 60, HealthStatus::Ok),
        (2 * 60, HealthStatus::Degraded),
    ] {
        let reads = status.reads();
        tokio::time::advance(Duration::from_secs(advance)).await;
        until(|| status.reads() > reads).await;
        assert_eq!(health().status, expected);
    }
    assert_eq!(
        health().detail.as_deref(),
        Some("replica memory sharing held for the hub state for over an hour")
    );

    let reads = status.reads();
    status.installed.store(true, Ordering::SeqCst);
    until(|| status.reads() > reads).await;
    let report = health();
    assert_eq!(report.status, HealthStatus::Ok);
    assert_eq!(report.metrics.unwrap()["replica_hub_state_holds"], 0);
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn memory_sharing_recovers_when_a_hub_is_set_up_without_a_restart() {
    use super::sharing::State;

    let server = Server::new();
    let fake = Fake::new(
        &server,
        vec![Refusal::Unavailable(HubUnavailableReason::NotSetUp)],
    );
    let (db, _dir) = store();
    remember(&db, "Queue a change until the hub exists.");
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    let marked = || {
        db.with_connection(|conn| conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM schema_migrations_meta WHERE key = 'replica_hub_not_set_up' AND value = '1')",
        [], |row| row.get::<_, bool>(0),
    )).unwrap()
    };
    until(|| task.sharing.get() == State::NotSetUp).await;
    assert!(marked());
    assert_eq!(outbox(&db), ["pending"]);
    assert_eq!(server.messages(), 0);

    until(|| task.sharing.get() == State::On && server.messages() == 1).await;
    assert!(!marked());
    assert_eq!(fake.asks(), 2);
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn memory_sharing_follows_hub_state_and_only_reads_identity_on_installation() {
    use super::sharing::State;

    let server = Server::new();
    let fake = Fake::new(&server, Vec::new());
    let (db, _dir) = store();
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| task.sharing.get() == State::On).await;
    let link = fake.link(0);
    assert_eq!(link.hub_reads.load(Ordering::SeqCst), 1);

    link.connection
        .send_replace(ConnectionState::Reconnecting { since_unix_ms: 1 });
    until(|| task.sharing.get() == State::Unreachable).await;
    *link.refused.lock().unwrap() = Some(Refusal::Unavailable(HubUnavailableReason::Moving));
    until(|| task.sharing.get() == State::Moving).await;
    assert_eq!(
        link.hub_reads.load(Ordering::SeqCst),
        1,
        "timers did not read hub identity"
    );

    *link.refused.lock().unwrap() = None;
    link.connection.send_replace(ConnectionState::Connected);
    link.replace();
    until(|| task.sharing.get() == State::On && link.hub_reads.load(Ordering::SeqCst) == 2).await;
    assert_eq!(fake.asks(), 1, "the installed link recovered in place");
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[test]
fn memory_sharing_health_words_match_each_state_and_only_bus_loss_degrades() {
    use super::sharing::State;
    use subc_client_rs::HealthStatus;

    let (db, _dir) = store();
    remember(&db, "First change still pending.");
    remember(&db, "Second change still pending.");
    let replica = Arc::new(super::health::Health::default());
    replica.refresh(&db);
    for (sharing, expected) in [
        (State::On, "memory sharing is on"),
        (State::Disabled, "memory sharing is switched off"),
        (
            State::NotSetUp,
            "memory sharing is off on this computer until `ck upgrade` sets up a hub",
        ),
        (
            State::Unreachable,
            "the hub is unreachable; 2 changes waiting to be shared",
        ),
        (
            State::Moving,
            "the hub is moving; 2 changes waiting to be shared",
        ),
    ] {
        for bus_unreachable in [false, true] {
            let report = crate::health::Health {
                context_found_version: Some(i64::from(crate::context_db::SCHEMA_VERSION)),
                sessions_found_version: Some(crate::store::SCHEMA_VERSION),
                session_count: 0,
                refused_reads: None,
                dreamer_enabled: false,
                bus_connected: false,
                bus_unreachable,
                sharing,
                settings_source: crate::config::SettingsSource::Unmanaged,
                join_history_conflict: None,
                replica: Some(replica.clone()),
            }
            .report();
            assert_eq!(report.metrics.unwrap()["memory_sharing"], expected);
            assert_eq!(
                report.detail.as_deref(),
                bus_unreachable.then_some("bus_unreachable")
            );
            assert_eq!(
                report.status,
                if bus_unreachable {
                    HealthStatus::Degraded
                } else {
                    HealthStatus::Ok
                }
            );
        }
    }
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn replica_health_reports_an_old_hold_and_unsent_count_before_the_hub_connects() {
    use serde_json::json;
    use subc_client_rs::HealthStatus;

    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    remember(&db, "Waiting to send.");
    let acknowledged = "Acknowledged but not followed yet.";
    remember(&db, acknowledged);
    let since = crate::memory_writes::now_ms() - 61 * 60 * 1000;
    db.with_connection(|conn| {
        conn.execute(
            "UPDATE replica_outbox SET state = 'published'
               WHERE kind = 'memory' AND local_id = (SELECT id FROM memories WHERE content = ?)",
            [acknowledged],
        )
        .unwrap();
        super::record_hold(conn, 7, "missing key").unwrap();
        conn.execute(
            "UPDATE replica_state SET held_since = ? WHERE id = 1",
            [since],
        )
        .unwrap();
    });
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 1).await;
    let report = health_report(Arc::clone(&task.health));
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(
        report.detail.as_deref(),
        Some("replica stream held for fleet epoch 7 for over an hour")
    );
    let metrics = report.metrics.unwrap();
    assert_eq!(metrics["replica_unsent_count"], 1);
    assert_eq!(metrics["replica_epoch_holds"], 1);
    assert_eq!(
        metrics["replica"],
        json!({
            "enabled": true,
            "sample_age_seconds": 0,
            "unsent_count": 1,
            "local_only_count": 0,
            "reject_count": 0,
            "auth_reject_count": 0,
            "routine_skip_count": 0,
            "epoch_holds": {"count": 1, "oldest_held_at_ms": since, "epochs": [7]},
            "hub_state_holds": {"count": 0, "age_seconds": null},
        })
    );
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn old_authentication_rejects_disappear_from_doctor_counts_and_health_after_prune() {
    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    let old = crate::memory_writes::now_ms() - 31 * 24 * 60 * 60 * 1000;
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO replica_rejects (stream_seq, subject, reason, recorded_at)
             VALUES (1, 'fixture', 'not opened: fleet_epoch_open_failed under epoch 1', ?1)",
            [old],
        )
        .unwrap();
    });

    let counts = || {
        db.with_connection(|conn| super::epochs::authentication_rejects(conn))
            .unwrap()
    };
    let metrics = |health: Arc<super::health::Health>| {
        let metrics = health_report(health).metrics.unwrap();
        let headline = metrics["headline"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "replica_auth_rejects");
        (metrics["replica_auth_rejects"].as_u64().unwrap(), headline)
    };
    let before = Arc::new(super::health::Health::default());
    before.refresh(&db);
    assert_eq!(counts(), (1, Some(old as u64)));
    assert_eq!(metrics(before), (1, true));

    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 1).await;
    assert_eq!(counts(), (0, None));
    assert_eq!(metrics(task.health.clone()), (0, false));
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn replica_upkeep_prunes_old_refusals_and_health_shows_recent_real_ones() {
    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    let now = crate::memory_writes::now_ms();
    let old = now - 30 * 24 * 60 * 60 * 1000 - 1;
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO replica_rejects (stream_seq, subject, reason, recorded_at) VALUES
                (1, 'old', 'invalid envelope', ?1), (2, 'recent', 'invalid body', ?2),
                (3, 'recent', 'a dreamer change written under generation 4 of dreamer.pj-a, older than generation 5 the stream holds a change of this row under', ?2),
                (4, 'old', ?3, ?1)",
            rusqlite::params![old, now, super::apply::unread("unknown kind later")],
        ).unwrap();
    });
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 1).await;
    db.with_connection(|conn| {
        let sequences = conn
            .prepare("SELECT stream_seq FROM replica_rejects ORDER BY stream_seq")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        // A later build may read the last one, however old its record is.
        assert_eq!(sequences, [2, 3, 4]);
    });
    let metrics = health_report(Arc::clone(&task.health)).metrics.unwrap();
    assert_eq!(metrics["replica"]["reject_count"], 2);
    task.stop().await;
}

#[cfg(feature = "memory-replica")]
#[test]
fn replica_health_excludes_project_memories_without_a_hub_address_from_unsent() {
    use super::hub::InMemoryHub;
    use super::test_support::{memory, Computer};

    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, "pj-a", "Send this memory.");
    memory(
        &a,
        "/legacy/folder",
        "This memory has a path but no project id.",
    );
    memory(&a, "", "This memory has no project id or path.");
    a.execute("UPDATE replica_outbox SET state = 'unaddressable' WHERE local_id = 2");

    let health = Arc::new(super::health::Health::default());
    health.refresh(&a.db);
    let metrics = health_report(health).metrics.unwrap();
    assert_eq!(metrics["replica_unsent_count"], 1);
    assert_eq!(metrics["replica"]["local_only_count"], 2);
}

#[cfg(feature = "memory-replica")]
#[tokio::test]
async fn replica_health_does_not_count_a_local_sighting_as_unsent() {
    use super::hub::InMemoryHub;
    use super::test_support::{memory, Computer};

    let hub = InMemoryHub::new();
    let a = Computer::new(&hub, 1);
    memory(&a, "pj-a", "Seen again after it was sent.");
    a.sync().await;
    a.execute("UPDATE memories SET seen_count = seen_count + 1, revision = revision + 1");
    a.sync().await;
    assert_eq!(a.texts("SELECT state FROM replica_outbox"), ["raised"]);
    assert_eq!(hub.messages().len(), 1);

    let health = Arc::new(super::health::Health::default());
    health.refresh(&a.db);
    assert_eq!(
        health_report(health).metrics.unwrap()["replica_unsent_count"],
        0
    );
}

#[cfg(feature = "memory-replica")]
#[tokio::test(start_paused = true)]
async fn replica_health_degrades_when_the_store_read_fails() {
    use subc_client_rs::HealthStatus;

    let server = Server::new();
    let fake = Fake::new(&server, vec![Refusal::NotGranted]);
    let (db, _dir) = store();
    db.with_connection(|conn| conn.execute_batch("DROP TABLE replica_outbox").unwrap());
    let task = start(&fake, &db, &Arc::new(Notify::new()));
    until(|| fake.asks() == 1).await;
    let health = Arc::clone(&task.health);
    let report = health_report(health.clone());
    assert_eq!(report.status, HealthStatus::Degraded);
    let detail = report.detail.unwrap();
    assert!(detail.starts_with("mc.db replica read failed:"), "{detail}");
    assert!(detail.contains("replica_outbox"), "{detail}");
    assert!(report.metrics.unwrap()["replica"]["unsent_count"].is_null());
    task.stop().await;

    tokio::time::advance(Duration::from_secs(600)).await;
    let report = health_report(health);
    assert!(report
        .detail
        .unwrap()
        .contains("replica health snapshot is stale"));
    assert_eq!(
        report.metrics.unwrap()["replica"]["sample_age_seconds"],
        600
    );
}
