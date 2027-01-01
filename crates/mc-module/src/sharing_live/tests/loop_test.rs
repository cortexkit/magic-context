use std::{
    future::pending,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Mutex,
    },
};

use futures_util::FutureExt;
use mc_db::shared_store::{SqliteStore, TableProjection};
use mc_share::{
    hub::{
        FileSpace, Hub, Mailbox, Message, PartName, Published, Session, SessionId, StoredHead,
        Unavailable,
    },
    test_support::{FakeHub, Keys, SimTime},
    wire::{Error, Seal},
    Runtime,
};
use tokio::{
    sync::Mutex as AsyncMutex,
    task::{self, LocalSet},
};
use zeroize::Zeroizing;

use super::super::{
    login::{Candidate, LoginSource, SessionHub},
    report::Health,
    runner::{Live, Trace},
    vault::VaultSeal,
};
use super::*;

mod nats_test;
mod peer_erasure;
use crate::{
    context_db::ContextDb,
    replica::{
        epochs::{self, EpochStatus, FleetEpochs},
        hub_gate::{HubGate, HubStatus, MoveStatus},
        seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer},
        sharing::Sharing,
        wire::{decode, encode},
    },
};

struct TestClock(Instant, SimTime);

impl TestClock {
    fn new() -> Self {
        Self(Instant::now(), SimTime::seed(15))
    }
}

impl Runtime for TestClock {
    fn now_ms(&self) -> i64 {
        self.1.now_ms() + self.0.elapsed().as_millis() as i64
    }
    fn random(&mut self) -> u128 {
        self.1.random()
    }
}

struct Installed(AtomicBool);

#[async_trait::async_trait]
impl MoveStatus for Installed {
    async fn read(&self) -> Option<HubStatus> {
        Some(HubStatus {
            state: "installed".into(),
            installed_hub_id: Some(
                if self.0.load(SeqCst) {
                    "one"
                } else {
                    "another"
                }
                .into(),
            ),
        })
    }
}

struct TestVault(Mutex<Vec<u64>>);

#[async_trait::async_trait]
impl FleetEpochs for TestVault {
    async fn status(&self) -> EpochStatus {
        let held = self.0.lock().unwrap().iter().max().copied();
        EpochStatus {
            current: held,
            highest_held: held,
        }
    }
}

#[async_trait::async_trait]
impl Sealer for TestVault {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        let keys = Keys::new(self.0.lock().unwrap().clone());
        let epoch = keys.newest_key().unwrap();
        let [item] = items else {
            panic!("expected one vault item")
        };
        let mut ciphertext = vec![0; 16];
        ciphertext.extend(keys.seal(epoch, &item.aad, &item.plaintext).await.unwrap());
        Ok(vec![Sealed {
            epoch,
            nonce: encode(&[0; 24]),
            ciphertext: encode(&ciphertext),
        }])
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        let keys = Keys::new(self.0.lock().unwrap().clone());
        let [item] = items else {
            panic!("expected one vault item")
        };
        let bytes = decode(&item.ciphertext).unwrap();
        let code = match keys.open(item.epoch, &item.aad, &bytes[16..]).await {
            Ok(text) => return Ok(vec![Opened::Plaintext(Zeroizing::new(text))]),
            Err(Error::MissingKey) => epochs::UNAVAILABLE,
            Err(Error::Broken) => epochs::OPEN_FAILED,
            _ => unreachable!("unexpected in-memory vault error"),
        };
        Ok(vec![Opened::Refused {
            code: code.into(),
            class: "permanent".into(),
        }])
    }
}

struct Network {
    data: AsyncMutex<FakeHub>,
    arrivals: watch::Sender<u64>,
    requests: AtomicUsize,
    head_checks: AtomicUsize,
    publishes: AtomicUsize,
    connects: AtomicUsize,
    candidates: AtomicUsize,
    closed: AtomicUsize,
    hang: AtomicBool,
    fail_next: AtomicBool,
    failed_at: Mutex<Option<Instant>>,
    refuse_publish: Mutex<Option<Vec<u8>>>,
    refused_publish: Mutex<Option<Vec<u8>>>,
}

impl Network {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            data: AsyncMutex::new(FakeHub::new(1, 8_000_000, 128_000_000)),
            arrivals: watch::channel(0).0,
            requests: AtomicUsize::new(0),
            head_checks: AtomicUsize::new(0),
            publishes: AtomicUsize::new(0),
            connects: AtomicUsize::new(0),
            candidates: AtomicUsize::new(0),
            closed: AtomicUsize::new(0),
            hang: AtomicBool::new(false),
            fail_next: AtomicBool::new(false),
            failed_at: Mutex::default(),
            refuse_publish: Mutex::default(),
            refused_publish: Mutex::default(),
        })
    }

    async fn before_request(&self) -> Result<(), Unavailable> {
        self.requests.fetch_add(1, SeqCst);
        if self.hang.load(SeqCst) {
            pending::<()>().await;
        }
        if self.fail_next.swap(false, SeqCst) {
            *self.failed_at.lock().unwrap() = Some(Instant::now());
            return Err(Unavailable::NoAnswer);
        }
        Ok(())
    }
}

struct FakeTransport(Arc<Network>, bool);

impl Hub for FakeTransport {
    type Connection<'a> = FakeSession;

    async fn connect(&mut self) -> Result<SessionId, Unavailable> {
        self.1 = true;
        self.0.connects.fetch_add(1, SeqCst);
        Ok(SessionId(1))
    }

    fn session(&mut self, _: SessionId) -> FakeSession {
        FakeSession(self.0.clone())
    }
}

impl SessionHub for FakeTransport {
    fn arrivals(&self) -> watch::Receiver<u64> {
        self.0.arrivals.subscribe()
    }

    async fn close(&mut self) {
        if !self.1 {
            return;
        }
        self.1 = false;
        tokio::time::sleep(millis(20)).await;
        self.0.closed.fetch_add(1, SeqCst);
    }
}

struct FakeSession(Arc<Network>);

macro_rules! fake_request {
    ($name:ident($($arg:ident: $type:ty),*) -> $out:ty) => {
        async fn $name(&mut self, $($arg: $type),*) -> Result<$out, Unavailable> {
            self.0.before_request().await?;
            self.0.data.lock().await.$name($($arg),*).await
        }
    };
}

impl Session for FakeSession {
    async fn publish(
        &mut self,
        box_id: &str,
        id: &str,
        bytes: &[u8],
    ) -> Result<Published, Unavailable> {
        self.0.before_request().await?;
        self.0.publishes.fetch_add(1, SeqCst);
        let deletion = self.0.refuse_publish.lock().unwrap().take();
        if let Some(deletion) = deletion {
            *self.0.refused_publish.lock().unwrap() = Some(bytes.to_vec());
            self.0
                .data
                .lock()
                .await
                .publish("peer", "peer-delete", &deletion)
                .await?;
            self.0.arrivals.send_modify(|value| *value += 1);
            return Ok(Published::Conflict);
        }
        let result = self.0.data.lock().await.publish(box_id, id, bytes).await;
        self.0.arrivals.send_modify(|value| *value += 1);
        result
    }

    fake_request!(next(box_id: &str, from: u64, restart: bool) -> Option<Message>);
    fake_request!(message(number: u64) -> Option<Message>);
    fake_request!(mailbox() -> Mailbox);
    fake_request!(purge_mailbox(through: u64) -> ());
    async fn head(&mut self) -> Result<Option<StoredHead>, Unavailable> {
        self.0.before_request().await?;
        self.0.head_checks.fetch_add(1, SeqCst);
        self.0.data.lock().await.head().await
    }
    fake_request!(replace_head(expected: Option<u64>, bytes: &[u8]) -> Published);
    fake_request!(file_space() -> FileSpace);
    fake_request!(upload(name: &PartName, bytes: &[u8]) -> Published);
    fake_request!(part(name: &PartName) -> Option<Vec<u8>>);
    fake_request!(list_parts() -> Vec<PartName>);
    fake_request!(purge_part(name: &PartName) -> ());
}

struct FakeLogin {
    box_id: String,
    network: Arc<Network>,
    changes: watch::Sender<u64>,
}

impl LoginSource for FakeLogin {
    type Transport = FakeTransport;

    fn changes(&self) -> Option<watch::Receiver<u64>> {
        Some(self.changes.subscribe())
    }

    async fn candidate(&mut self) -> Result<Candidate<FakeTransport>, Refusal> {
        self.network.candidates.fetch_add(1, SeqCst);
        Ok(Candidate {
            transport: FakeTransport(self.network.clone(), false),
            box_id: self.box_id.clone(),
            hub_id: "one".into(),
        })
    }
}

struct Node {
    db: Arc<ContextDb>,
    stop: watch::Sender<bool>,
    key: Marker,
    registry: Marker,
    installed: Arc<Installed>,
    trace: Arc<Trace>,
    vault: Arc<TestVault>,
    _dir: tempfile::TempDir,
}

impl Node {
    fn new(box_id: &str, keys: Vec<u64>) -> (Self, Live) {
        Self::with_capture(box_id, keys, true)
    }

    fn with_capture(box_id: &str, keys: Vec<u64>, shared: bool) -> (Self, Live) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        if shared {
            db.with_connection(|conn| {
                let tx = conn.transaction().unwrap();
                mc_db::shared_changes::install(&tx).unwrap();
                tx.commit().unwrap();
            });
        }
        let store = SqliteStore::new(db.clone())
            .with_project_eligibility(|_, _| Ok(true))
            .with_winner_hook(TableProjection::new(box_id.into()))
            .with_display_build(env!("CARGO_PKG_VERSION"));
        let (stop, stop_rx) = watch::channel(false);
        let mut wakes = wakes(stop_rx, None);
        wakes.local = db.replica_wake();
        let installed = Arc::new(Installed(AtomicBool::new(true)));
        let trace = Arc::new(Trace::default());
        let vault = Arc::new(TestVault(Mutex::new(keys)));
        let node = Self {
            db: db.clone(),
            stop,
            key: wakes.key.clone(),
            registry: wakes.registry.clone(),
            installed: installed.clone(),
            trace: trace.clone(),
            vault: vault.clone(),
            _dir: dir,
        };
        let live = Live {
            checkpoint: Arc::default(),
            rollout: None,
            erasures: 0,
            export: Arc::new(super::super::export::Export::new(
                db.clone(),
                Arc::new(|_, _| Ok(true)),
            )),
            db,
            gate: Arc::new(HubGate::new(installed)),
            store,
            seal: VaultSeal::new(vault.clone()),
            epochs: vault,
            health: Arc::new(Health::default()),
            sharing: Arc::new(Sharing::default()),
            wakes,
            trace,
        };
        (node, live)
    }

    fn insert(&self, id: &str) {
        self.db.with_connection(|conn| conn.execute(
            "INSERT INTO memories(global_id,level,owner_id,category,origin_category,content,normalized_hash,
                importance,first_seen_at,last_seen_at,created_at,updated_at,status)
             VALUES (?1,'project','p','swe:architecture','ARCHITECTURE',?1,?1,10,1,1,1,1,'active')",
            [id],
        ).unwrap());
        self.db.wake_replica();
    }

    fn count(&self, sql: &str) -> i64 {
        self.db
            .with_connection(|conn| conn.query_row(sql, [], |row| row.get(0)).unwrap())
    }
}

fn login(network: Arc<Network>, box_id: &str) -> FakeLogin {
    FakeLogin {
        network,
        box_id: box_id.into(),
        changes: watch::channel(0).0,
    }
}

async fn until(mut done: impl FnMut() -> bool) {
    until_named(
        "the sharing loop should finish its expected work",
        &mut done,
    )
    .await;
}

async fn until_named(phase: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        advance(millis(10)).await;
        task::yield_now().await;
    }
    assert!(done(), "{phase}");
}

fn staged_rollout(
    script: &crate::replica::change_over::ScriptedManagement,
    gap: bool,
) -> super::super::runner::Rollout {
    super::super::runner::Rollout {
        management: script.manager(),
        old: mc_db::shared_store::change_over::OldStream { last_seq: 71, gap },
        health: Arc::default(),
        hub: Some("one".into()),
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_live_head_keeps_the_legacy_sequence_but_does_not_certify_a_gap() {
    use crate::replica::change_over::{ScriptedCall, ScriptedManagement};

    LocalSet::new()
        .run_until(async {
            for gap in [true, false] {
                let network = Network::new();
                let (node, mut live) = Node::new("writer", vec![1]);
                node.insert("pending");
                let script = ScriptedManagement::new([Some(true)], [ScriptedCall::ReadNotHub]);
                live.rollout = Some(staged_rollout(&script, gap));
                let task =
                    task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
                until(|| {
                    node.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL")
                        == 1
                })
                .await;
                let stored = network.data.lock().await.head().await.unwrap().unwrap();
                let seal = VaultSeal::new(node.vault.clone());
                let (_, head) = mc_share::wire::open_head(&seal, &stored.bytes)
                    .await
                    .unwrap();
                assert_eq!(
                    head.old_stream,
                    Some(serde_json::json!({"last_seq":71,"complete":!gap}))
                );
                node.stop.send_replace(true);
                task.await.unwrap();
                script.assert_consumed();
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_retention_deadline_only_uses_a_head_with_complete_old_stream_evidence() {
    use crate::replica::change_over::{ScriptedCall, ScriptedManagement};

    LocalSet::new()
        .run_until(async {
            let seal = crate::memory_writes::now_ms() - 100 * 24 * 60 * 60 * 1000;
            for complete in [false, true] {
                let network = Network::new();
                provision_measured_file(
                    &network,
                    1,
                    Some(serde_json::json!({"last_seq":71,"complete":complete})),
                )
                .await;
                let (node, mut live) = Node::new("reader", vec![1]);
                let mut replies = vec![ScriptedCall::ReadChanged(seal)];
                if complete {
                    replies.extend([ScriptedCall::ReadChanged(seal), ScriptedCall::Delete]);
                }
                let script = ScriptedManagement::new([Some(true)], replies);
                let rollout = staged_rollout(&script, true);
                let health = rollout.health.clone();
                live.rollout = Some(rollout);
                let task = task::spawn_local(live.run(login(network, "reader"), TestClock::new()));
                until(|| node.trace.idle.load(SeqCst)).await;
                let mut metrics = serde_json::json!({});
                health.rollout_metrics(&mut metrics);
                assert_eq!(metrics["shared_change_over_hub"].is_string(), !complete);
                node.stop.send_replace(true);
                task.await.unwrap();
                script.assert_consumed();
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_converted_computer_never_dials_the_mailbox_without_an_advertisement() {
    use crate::replica::change_over::ScriptedManagement;

    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, mut live) = Node::new("reader", vec![1]);
            let script = ScriptedManagement::new([Some(false)], []);
            live.rollout = Some(staged_rollout(&script, true));
            let state = live.sharing.clone();
            let task =
                task::spawn_local(live.run(login(network.clone(), "reader"), TestClock::new()));
            until(|| state.get() == crate::replica::sharing::State::HubOutdated).await;
            assert_eq!(network.connects.load(SeqCst), 0);
            assert_eq!(network.requests.load(SeqCst), 0);
            node.stop.send_replace(true);
            task.await.unwrap();
            script.assert_consumed();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_start_without_a_capability_reply_does_not_report_an_outdated_hub() {
    use crate::replica::{change_over::ScriptedManagement, sharing::State};

    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, mut live) = Node::new("reader", vec![1]);
            let script = ScriptedManagement::new([None], []);
            live.rollout = Some(staged_rollout(&script, true));
            let state = live.sharing.clone();
            let health = live.health.clone();
            let task =
                task::spawn_local(live.run(login(network.clone(), "reader"), TestClock::new()));
            until(|| network.candidates.load(SeqCst) != 0).await;
            assert_eq!(state.get(), State::Unreachable);
            assert_eq!(health.snapshot().app()["reason"], "unreachable");
            assert_eq!(network.connects.load(SeqCst), 0);
            node.stop.send_replace(true);
            task.await.unwrap();
            script.assert_consumed();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_full_idle_hour_does_not_poll_and_an_echo_does_not_spin() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            advance(millis(100)).await;
            task::yield_now().await;
            until(|| node.trace.idle.load(SeqCst)).await;
            let initial_requests = network.requests.load(SeqCst);
            let initial_steps = node.trace.steps.load(SeqCst);
            let initial_wakes = node.trace.wakes.load(SeqCst);
            advance(HOUR - seconds(1)).await;
            task::yield_now().await;
            assert_eq!(
                network.requests.load(SeqCst),
                initial_requests,
                "no polling requests before the hourly check"
            );
            assert_eq!(node.trace.steps.load(SeqCst), initial_steps);
            assert_eq!(node.trace.wakes.load(SeqCst), initial_wakes);

            advance(seconds(1)).await;
            until(|| {
                node.trace.steps.load(SeqCst) > initial_steps + 1 && node.trace.idle.load(SeqCst)
            })
            .await;
            assert_eq!(node.trace.wakes.load(SeqCst), initial_wakes + 1);
            let steps = node.trace.steps.load(SeqCst) - initial_steps;
            let requests = network.requests.load(SeqCst) - initial_requests;
            eprintln!("idle hour at the check: {steps} steps, {requests} requests, 1 wake");

            node.insert("edit");
            until(|| network.publishes.load(SeqCst) == 1).await;
            until(|| {
                node.count("SELECT count(*) FROM shared_rows WHERE credit_number IS NOT NULL") == 1
            })
            .await;
            advance(millis(100)).await;
            task::yield_now().await;
            let rested = network.requests.load(SeqCst);
            advance(seconds(10)).await;
            task::yield_now().await;
            assert_eq!(
                network.requests.load(SeqCst),
                rested,
                "own echo wakes one look, not a polling loop"
            );

            node.stop.send_replace(true);
            task.await.unwrap();
            assert_eq!(network.closed.load(SeqCst), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn five_hundred_edits_wake_one_coalesced_publication() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| node.trace.idle.load(SeqCst)).await;
            node.insert("grouped-edit");
            task::yield_now().await;
            for edit in 0..500 {
                node.db.with_connection(|conn| {
                    conn.execute(
                        "UPDATE memories SET content = ?1 WHERE global_id = 'grouped-edit'",
                        [format!("updated {edit}")],
                    )
                    .unwrap()
                });
                node.db.wake_replica();
            }
            advance(millis(900)).await;
            task::yield_now().await;
            assert_eq!(network.publishes.load(SeqCst), 0);
            advance(millis(110)).await;
            until(|| {
                node.count("SELECT count(*) FROM shared_rows WHERE credit_number IS NOT NULL") == 1
            })
            .await;
            assert_eq!(network.publishes.load(SeqCst), 1);
            let message = network.data.lock().await.message(1).await.unwrap().unwrap();
            let seal = VaultSeal::new(node.vault.clone());
            seal.refresh(node.vault.as_ref()).await;
            let versions = mc_share::wire::open_message(&seal, &message.bytes)
                .await
                .unwrap();
            let [version] = versions.as_slice() else {
                panic!("the edit burst should have one resulting version")
            };
            let mc_share::Content::Body { fields } = version.content() else {
                panic!("the edit should have a body")
            };
            assert_eq!(fields["content"], "updated 499");
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_gate_holds_before_dial_and_drops_a_hub_that_changes_mid_step() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            node.installed.0.store(false, SeqCst);
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            advance(seconds(1)).await;
            task::yield_now().await;
            assert_eq!(network.connects.load(SeqCst), 0);
            assert_eq!(network.requests.load(SeqCst), 0);
            // Wake the gate, then suspend the first engine request.
            network.hang.store(true, SeqCst);
            node.installed.0.store(true, SeqCst);
            node.registry.notify_one();
            until(|| network.requests.load(SeqCst) == 1).await;
            assert_eq!(network.connects.load(SeqCst), 1);

            node.installed.0.store(false, SeqCst);
            node.registry.notify_one();
            until(|| network.closed.load(SeqCst) == 1).await;
            assert_eq!(network.requests.load(SeqCst), 1);
            assert_eq!(network.connects.load(SeqCst), 1);
            let stop = Instant::now();
            node.stop.send_replace(true);
            task.await.unwrap();
            assert!(stop.elapsed() < seconds(5));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_burst_checks_gate_closure_even_without_a_registry_notification() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| node.trace.idle.load(SeqCst)).await;
            let requests = network.requests.load(SeqCst);
            node.installed.0.store(false, SeqCst);
            network.arrivals.send_modify(|turn| *turn += 1);
            until(|| network.closed.load(SeqCst) == 1).await;
            assert_eq!(network.requests.load(SeqCst), requests);
            assert_eq!(network.connects.load(SeqCst), 1);
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_new_login_interrupts_a_hung_request() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            network.hang.store(true, SeqCst);
            let (node, live) = Node::new("writer", vec![1]);
            let source = login(network.clone(), "writer");
            let changes = source.changes.clone();
            let task = task::spawn_local(live.run(source, TestClock::new()));
            until(|| network.requests.load(SeqCst) == 1).await;
            changes.send_replace(1);
            until(|| network.connects.load(SeqCst) == 2).await;
            assert_eq!(network.closed.load(SeqCst), 1);
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_local_preparation_restores_the_consumed_edit_wake() {
    let (node, mut live) = Node::new("writer", vec![1]);
    node.insert("edit");
    assert!(live.wakes.local.notified().now_or_never().is_some());
    node.registry.notify_one();
    assert_eq!(live.prepare(Wake::Local).await, Err(Wake::Registry));
    assert_eq!(node.count("SELECT count(*) FROM shared_changes"), 1);
    assert!(live.wakes.local.notified().now_or_never().is_some());
    assert_eq!(live.prepare(Wake::Local).await, Ok(()));
    assert_eq!(node.count("SELECT count(*) FROM shared_changes"), 0);
}

#[tokio::test(start_paused = true)]
async fn key_and_hourly_wakes_check_the_head_even_without_wall_clock_progress() {
    struct StillWallClock(SimTime);
    impl Runtime for StillWallClock {
        fn now_ms(&self) -> i64 {
            self.0.now_ms()
        }
        fn random(&mut self) -> u128 {
            self.0.random()
        }
    }

    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            let task = task::spawn_local(live.run(
                login(network.clone(), "writer"),
                StillWallClock(SimTime::seed(15)),
            ));
            until(|| node.trace.idle.load(SeqCst)).await;
            let heads = network.head_checks.load(SeqCst);
            node.key.notify_one();
            until_named("the key wake checks the head", || {
                network.head_checks.load(SeqCst) > heads && node.trace.idle.load(SeqCst)
            })
            .await;

            let heads = network.head_checks.load(SeqCst);
            advance(HOUR).await;
            until_named(
                "the hourly wake checks the head using the monotonic timer",
                || network.head_checks.load(SeqCst) > heads && node.trace.idle.load(SeqCst),
            )
            .await;
            assert_eq!(network.connects.load(SeqCst), 1);
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn repeated_export_refusals_back_off_until_a_send_succeeds() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, mut live) = Node::new("writer", vec![1]);
            // The export refuses a memory that the store's own check lets out.
            let allow = Arc::new(AtomicBool::new(false));
            let export_policy = allow.clone();
            live.export = Arc::new(super::super::export::Export::new(
                node.db.clone(),
                Arc::new(move |_, _| Ok(export_policy.load(SeqCst))),
            ));
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| node.trace.idle.load(SeqCst)).await;

            node.insert("edit");
            until_named("the first refusal reconnects immediately", || {
                network.connects.load(SeqCst) == 2
            })
            .await;
            until(|| network.closed.load(SeqCst) >= 2).await;
            let second_close = Instant::now();
            assert_eq!(
                network.connects.load(SeqCst),
                2,
                "a second refusal must wait before another dial"
            );
            assert_eq!(network.publishes.load(SeqCst), 0);

            allow.store(true, SeqCst);
            advance(seconds(4)).await;
            task::yield_now().await;
            assert_eq!(
                network.connects.load(SeqCst),
                2,
                "a second refusal uses at least the 5 s dial backoff"
            );
            until_deadline(second_close + millis(7510), || {
                network.publishes.load(SeqCst) == 1
            })
            .await;
            assert_eq!(network.connects.load(SeqCst), 3);
            until(|| node.trace.idle.load(SeqCst)).await;

            allow.store(false, SeqCst);
            node.insert("next-edit");
            until_named(
                "a successful publication makes the next refusal immediate again",
                || network.connects.load(SeqCst) == 4,
            )
            .await;
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

async fn until_deadline(deadline: Instant, mut done: impl FnMut() -> bool) {
    while Instant::now() < deadline {
        if done() {
            return;
        }
        advance(millis(10)).await;
        task::yield_now().await;
    }
    assert!(done(), "the retry must fit in the jittered dial backoff");
}

#[tokio::test(start_paused = true)]
async fn a_hung_engine_step_stops_and_awaits_the_session_close() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            network.hang.store(true, SeqCst);
            let (node, live) = Node::new("writer", vec![1]);
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| network.requests.load(SeqCst) == 1).await;
            let stop = Instant::now();
            node.stop.send_replace(true);
            task.await.unwrap();
            assert!((millis(20)..seconds(5)).contains(&stop.elapsed()));
            assert_eq!(network.closed.load(SeqCst), 1);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_policy_wake_clears_the_sampled_waiting_count_even_without_a_hub() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            node.installed.0.store(false, SeqCst);
            for id in 0..50 {
                node.insert(&format!("project-memory-{id}"));
            }
            let health = live.health.clone();
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| health.snapshot().app()["waiting_changes"] == 50).await;
            let changed = Instant::now();
            node.db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO context_store_meta(key,value) VALUES ('ck_mc_local_project:p','')",
                    [],
                )
                .unwrap()
            });
            node.registry.notify_one();
            until(|| health.snapshot().app()["waiting_changes"] == 0).await;
            assert!(changed.elapsed() < seconds(30));
            assert_eq!(network.requests.load(SeqCst), 0);
            assert_eq!(network.connects.load(SeqCst), 0);
            assert_eq!(health.snapshot().app()["reason"], "moving");
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn removing_a_personal_mark_wakes_an_idle_sharer_and_releases_three_versions() {
    use crate::personal::{
        projects::{hold, Checks},
        tests::Runner,
    };

    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (writer, live) = Node::new("writer", vec![1]);
            let (reader, peer) = Node::new("reader", vec![1]);
            super::super::subscribe_local_registry(&writer.db, writer.registry.clone());
            writer.db.with_connection(|conn| hold(conn, "p").unwrap());
            for id in ["one", "two", "three"] {
                writer.insert(id);
            }
            let writer_task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            let reader_task =
                task::spawn_local(peer.run(login(network.clone(), "reader"), TestClock::new()));
            until(|| {
                writer.trace.idle.load(SeqCst)
                    && writer
                        .count("SELECT count(*) FROM shared_rows WHERE private_rank IS NOT NULL")
                        == 3
            })
            .await;
            assert_eq!(reader.count("SELECT count(*) FROM memories"), 0);
            Checks::default()
                .refresh(&writer.db, &Runner::managing_projects(), "p")
                .await;
            until(|| reader.count("SELECT count(*) FROM memories") == 3).await;
            writer.stop.send_replace(true);
            reader.stop.send_replace(true);
            writer_task.await.unwrap();
            reader_task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn retry_keeps_its_deadline_and_looks_once_at_buffered_arrivals() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (node, live) = Node::new("writer", vec![1]);
            let task =
                task::spawn_local(live.run(login(network.clone(), "writer"), TestClock::new()));
            until(|| node.trace.idle.load(SeqCst)).await;
            let wakes = node.trace.wakes.load(SeqCst);

            network.fail_next.store(true, SeqCst);
            network.arrivals.send_modify(|turn| *turn += 1);
            until(|| network.failed_at.lock().unwrap().is_some()).await;
            let failure = network.failed_at.lock().unwrap().unwrap();
            let after_failure = network.requests.load(SeqCst);
            for _ in 0..10 {
                network.arrivals.send_modify(|turn| *turn += 1);
            }
            let just_before_retry = failure + seconds(2) - millis(5);
            advance(just_before_retry.saturating_duration_since(Instant::now())).await;
            task::yield_now().await;
            assert_eq!(network.requests.load(SeqCst), after_failure);

            advance(millis(5)).await;
            until(|| node.trace.wakes.load(SeqCst) >= wakes + 3 && node.trace.idle.load(SeqCst))
                .await;
            assert_eq!(
                node.trace.wakes.load(SeqCst),
                wakes + 3,
                "initial arrival, retry timer, one buffered-arrival look"
            );
            let after_retry = network.requests.load(SeqCst);
            advance(seconds(10)).await;
            task::yield_now().await;
            assert_eq!(network.requests.load(SeqCst), after_retry);
            node.stop.send_replace(true);
            task.await.unwrap();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn the_key_marker_opens_a_waiting_file_and_carried_mail_without_a_local_edit() {
    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (writer, source) = Node::new("writer", vec![1]);
            writer.insert("in-the-file");
            let writer_task =
                task::spawn_local(source.run(login(network.clone(), "writer"), TestClock::new()));
            until_named("the writer bootstraps the file under its first key", || {
                writer.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL") == 1
            })
            .await;

            let (reader, replica) = Node::new("reader", vec![2]);
            let reader_task = task::spawn_local(replica.run(
                login(network.clone(), "reader"),
                TestClock(Instant::now(), SimTime::seed(45)),
            ));
            until_named("the reader examines the inaccessible head", || {
                reader.trace.steps.load(SeqCst) >= 2
            })
            .await;
            assert_eq!(reader.count("SELECT count(*) FROM memories"), 0);
            writer.insert("in-the-mailbox");
            advance(seconds(2)).await;
            until_named("the reader carries the opaque mailbox envelope", || {
                reader.count("SELECT count(*) FROM shared_carried WHERE opened = 0") == 1
            })
            .await;
            assert_eq!(reader.count("SELECT count(*) FROM memories"), 0);

            reader.vault.0.lock().unwrap().push(1);
            reader.key.notify_one();
            until_named(
                "the key wake projects both the file and mailbox rows",
                || reader.count("SELECT count(*) FROM memories") == 2,
            )
            .await;
            assert_eq!(
                reader.count("SELECT count(*) FROM shared_carried WHERE opened = 0"),
                0
            );
            until_named("the reader schedules a replacement full set", || {
                reader.trace.deferred.load(SeqCst)
                    || reader.count("SELECT count(*) FROM shared_carried") == 0
            })
            .await;
            advance(seconds(601)).await;
            until_named(
                "the replacement full set confirms that the envelope was opened",
                || reader.count("SELECT count(*) FROM shared_carried") == 0,
            )
            .await;
            assert_eq!(reader.count("SELECT count(*) FROM memories"), 2);

            writer.stop.send_replace(true);
            reader.stop.send_replace(true);
            writer_task.await.unwrap();
            reader_task.await.unwrap();
        })
        .await;
}

fn insert_bulk(node: &Node, rows: i64) {
    node.db.with_connection(|conn| conn.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < ?1)
         INSERT INTO memories(global_id,level,owner_id,category,origin_category,content,normalized_hash,
             importance,first_seen_at,last_seen_at,created_at,updated_at,status)
         SELECT printf('memory-%06d',i), 'project', 'p', 'swe:architecture','ARCHITECTURE',
             printf('measured row %d ',i) || hex(randomblob(150)) || printf('%01200d',0),
             printf('hash:%d',i),10,1,1,1,1,'active' FROM n",
        [rows],
    ).unwrap());
}

async fn provision_measured_file(
    network: &Network,
    rows: u64,
    old_stream: Option<serde_json::Value>,
) {
    use mc_share::{
        wire::{self, Head, Part},
        Content, Rank, Version,
    };

    let (writer, _) = Node::new("writer", vec![1]);
    writer.insert("specimen");
    let specimen = writer.db.with_connection(|conn| {
        let id = conn
            .query_row(
                "SELECT id FROM memories WHERE global_id = 'specimen'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        mc_db::shared_changes::build_body(conn, "memory", id, None)
            .unwrap()
            .unwrap()
    });
    let seal = VaultSeal::new(writer.vault.clone());
    seal.refresh(writer.vault.as_ref()).await;
    let file = "measured-full-set";
    let batch = 200;
    let mut hub = network.data.lock().await;
    for (index, first) in (0..rows).step_by(batch as usize).enumerate() {
        let versions = (first..(first + batch).min(rows)).map(|row| {
            let mut fields = specimen.clone();
            let mut bits = (row + 1).wrapping_mul(0x9e3779b97f4a7c15);
            let mut text = format!("Measured memory {row}: ");
            for _ in 0..300 {
                bits ^= bits << 13;
                bits ^= bits >> 7;
                bits ^= bits << 17;
                text.push(char::from(33 + (bits % 90) as u8));
            }
            text.push_str(&"A memory records the durable rule, why it is needed, and the project it applies to. ".repeat(16));
            text.truncate(1500);
            fields.insert("content".into(), text.into());
            fields.insert("normalized_hash".into(), format!("hash:{row}").into());
            Version::new(format!("r.{row:032x}"), Rank { tie: row, ..Rank::default() }, Content::Body { fields }).unwrap()
        }).collect();
        let part = Part {
            versions,
            carried: Vec::new(),
        };
        let index = index as u32;
        let bytes = wire::encode_part(&seal, 1, file, index, &part)
            .await
            .unwrap();
        assert!(matches!(
            hub.upload(
                &PartName {
                    file: file.into(),
                    index
                },
                &bytes
            )
            .await,
            Ok(Published::Accepted(_))
        ));
    }
    let head = Head {
        line: "measured-line".into(),
        created: 1,
        at: 0,
        at_id: None,
        chain: Vec::new(),
        parts: rows.div_ceil(batch) as u32,
        rows,
        previous: None,
        settled: Vec::new(),
        written_at: TestClock::new().now_ms(),
        old_stream,
        extra: Default::default(),
    };
    let bytes = wire::encode_head(&seal, 1, file, &head).await.unwrap();
    assert!(matches!(
        hub.replace_head(None, &bytes).await,
        Ok(Published::Accepted(_))
    ));
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct ChatSample {
    waits: Vec<Duration>,
    longest_commit: Duration,
}

#[cfg(target_os = "linux")]
fn chat_writer(db: Arc<ContextDb>, samples: usize) -> std::thread::JoinHandle<ChatSample> {
    std::thread::Builder::new()
        .name("test-chat-writer".into())
        .spawn(move || {
            crate::thread_protection::protect_or_abort("sharing contention test writer");
            let mut sample = ChatSample::default();
            for revision in 0..samples as i64 {
                let before = std::time::Instant::now();
                db.with_connection(|conn| {
                    let tx = conn
                        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                        .unwrap();
                    sample.waits.push(before.elapsed());
                    tx.execute(
                        "INSERT INTO context_store_meta(key,value) VALUES ('chat-progress',?1)
                            ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [revision],
                    )
                    .unwrap();
                    let committing = std::time::Instant::now();
                    tx.commit().unwrap();
                    sample.longest_commit = sample.longest_commit.max(committing.elapsed());
                });
                std::thread::sleep(millis(1));
            }
            sample
        })
        .unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "release measurement of receiving 63,000 rows beside ten writes per second"]
async fn measure_release_receive_with_a_chat_write_every_hundred_ms() {
    use std::{sync::mpsc, time::Instant as Wall};

    LocalSet::new().run_until(async {
        const ROWS: u64 = 63_000;
        let network = Network::new();
        let provisioning = Wall::now();
        provision_measured_file(&network, ROWS, None).await;
        eprintln!("release receive: prepared {ROWS} fixture rows in {:?}", provisioning.elapsed());
        let (reader, mut live) = Node::new("reader", vec![1]);
        let checkpoint = Arc::new(super::super::checkpoint::Checkpoint::default());
        let samples = Arc::new(Mutex::new(Vec::new()));
        let captured = samples.clone();
        let pace = checkpoint.clone();
        live.checkpoint = checkpoint.clone();
        live.store = live.store.with_write_checkpoint(move |sample| {
            captured.lock().unwrap().push(sample);
            pace.after_write(sample.work + sample.commit)
        });
        let pause = checkpoint.clone();
        live.store = live.store.with_busy_pause(move |delay| pause.pause(delay));

        let (end, finish_chat) = mpsc::channel();
        let chat_db = reader.db.clone();
        let chat = std::thread::spawn(move || {
            crate::thread_protection::protect_or_abort("sharing contention test writer");
            let mut deadline = Wall::now();
            let mut count = 0;
            let mut wait = Duration::ZERO;
            loop {
                let start = Wall::now();
                chat_db.with_connection(|conn| {
                    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).unwrap();
                    wait = wait.max(start.elapsed());
                    tx.execute("INSERT INTO context_store_meta(key,value) VALUES ('chat-progress',?1)
                                ON CONFLICT(key) DO UPDATE SET value = excluded.value", [count]).unwrap();
                    tx.commit().unwrap();
                });
                count += 1;
                deadline += millis(100);
                if finish_chat.recv_timeout(deadline.saturating_duration_since(Wall::now())) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return (count, wait);
                }
                deadline = deadline.max(Wall::now());
            }
        });
        let progress = rusqlite::Connection::open_with_flags(
            reader._dir.path().join("context.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ).unwrap();
        let started = Wall::now();
        let (owner, stopped) = super::super::spawn_owner(live, login(network, "reader"), tokio::runtime::Handle::current()).unwrap();
        let mut previous = 0;
        let mut advanced = started;
        let mut marks = [None; 3];
        loop {
            let credited = progress.query_row("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL", [], |r| r.get::<_, i64>(0)).unwrap() as u64;
            for (i, count) in [1, ROWS / 2, ROWS].into_iter().enumerate() {
                if credited >= count && marks[i].is_none() {
                    let elapsed = started.elapsed();
                    marks[i] = Some(elapsed);
                    eprintln!("release receive: {count} credits reached after {elapsed:?}");
                }
            }
            if credited == ROWS {
                break;
            }
            if credited != previous {
                previous = credited;
                advanced = Wall::now();
            }
            assert!(advanced.elapsed() < seconds(60), "no progress at {previous} credited rows"); // timing-ok: This measurement's watchdog bounds time without receiving rows.
            tokio::time::sleep(millis(100)).await; // timing-ok: Observe progress without competing for the writer connection.
        }
        let pacing = checkpoint.waited();
        end.send(()).unwrap();
        let (chat_count, chat_wait) = chat.join().unwrap();
        eprintln!("release receive: {chat_count} chat writes; longest lock wait {chat_wait:?}");
        {
            let samples = samples.lock().unwrap();
            let work: Duration = samples.iter().map(|sample| sample.work).sum();
            let commit: Duration = samples.iter().map(|sample| sample.commit).sum();
            eprintln!("release receive: {} sharing transactions: {work:?} work, {commit:?} commit; {pacing:?} checkpoint wait", samples.len());
        }
        checkpoint.stop();
        reader.stop.send_replace(true);
        let _ = tokio::time::timeout(seconds(5), stopped).await.unwrap();
        owner.join().unwrap();
        assert_eq!(reader.count("SELECT count(*) FROM memories"), ROWS as i64);
    }).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "contention measurement over 63,000 projected rows"]
async fn measure_chat_wait_while_receiving_sixty_three_thousand_rows() {
    use std::time::Instant as Wall;

    LocalSet::new().run_until(async {
        const ROWS: u64 = 63_000;
        const SAMPLES: usize = 200_000;
        let network = Network::new();
        // Build the input before starting the timer and the unrelated chat
        // writer. The receiver still opens and installs every wire part.
        provision_measured_file(&network, ROWS, None).await;

        let (reader, mut replica) = Node::new("reader", vec![1]);
        let pauses = Arc::new(super::super::checkpoint::Checkpoint::default());
        let writes = Arc::new(Mutex::new(Vec::new()));
        let observations = writes.clone();
        let pace = pauses.clone();
        replica.checkpoint = pauses.clone();
        replica.store = replica.store.with_write_checkpoint(move |sample| {
            observations.lock().unwrap().push(sample);
            pace.after_write(sample.work + sample.commit)
        });
        let while_busy = replica.checkpoint.clone();
        replica.store = replica.store.with_busy_pause(move |delay| while_busy.pause(delay));
        let control_at = Wall::now();
        let control = chat_writer(reader.db.clone(), SAMPLES).join().unwrap();
        let control_time = control_at.elapsed();
        let chat = chat_writer(reader.db.clone(), SAMPLES);

        // Inspect committed progress through another WAL connection so the
        // measurement itself doesn't compete for the chat writer's lock.
        let progress = rusqlite::Connection::open_with_flags(
            reader._dir.path().join("context.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ).unwrap();
        let before = Wall::now();
        let (receiver, stopped) = super::super::spawn_owner(replica, login(network, "reader"), tokio::runtime::Handle::current()).unwrap();
        let mut last = 0;
        let mut moved_at = Wall::now();
        while last != ROWS as i64 {
            tokio::time::sleep(millis(250)).await; // timing-ok: This ignored benchmark polls for committed progress under real contention.
            let credited = progress.query_row("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL", [], |row| row.get::<_, i64>(0)).unwrap();
            if credited != last {
                last = credited;
                moved_at = Wall::now();
            }
            assert!(moved_at.elapsed() < seconds(60), "no receive progress after 60s at {last} credited rows"); // timing-ok: This watchdog bounds only time without progress in the ignored measurement.
        }
        let receive = before.elapsed();
        let completed_with_chat = !chat.is_finished();
        let overlap: i64 = progress.query_row("SELECT value FROM context_store_meta WHERE key = 'chat-progress'", [], |row| row.get::<_, String>(0)).unwrap().parse().unwrap();
        let concurrent = chat.join().unwrap();
        pauses.stop();
        reader.stop.send_replace(true);
        let _ = tokio::time::timeout(seconds(5), stopped).await.unwrap();
        receiver.join().unwrap();

        let longest = |run: &ChatSample| run.waits.iter().max().copied().unwrap();
        let over = |run: &ChatSample, limit| run.waits.iter().filter(|wait| **wait > limit).count();
        let tolerated = control.longest_commit + millis(100);
        let outliers = over(&concurrent, tolerated);
        let writes = writes.lock().unwrap();
        let peak = writes.iter().max_by_key(|sample| sample.work + sample.commit).unwrap();
        let longest_work = writes.iter().map(|sample| sample.work).max().unwrap();
        let longest_commit = writes.iter().map(|sample| sample.commit).max().unwrap();
        eprintln!("control: {SAMPLES} chat writes in {control_time:?}; longest wait {:?}, {} over 100ms, longest commit {:?}", longest(&control), over(&control, millis(100)), control.longest_commit);
        eprintln!("with sharing: {ROWS} rows in {receive:?}, {SAMPLES} chat writes (~{} before merge completion; chat still running: {completed_with_chat}); longest wait {:?}, {} over 100ms, {outliers} over {tolerated:?}, longest chat commit {:?}; longest sharing transaction {:?} work + {:?} commit; longest work {longest_work:?}, longest commit {longest_commit:?}", overlap + 1, longest(&concurrent), over(&concurrent, millis(100)), concurrent.longest_commit, peak.work, peak.commit);
        assert_eq!(reader.count("SELECT count(*) FROM memories"), ROWS as i64);
        assert_eq!(reader.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL"), ROWS as i64);
        assert!(longest_work < millis(100), "a sharing transaction used 100 ms or more before commit");
        assert!(outliers * 10_000 <= SAMPLES, "more than one in 10,000 chat waits exceeded the control's longest commit plus 100 ms");
    }).await;
}

#[tokio::test]
async fn stop_after_a_commit_inside_a_full_file_check_preserves_the_partial_merge() {
    async fn wait_until(mut done: impl FnMut() -> bool) {
        tokio::time::timeout(seconds(120), async {
            while !done() {
                tokio::time::sleep(millis(5)).await;
            }
        })
        .await
        .expect("the test file finishes outside the interrupted receive");
    }

    LocalSet::new()
        .run_until(async {
            let network = Network::new();
            let (writer, source) = Node::new("writer", vec![1]);
            insert_bulk(&writer, 1000);
            let writer_task =
                task::spawn_local(source.run(login(network.clone(), "writer"), TestClock::new()));
            wait_until(|| {
                writer.count("SELECT count(*) FROM shared_rows WHERE credit_file IS NOT NULL")
                    == 1000
            })
            .await;

            let (reader, mut replica) = Node::new("reader", vec![1]);
            let db = reader.db.clone();
            let checkpoint = replica.checkpoint.clone();
            let pace = checkpoint.clone();
            let (at_commit, committed) = tokio::sync::oneshot::channel();
            let at_commit = Mutex::new(Some(at_commit));
            let (release, resume) = std::sync::mpsc::channel();
            replica.store = replica.store.with_write_checkpoint(move |sample| {
                let rows: i64 = db.with_connection(|conn| {
                    conn.query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
                        .unwrap()
                });
                if let Some(at_commit) = (rows > 0)
                    .then(|| at_commit.lock().unwrap().take())
                    .flatten()
                {
                    assert!(rows < 1000, "the interruption is inside the file check");
                    at_commit.send(rows).unwrap();
                    resume
                        .recv_timeout(seconds(5))
                        .expect("the module runtime can run while the owner waits");
                }
                pace.after_write(sample.work + sample.commit)
            });
            let (worker, stopped) = super::super::spawn_owner(
                replica,
                login(network.clone(), "reader"),
                tokio::runtime::Handle::current(),
            )
            .unwrap();
            let partial = tokio::time::timeout(seconds(5), committed)
                .await
                .unwrap()
                .unwrap();
            tokio::time::sleep(millis(1)).await;
            checkpoint.stop();
            reader.stop.send_replace(true);
            release.send(()).unwrap();
            let _ = tokio::time::timeout(seconds(5), stopped).await.unwrap();
            worker.join().unwrap();
            assert!((1..1000).contains(&partial));
            assert_eq!(reader.count("SELECT count(*) FROM memories"), partial);

            let (_stop, stopped) = watch::channel(false);
            let mut wakes = wakes(stopped, None);
            wakes.local = reader.db.replica_wake();
            let store = SqliteStore::new(reader.db.clone())
                .with_winner_hook(TableProjection::new("reader".into()));
            let again = Live {
                checkpoint: Arc::default(),
                rollout: None,
                erasures: 0,
                db: reader.db.clone(),
                gate: Arc::new(HubGate::new(reader.installed.clone())),
                store,
                seal: VaultSeal::new(reader.vault.clone()),
                epochs: reader.vault.clone(),
                health: Arc::new(Health::default()),
                sharing: Arc::new(Sharing::default()),
                wakes,
                export: Arc::new(super::super::export::Export::new(
                    reader.db.clone(),
                    Arc::new(|_, _| Ok(true)),
                )),
                trace: reader.trace.clone(),
            };
            let retry =
                task::spawn_local(again.run(login(network.clone(), "reader"), TestClock::new()));
            wait_until(|| reader.count("SELECT count(*) FROM memories") == 1000).await;
            _stop.send_replace(true);
            writer.stop.send_replace(true);
            retry.await.unwrap();
            writer_task.await.unwrap();
        })
        .await;
}
