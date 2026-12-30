use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mc_db::shared_store::change_over::{begin, OldStream};

use super::hub::{Ack, Hub, HubError, HubMessage, InMemoryHub, StreamInfo};
use super::hub_gate::{Admission, HubGate, HubStatus, MoveStatus, RoundError};
use super::live::registry_marker;
use super::seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer};
use super::test_support::{box_of, memory, Computer, TestSealer, KEY};
use super::Replica;

const STREAM_ID: &str = "new fleet hub id";
const OTHER_ID: &str = "old fleet hub id";

#[derive(Clone, Copy)]
pub(super) enum Reply {
    Status(&'static str, Option<&'static str>),
    Unavailable,
}

const INSTALLED: Reply = Reply::Status("installed", Some(STREAM_ID));
const JOIN_PENDING: Reply = Reply::Status("join_pending", Some(OTHER_ID));

#[derive(Clone, Default)]
struct Calls {
    trace: Arc<Mutex<Vec<String>>>,
    tripwire: Arc<Mutex<Option<Tripwire>>>,
}

struct Tripwire {
    at: &'static str,
    fire: Box<dyn FnOnce() + Send>,
}

impl Calls {
    fn add(&self, call: impl Into<String>) {
        let call = call.into();
        let tripwire = {
            let mut slot = self.tripwire.lock().unwrap();
            if slot.as_ref().is_some_and(|tripwire| tripwire.at == call) {
                slot.take()
            } else {
                None
            }
        };
        self.trace.lock().unwrap().push(call);
        if let Some(tripwire) = tripwire {
            (tripwire.fire)();
        }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.trace.lock().unwrap())
    }

    fn on(&self, at: &'static str, fire: impl FnOnce() + Send + 'static) {
        assert!(self
            .tripwire
            .lock()
            .unwrap()
            .replace(Tripwire {
                at,
                fire: Box::new(fire)
            })
            .is_none());
    }
}

struct Status {
    reply: Mutex<Reply>,
    calls: Calls,
}

#[async_trait]
impl MoveStatus for Status {
    async fn read(&self) -> Option<HubStatus> {
        let reply = *self.reply.lock().unwrap();
        self.calls.add("status");
        match reply {
            Reply::Status(state, id) => Some(HubStatus {
                state: state.into(),
                installed_hub_id: id.map(str::to_owned),
            }),
            Reply::Unavailable => None,
        }
    }
}

struct TraceHub(Arc<InMemoryHub>, Calls, bool);

#[async_trait]
impl Hub for TraceHub {
    async fn publish(&self, subject: &str, id: &str, bytes: Vec<u8>) -> Result<Ack, HubError> {
        self.1.add("publish");
        self.0.publish(subject, id, bytes).await
    }

    async fn fetch(&self, after: u64, max: usize) -> Result<Vec<HubMessage>, HubError> {
        self.1.add(format!("fetch {after}"));
        self.0.fetch(after, max).await
    }

    async fn info(&self) -> Result<StreamInfo, HubError> {
        self.1.add("info");
        self.0.info().await
    }

    async fn get(&self, seq: u64) -> Result<Option<HubMessage>, HubError> {
        self.1.add(format!("get {seq}"));
        self.0.get(seq).await
    }

    async fn ack(&self, seq: u64) -> Result<(), HubError> {
        self.1.add(format!("ack {seq}"));
        self.0.ack(seq).await
    }

    async fn starts_consumer(&self, after: u64) -> bool {
        self.1.add(format!("starts_consumer {after}"));
        self.2
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VaultCall {
    Open,
    Seal,
}

struct TraceVault {
    inner: Arc<TestSealer>,
    calls: Calls,
    refuse: Option<VaultCall>,
}

impl TraceVault {
    fn new(inner: Arc<TestSealer>, calls: Calls) -> Self {
        Self {
            inner,
            calls,
            refuse: None,
        }
    }

    fn check(&self, call: VaultCall) -> Result<(), SealError> {
        if self.refuse == Some(call) {
            Err(SealError {
                code: "fixture: vault unavailable".into(),
                transient: true,
            })
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl Sealer for TraceVault {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        self.calls.add(format!("seal {}", items.len()));
        self.check(VaultCall::Seal)?;
        self.inner.seal_batch(items).await
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        self.calls.add(format!("open {}", items.len()));
        self.check(VaultCall::Open)?;
        self.inner.open_batch(items).await
    }
}

struct Fixture {
    computer: Computer,
    stream: Arc<InMemoryHub>,
    gate: Arc<HubGate>,
    status: Arc<Status>,
    calls: Calls,
    initial_ack_count: usize,
}

impl Fixture {
    async fn new(reply: Reply, same_stream: bool) -> Self {
        Self::with_receiver_key(reply, same_stream, KEY).await
    }

    async fn with_receiver_key(reply: Reply, same_stream: bool, key: [u8; 32]) -> Self {
        let old_hub = InMemoryHub::new();
        let mut computer = Computer::new(&old_hub, 1);
        memory(&computer, "pj-a", "Already shared.");
        computer.sync().await;
        assert_eq!(computer.replica.position().unwrap(), 1);
        let stream = if same_stream {
            old_hub
        } else {
            InMemoryHub::new()
        };
        let sender = Computer::new(&stream, 2);
        memory(&sender, "pj-a", "First arrival.");
        memory(&sender, "pj-a", "Second arrival.");
        sender.sync().await;
        let initial_ack_count = stream.acked().len();
        memory(&computer, "pj-a", "Waiting in the outbox.");

        let calls = Calls::default();
        let status = Arc::new(Status {
            reply: Mutex::new(reply),
            calls: calls.clone(),
        });
        let gate = Arc::new(HubGate::new(status.clone()));
        computer.replica = Replica::new(
            computer.db.clone(),
            Arc::new(TraceHub(stream.clone(), calls.clone(), !same_stream)),
            Arc::new(TraceVault::new(TestSealer::new(key, 1), calls.clone())),
            box_of(1),
        );
        if same_stream {
            computer.replica.caught_up.store(true, Ordering::SeqCst);
        }
        Self {
            computer,
            stream,
            gate,
            status,
            calls,
            initial_ack_count,
        }
    }

    async fn round(&self, stream_id: Option<&str>) -> Option<usize> {
        self.round_result(stream_id).await.unwrap()
    }

    async fn round_result(&self, stream_id: Option<&str>) -> Result<Option<usize>, String> {
        self.computer.replica.round(&self.gate, stream_id).await
    }

    fn outbox(&self) -> Vec<String> {
        self.computer.texts("SELECT json_array(id, kind, local_id, global_id, revision, created_at, state, sender, frozen) FROM replica_outbox ORDER BY id")
    }

    fn catch_up_again(&self) {
        self.computer
            .replica
            .caught_up
            .store(false, Ordering::SeqCst);
    }

    fn status_at(&self, call: &'static str, reply: Reply, mark: bool) {
        self.calls.on(call, self.change_status(reply, mark));
    }

    fn begin_change_over(&self) -> impl FnOnce() + Send + 'static {
        let db = self.computer.db.clone();
        let last_seq = self.stream.messages().last().unwrap().seq;
        move || {
            begin(
                &db,
                OldStream {
                    last_seq,
                    gap: false,
                },
            )
            .unwrap()
        }
    }

    fn change_status(&self, reply: Reply, mark: bool) -> impl FnOnce() + Send + 'static {
        let status = self.status.clone();
        let gate = self.gate.clone();
        move || {
            *status.reply.lock().unwrap() = reply;
            if mark {
                let (_, _, changed) = registry_marker(Arc::new(tokio::sync::Notify::new()), gate);
                changed();
            }
        }
    }

    fn restore_first_message(&self) {
        self.computer.execute(
            "INSERT INTO replica_restore (global_id, seq)
             SELECT global_id, 1 FROM memories WHERE content = 'Already shared.'",
        );
    }

    fn assert_reads_unchanged(&self, outbox: &[String]) {
        assert_eq!(self.computer.replica.position().unwrap(), 1);
        assert!(self.acked().is_empty());
        assert_eq!(self.outbox(), outbox);
        self.assert_no_rejects();
    }

    fn assert_frozen_send(&self) {
        assert_eq!(
            self.computer.texts(
                "SELECT state FROM replica_outbox WHERE sender IS NOT NULL AND frozen IS NOT NULL"
            ),
            ["sending"]
        );
        assert_eq!(self.outbox().len(), 1);
        assert_eq!(self.stream.messages().len(), 3);
        self.assert_no_rejects();
    }

    async fn hold_trace(&self) -> Vec<String> {
        assert_eq!(self.round(Some(STREAM_ID)).await, None);
        #[cfg(feature = "memory-replica")]
        assert!(self.gate.held_since().is_some());
        let calls = self.calls.take();
        assert_eq!(
            calls.last().map(String::as_str),
            Some("status"),
            "{calls:?}"
        );
        calls
    }

    fn assert_no_rejects(&self) {
        assert_eq!(
            self.computer
                .value::<i64>("SELECT COUNT(*) FROM replica_rejects"),
            0
        );
    }

    fn acked(&self) -> Vec<u64> {
        self.stream.acked()[self.initial_ack_count..].to_vec()
    }

    async fn expect_held(&self, stream_id: Option<&str>) {
        let position = self.computer.replica.position().unwrap();
        let store_id = self.computer.store_id();
        let outbox = self.outbox();
        assert_eq!(outbox.len(), 1, "the fixture has one pending local write");
        let stream_size = self.stream.messages().len();
        let outcome = self.round(stream_id).await;
        assert_eq!(
            self.calls.take(),
            ["status"],
            "hold before all stream and vault operations"
        );
        assert_eq!(outcome, None);
        assert_eq!(self.computer.replica.position().unwrap(), position);
        assert_eq!(self.computer.store_id(), store_id, "no start-over");
        assert_eq!(self.outbox(), outbox);
        assert_eq!(self.stream.messages().len(), stream_size);
        assert_eq!(
            self.computer.live(),
            ["Already shared.", "Waiting in the outbox."]
        );
        assert_eq!(
            self.computer
                .value::<i64>("SELECT COUNT(*) FROM replica_rejects"),
            0
        );
    }
}

macro_rules! hold_case {
    ($name:ident, $reply:expr, $stream:expr) => {
        #[tokio::test]
        async fn $name() {
            Fixture::new($reply, false).await.expect_held($stream).await;
        }
    };
}

hold_case!(
    join_pending_holds_a_new_stream,
    Reply::Status("join_pending", Some(STREAM_ID)),
    Some(STREAM_ID)
);
hold_case!(
    installed_for_a_different_hub_holds,
    Reply::Status("installed", Some(OTHER_ID)),
    Some(STREAM_ID)
);
hold_case!(
    seeding_holds,
    Reply::Status("seeding", Some(STREAM_ID)),
    Some(STREAM_ID)
);
hold_case!(
    fenced_holds,
    Reply::Status("fenced", Some(STREAM_ID)),
    Some(STREAM_ID)
);
hold_case!(
    backfill_incomplete_holds,
    Reply::Status("backfill_incomplete", Some(STREAM_ID)),
    Some(STREAM_ID)
);
hold_case!(
    unrecognized_state_holds,
    Reply::Status("future", Some(STREAM_ID)),
    Some(STREAM_ID)
);
hold_case!(
    missing_installed_hub_holds,
    Reply::Status("installed", None),
    Some(STREAM_ID)
);
hold_case!(
    empty_installed_hub_holds,
    Reply::Status("installed", Some("")),
    Some(STREAM_ID)
);
hold_case!(
    missing_stream_hub_holds,
    Reply::Status("installed", Some(STREAM_ID)),
    None
);
hold_case!(
    unavailable_status_holds,
    Reply::Unavailable,
    Some(STREAM_ID)
);

#[tokio::test]
async fn installing_the_hub_resumes_a_new_stream_once_and_applies_in_order() {
    let fixture = Fixture::new(Reply::Status("join_pending", Some(OTHER_ID)), false).await;
    fixture.expect_held(Some(STREAM_ID)).await;
    let old_store_id = fixture.computer.store_id();
    *fixture.status.reply.lock().unwrap() = Reply::Status("installed", Some(STREAM_ID));

    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(2));
    assert_eq!(fixture.computer.replica.position().unwrap(), 2);
    assert_eq!(fixture.computer.texts("SELECT content FROM memories JOIN replica_ids r ON r.local_id = memories.id WHERE r.kind = 'memory' AND r.seq IS NOT NULL ORDER BY r.seq"), ["First arrival.", "Second arrival."]);
    let calls = fixture.calls.take();
    assert_eq!(calls[0], "status");
    let acked: Vec<_> = calls
        .iter()
        .filter(|call| call.starts_with("ack "))
        .map(String::as_str)
        .collect();
    assert_eq!(acked, ["ack 1", "ack 2"]);
    let store_id = fixture.computer.store_id();
    assert_ne!(
        store_id, old_store_id,
        "start-over ran when the gate opened"
    );
    assert_eq!(
        fixture.stream.messages().len(),
        4,
        "two rows requeued and sent"
    );

    assert_eq!(
        fixture.round(Some(STREAM_ID)).await,
        Some(2),
        "only reads back its sends"
    );
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(0));
    assert_eq!(
        fixture.stream.messages().len(),
        4,
        "sends were not repeated"
    );
    assert_eq!(
        fixture.computer.store_id(),
        store_id,
        "no second start-over"
    );
    assert!(fixture.outbox().is_empty());
}

#[tokio::test]
async fn installed_steady_round_reads_status_once_on_entry_and_once_per_batch() {
    let reply = Reply::Status("installed", Some(STREAM_ID));
    let before = Fixture::new(reply, true).await;
    let after = Fixture::new(reply, true).await;
    assert_eq!(before.computer.replica.run_round().await, Ok(3));
    let baseline = before.calls.take();
    assert_eq!(
        baseline,
        [
            "starts_consumer 1",
            "fetch 1",
            "open 2",
            "ack 2",
            "ack 3",
            "seal 1",
            "publish"
        ]
    );
    assert_eq!(after.round(Some(STREAM_ID)).await, Some(3));
    let admitted = after.calls.take();
    assert_eq!(admitted[0], "status");
    assert_eq!(admitted.iter().filter(|call| *call == "status").count(), 3);
    assert_eq!(without_status(&admitted), baseline);
}

fn without_status(calls: &[String]) -> Vec<String> {
    calls
        .iter()
        .filter(|call| *call != "status")
        .cloned()
        .collect()
}

#[tokio::test]
async fn marker_after_entry_preserves_the_copied_stores_identity() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.catch_up_again();
    fixture
        .computer
        .execute("UPDATE replica_state SET box_id = 'previous box' WHERE id = 1");
    let store_id = fixture.computer.store_id();
    let outbox = fixture.outbox();

    // The marker can arrive on another thread after entry admission, before
    // catch-up starts. Place it in that gap without a scheduling race.
    let admission = Admission::new(&fixture.gate, Some(STREAM_ID));
    admission.boundary().await.unwrap();
    fixture.change_status(JOIN_PENDING, true)();
    let result = fixture.computer.replica.catch_up(&admission).await;

    assert_eq!(
        fixture.computer.store_id(),
        store_id,
        "no store id rotation"
    );
    assert_eq!(
        fixture
            .computer
            .value::<String>("SELECT box_id FROM replica_state WHERE id = 1"),
        "previous box"
    );
    assert!(matches!(result, Err(RoundError::Held)));
    assert!(without_status(&fixture.calls.take()).is_empty());
    fixture.assert_reads_unchanged(&outbox);
}

#[tokio::test]
async fn marker_at_new_consumer_stops_before_stream_info() {
    let mut fixture = Fixture::new(INSTALLED, true).await;
    fixture.computer.replica.hub = Arc::new(TraceHub(
        fixture.stream.clone(),
        fixture.calls.clone(),
        true,
    ));
    let outbox = fixture.outbox();
    fixture.status_at("starts_consumer 1", JOIN_PENDING, true);

    assert_eq!(
        without_status(&fixture.hold_trace().await),
        ["starts_consumer 1"],
        "do not ask the hub for stream info after the marker"
    );
    fixture.assert_reads_unchanged(&outbox);
}

#[tokio::test]
async fn marker_at_position_read_preserves_unrecorded_stream_creation_time() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.catch_up_again();
    // An older store can have a matching position and message id without a
    // creation time. Recording the stream then changes metadata, not position.
    fixture
        .computer
        .execute("UPDATE replica_state SET stream_created = NULL WHERE id = 1");
    let creation_time = || {
        fixture
            .computer
            .value::<Option<String>>("SELECT stream_created FROM replica_state WHERE id = 1")
    };
    let info = fixture.stream.info().await.unwrap();
    let stored = fixture.stream.get(1).await.unwrap();
    fixture.computer.db.with_connection(|conn| {
        assert_eq!(
            super::stream_recreated(conn, &info, 1, Some(&stored)).unwrap(),
            None
        );
    });
    let outbox = fixture.outbox();
    let store_id = fixture.computer.store_id();
    fixture.status_at("get 1", JOIN_PENDING, true);

    assert_eq!(
        without_status(&fixture.hold_trace().await),
        ["info", "get 1"]
    );
    assert_eq!(creation_time(), None, "no metadata write after the marker");
    assert_eq!(fixture.computer.store_id(), store_id, "no stream reset");
    fixture.assert_reads_unchanged(&outbox);

    fixture.change_status(INSTALLED, false)();
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(1));
    assert_eq!(creation_time(), Some(info.created));
    assert_eq!(fixture.computer.store_id(), store_id);
    assert_eq!(fixture.acked(), [2, 3]);
}

#[tokio::test]
async fn marker_at_consumer_probe_without_restores_stops_before_fetch() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    fixture.status_at("starts_consumer 1", JOIN_PENDING, true);

    assert_eq!(
        without_status(&fixture.hold_trace().await),
        ["starts_consumer 1"],
        "do not fetch new arrivals after the marker"
    );
    fixture.assert_reads_unchanged(&outbox);
}

#[tokio::test]
async fn marker_at_consumer_probe_stops_before_restore_get() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    fixture.restore_first_message();
    let queued = || {
        fixture
            .computer
            .texts("SELECT json_array(global_id, seq) FROM replica_restore")
    };
    let before = queued();
    assert_eq!(before.len(), 1);
    fixture.status_at("starts_consumer 1", JOIN_PENDING, true);

    assert_eq!(
        without_status(&fixture.hold_trace().await),
        ["starts_consumer 1"],
        "do not retrieve a queued restore after the marker"
    );
    assert_eq!(queued(), before);
    fixture.assert_reads_unchanged(&outbox);
}

#[tokio::test]
async fn restore_batch_rereads_state_before_the_257th_get_without_a_marker() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    // The stream ends at sequence 3. Restoring a missing sequence removes the
    // queued entry without calling the vault, advancing position, or writing a reject.
    fixture.computer.execute(
        "WITH RECURSIVE seqs(seq) AS (
            SELECT 4 UNION ALL SELECT seq + 1 FROM seqs WHERE seq < 260
         ) INSERT INTO replica_restore (global_id, seq)
         SELECT printf('missing-%d', seq), seq FROM seqs",
    );
    fixture.status_at("get 259", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    let expected: Vec<_> = std::iter::once("starts_consumer 1".to_owned())
        .chain((4..=259).map(|seq| format!("get {seq}")))
        .collect();
    let queued = || {
        fixture
            .computer
            .texts("SELECT global_id FROM replica_restore ORDER BY seq")
    };
    assert_eq!(
        queued(),
        ["missing-260"],
        "only the current restore batch may finish"
    );
    assert_eq!(without_status(&calls), expected);
    fixture.assert_reads_unchanged(&outbox);

    fixture.change_status(INSTALLED, false)();
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(3));
    assert!(queued().is_empty());
    assert_eq!(fixture.acked(), [2, 3]);
}

#[tokio::test]
async fn restore_auth_failure_keeps_the_queue_when_the_installed_hub_changed() {
    let mut fixture = Fixture::with_receiver_key(INSTALLED, true, [0xab; 32]).await;
    let outbox = fixture.outbox();
    fixture.restore_first_message();
    fixture.status_at("open 1", Reply::Status("installed", Some(OTHER_ID)), false);

    assert_eq!(
        without_status(&fixture.hold_trace().await),
        ["starts_consumer 1", "get 1", "open 1"]
    );
    assert_eq!(
        fixture
            .computer
            .texts("SELECT global_id FROM replica_restore WHERE seq = 1"),
        fixture
            .computer
            .texts("SELECT global_id FROM memories WHERE content = 'Already shared.'"),
        "an authentication failure after the hub change must not discard a restore"
    );
    fixture.assert_reads_unchanged(&outbox);

    fixture.computer.replica.sealer = Arc::new(TraceVault::new(
        TestSealer::new(KEY, 1),
        fixture.calls.clone(),
    ));
    fixture.change_status(INSTALLED, false)();
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(3));
    assert_eq!(
        fixture
            .computer
            .value::<i64>("SELECT COUNT(*) FROM replica_restore"),
        0
    );
    assert_eq!(fixture.acked(), [2, 3]);
    fixture.assert_no_rejects();
}

#[tokio::test]
async fn marker_during_refused_open_returns_a_hold_not_a_vault_failure() {
    let mut fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    fixture.computer.replica.sealer = Arc::new(TraceVault {
        refuse: Some(VaultCall::Open),
        ..TraceVault::new(TestSealer::new(KEY, 1), fixture.calls.clone())
    });
    fixture.status_at("open 2", JOIN_PENDING, true);

    let result = fixture.round_result(Some(STREAM_ID)).await;
    assert_eq!(
        without_status(&fixture.calls.take()),
        ["starts_consumer 1", "fetch 1", "open 2"]
    );
    fixture.assert_reads_unchanged(&outbox);
    assert_eq!(
        result,
        Ok(None),
        "the hub hold takes precedence over the vault error"
    );
}

#[tokio::test]
async fn marker_during_claim_leaves_frozen_outbox_before_seal() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let admission = Admission::new(&fixture.gate, Some(STREAM_ID));
    // Start at sending so the next SQLite write commit is the outbox claim,
    // not the apply transaction for an incoming record.
    let mark = Mutex::new(Some(fixture.change_status(JOIN_PENDING, true)));
    fixture.computer.db.with_connection(|conn| {
        conn.commit_hook(Some(move || {
            if let Some(mark) = mark.lock().unwrap().take() {
                mark();
            }
            false // Allow the already admitted claim to commit.
        }))
        .unwrap();
    });

    let result = fixture.computer.replica.publish_admitted(&admission).await;
    assert!(
        without_status(&fixture.calls.take()).is_empty(),
        "do not seal a claimed record after the marker"
    );
    assert!(matches!(result, Err(RoundError::Held)));
    fixture.assert_frozen_send();
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());

    fixture.change_status(INSTALLED, false)();
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(3));
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(1));
    assert_eq!(fixture.stream.messages().len(), 4);
    assert!(fixture.outbox().is_empty());
}

#[tokio::test]
async fn marker_during_refused_seal_returns_a_hold_with_the_send_retryable() {
    let mut fixture = Fixture::new(INSTALLED, true).await;
    fixture.computer.replica.sealer = Arc::new(TraceVault {
        refuse: Some(VaultCall::Seal),
        ..TraceVault::new(TestSealer::new(KEY, 1), fixture.calls.clone())
    });
    fixture.status_at("seal 1", JOIN_PENDING, true);

    let result = fixture.round_result(Some(STREAM_ID)).await;
    assert_eq!(
        without_status(&fixture.calls.take()),
        [
            "starts_consumer 1",
            "fetch 1",
            "open 2",
            "ack 2",
            "ack 3",
            "seal 1"
        ]
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
    assert_eq!(fixture.acked(), [2, 3]);
    fixture.assert_frozen_send();
    assert_eq!(
        result,
        Ok(None),
        "the hub hold takes precedence over the vault error"
    );
}

#[tokio::test]
async fn first_info_flip_without_marker_holds_before_reset_apply_or_publish() {
    let fixture = Fixture::new(INSTALLED, false).await;
    let store_id = fixture.computer.store_id();
    let outbox = fixture.outbox();
    fixture.status_at("info", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    assert!(
        calls[2..calls.len() - 1].len() <= super::BATCH,
        "without a marker, at most the current batch can finish: {calls:?}"
    );
    assert_eq!(calls, ["status", "info", "get 1", "status"]);
    assert_eq!(fixture.computer.store_id(), store_id);
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert_eq!(fixture.outbox(), outbox);
    assert_eq!(fixture.stream.messages().len(), 2);
    assert!(fixture.acked().is_empty());
    fixture.assert_no_rejects();
}

#[tokio::test]
async fn first_info_flip_with_marker_allows_only_the_operation_in_flight() {
    let fixture = Fixture::new(INSTALLED, false).await;
    let store_id = fixture.computer.store_id();
    fixture.status_at("info", JOIN_PENDING, true);

    assert_eq!(
        without_status(&fixture.hold_trace().await),
        ["info"],
        "with a marker, at most the one operation in flight may finish"
    );
    assert_eq!(fixture.computer.store_id(), store_id);
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());
    fixture.assert_no_rejects();
}

#[tokio::test]
async fn flip_before_next_catch_up_page_stops_after_the_current_page() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.catch_up_again();
    for _ in 0..super::BATCH {
        fixture.stream.inject("fixture", None, Vec::new());
    }
    fixture.status_at("ack 2", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("fetch "))
            .count(),
        1
    );
    assert_eq!(
        fixture.computer.replica.position().unwrap(),
        1 + super::BATCH as u64
    );
    assert_eq!(
        calls.iter().filter(|call| call.starts_with("ack ")).count(),
        super::BATCH,
        "without a marker, at most the current batch can finish"
    );
    assert_eq!(calls.iter().filter(|call| *call == "status").count(), 3);
}

#[tokio::test]
async fn flip_before_start_over_does_not_change_the_store_or_position() {
    let fixture = Fixture::new(INSTALLED, false).await;
    let store_id = fixture.computer.store_id();
    let outbox = fixture.outbox();
    fixture.status_at("get 1", JOIN_PENDING, false);

    assert_eq!(
        fixture.hold_trace().await,
        ["status", "info", "get 1", "status"]
    );
    assert_eq!(fixture.computer.store_id(), store_id);
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert_eq!(fixture.outbox(), outbox);
}

#[tokio::test]
async fn flip_before_join_requeue_keeps_the_store_unjoined() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.catch_up_again();
    fixture
        .computer
        .execute("UPDATE replica_state SET joined_at = NULL; DELETE FROM replica_outbox;");
    assert!(fixture.outbox().is_empty());
    fixture.status_at("ack 3", JOIN_PENDING, false);

    fixture.hold_trace().await;
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
    assert_eq!(fixture.computer.replica.joined_at().unwrap(), None);
    assert!(
        fixture.outbox().is_empty(),
        "the unsent local row was not requeued"
    );
}

#[tokio::test]
async fn flip_before_read_batch_does_not_start_the_read_after_catch_up() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.catch_up_again();
    fixture.status_at("ack 3", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("starts_consumer "))
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("fetch "))
            .count(),
        1
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
}

#[tokio::test]
async fn flip_before_send_batch_does_not_claim_or_seal_rows() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    fixture.status_at("ack 3", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    assert!(!calls
        .iter()
        .any(|call| call.starts_with("seal ") || call == "publish"));
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
    assert_eq!(fixture.outbox(), outbox);
}

#[tokio::test]
async fn marker_during_open_stops_before_the_first_apply() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.status_at("open 2", JOIN_PENDING, true);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        without_status(&calls),
        ["starts_consumer 1", "fetch 1", "open 2"]
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());
    fixture.assert_no_rejects();
}

#[tokio::test]
async fn change_over_blocks_an_old_round_before_any_stream_work() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.begin_change_over()();
    let outbox = fixture.outbox();

    assert!(fixture.round_result(Some(STREAM_ID)).await.is_err());
    assert_eq!(fixture.calls.take(), ["status"]);
    fixture.assert_reads_unchanged(&outbox);
}

#[tokio::test]
async fn change_over_after_fetch_refuses_the_inflight_arrival() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    let visible = fixture.computer.live();
    fixture.calls.on("open 2", fixture.begin_change_over());

    let error = fixture.round_result(Some(STREAM_ID)).await.unwrap_err();
    assert!(error.starts_with("applying 2:"), "{error}");
    assert_eq!(
        without_status(&fixture.calls.take()),
        ["starts_consumer 1", "fetch 1", "open 2"]
    );
    assert_eq!(fixture.computer.live(), visible);
    fixture.assert_reads_unchanged(&outbox);
}

#[tokio::test]
async fn change_over_after_get_preserves_the_unread_record_and_body() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.computer.execute(
        "UPDATE replica_state SET stream_seq = 3;
         INSERT INTO replica_rejects (stream_seq, subject, reason, recorded_at)
         VALUES (2, 'memory', 'unread by ck-mc 0.0.1: unknown level', 0);",
    );
    let visible = fixture.computer.live();
    fixture.calls.on("open 1", fixture.begin_change_over());

    assert_eq!(fixture.computer.replica.follow().await.unwrap(), 1);
    assert_eq!(
        fixture.calls.take(),
        ["starts_consumer 3", "get 2", "open 1", "fetch 3"]
    );
    assert_eq!(fixture.computer.live(), visible);
    assert_eq!(
        fixture
            .computer
            .texts("SELECT reason FROM replica_rejects WHERE stream_seq = 2"),
        ["unread by ck-mc 0.0.1: unknown level"]
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
}

#[tokio::test]
async fn change_over_after_publish_entry_refuses_the_outbox_claim() {
    let fixture = Fixture::new(INSTALLED, true).await;
    let outbox = fixture.outbox();
    assert_eq!(outbox.len(), 1);
    fixture.calls.on("status", fixture.begin_change_over());

    let admission = Admission::new(&fixture.gate, Some(STREAM_ID));
    let result = fixture.computer.replica.publish_admitted(&admission).await;
    assert!(
        matches!(result, Err(RoundError::Failed(error)) if error.starts_with("claiming the outbox:"))
    );
    assert_eq!(fixture.calls.take(), ["status"]);
    assert_eq!(fixture.outbox(), outbox);
}

#[tokio::test]
async fn marker_during_fetch_stops_before_open() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.status_at("fetch 1", JOIN_PENDING, true);

    let calls = fixture.hold_trace().await;
    assert_eq!(without_status(&calls), ["starts_consumer 1", "fetch 1"]);
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());
    fixture.assert_no_rejects();
}

#[tokio::test]
async fn marker_during_restore_open_preserves_the_restore_queue() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.computer.execute(
        "INSERT INTO replica_restore (global_id, seq)
         SELECT global_id, 1 FROM memories WHERE content = 'Already shared.'",
    );
    fixture.status_at("open 1", JOIN_PENDING, true);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        without_status(&calls),
        ["starts_consumer 1", "get 1", "open 1"]
    );
    assert_eq!(
        fixture
            .computer
            .value::<i64>("SELECT COUNT(*) FROM replica_restore"),
        1
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());
}

#[tokio::test]
async fn flip_during_restore_is_seen_before_the_new_arrivals_batch() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.computer.execute(
        "INSERT INTO replica_restore (global_id, seq)
         SELECT global_id, 1 FROM memories WHERE content = 'Already shared.'",
    );
    fixture.status_at("open 1", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        without_status(&calls),
        ["starts_consumer 1", "get 1", "open 1"]
    );
    assert_eq!(
        fixture
            .computer
            .value::<i64>("SELECT COUNT(*) FROM replica_restore"),
        0
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());
}

#[tokio::test]
async fn marker_during_ack_stops_before_the_next_apply_and_the_round_retries_it() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.status_at("ack 2", JOIN_PENDING, true);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        without_status(&calls),
        ["starts_consumer 1", "fetch 1", "open 2", "ack 2"],
        "with a marker, at most the one operation in flight may finish"
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 2);
    assert_eq!(fixture.acked(), [2]);
    assert_eq!(
        fixture.computer.live(),
        [
            "Already shared.",
            "First arrival.",
            "Waiting in the outbox."
        ]
    );
    fixture.assert_no_rejects();

    *fixture.status.reply.lock().unwrap() = INSTALLED;
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(2));
    assert_eq!(fixture.acked(), [2, 3]);
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
}

#[tokio::test]
async fn marker_mid_send_leaves_unsent_claim_retryable_and_sends_it_once() {
    let fixture = Fixture::new(INSTALLED, true).await;
    memory(&fixture.computer, "pj-a", "Waiting behind the first send.");
    fixture.status_at("publish", JOIN_PENDING, true);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        calls.iter().filter(|call| *call == "publish").count(),
        1,
        "with a marker, at most the one operation in flight may finish"
    );
    assert_eq!(fixture.stream.messages().len(), 4);
    assert_eq!(
        fixture
            .computer
            .texts("SELECT state FROM replica_outbox ORDER BY id"),
        ["published", "sending"]
    );
    let frozen = fixture
        .computer
        .texts("SELECT sender FROM replica_outbox WHERE state = 'sending' AND frozen IS NOT NULL");
    assert_eq!(
        frozen.len(),
        1,
        "the interrupted send retains its frozen body and sender"
    );

    *fixture.status.reply.lock().unwrap() = INSTALLED;
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(2));
    let calls = fixture.calls.take();
    assert_eq!(calls.iter().filter(|call| *call == "publish").count(), 1);
    assert_eq!(fixture.stream.messages().len(), 5);
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(1));
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(0));
    assert_eq!(fixture.stream.messages().len(), 5);
    assert!(fixture.outbox().is_empty());
}

#[tokio::test]
async fn marker_during_seal_stops_before_the_first_publish() {
    let fixture = Fixture::new(INSTALLED, true).await;
    fixture.status_at("seal 1", JOIN_PENDING, true);

    let calls = fixture.hold_trace().await;
    assert!(!calls.iter().any(|call| call == "publish"));
    assert_eq!(
        fixture.computer.texts("SELECT state FROM replica_outbox"),
        ["sending"]
    );
    assert_eq!(fixture.stream.messages().len(), 3);
}

#[tokio::test]
async fn auth_failure_forces_a_status_read_and_hold_even_without_a_marker() {
    let fixture = Fixture::with_receiver_key(INSTALLED, true, [0xab; 32]).await;
    fixture.status_at("open 2", JOIN_PENDING, false);

    let calls = fixture.hold_trace().await;
    assert_eq!(
        without_status(&calls),
        ["starts_consumer 1", "fetch 1", "open 2"]
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 1);
    assert!(fixture.acked().is_empty());
    fixture.assert_no_rejects();
}

#[tokio::test]
async fn auth_failures_in_an_installed_batch_add_one_status_read() {
    let fixture = Fixture::with_receiver_key(INSTALLED, true, [0xab; 32]).await;
    assert_eq!(fixture.round(Some(STREAM_ID)).await, Some(3));
    let calls = fixture.calls.take();
    assert_eq!(calls.iter().filter(|call| *call == "status").count(), 4);
    assert_eq!(
        fixture
            .computer
            .value::<i64>("SELECT COUNT(*) FROM replica_rejects"),
        2
    );
    assert_eq!(fixture.computer.replica.position().unwrap(), 3);
    assert_eq!(fixture.acked(), [2, 3]);
}

#[tokio::test]
async fn unrelated_marker_costs_one_extra_read_without_restarting_catch_up() {
    let baseline = Fixture::new(INSTALLED, false).await;
    let revised = Fixture::new(INSTALLED, false).await;
    revised.status_at("ack 1", INSTALLED, true);

    assert_eq!(baseline.round(Some(STREAM_ID)).await, Some(2));
    assert_eq!(revised.round(Some(STREAM_ID)).await, Some(2));
    let base_calls = baseline.calls.take();
    let revised_calls = revised.calls.take();
    assert_eq!(without_status(&revised_calls), without_status(&base_calls));
    let reads = |calls: &[String]| calls.iter().filter(|call| *call == "status").count();
    assert_eq!(reads(&revised_calls), reads(&base_calls) + 1);
}

#[tokio::test]
async fn revision_during_a_status_read_is_not_cleared_by_the_old_reply() {
    let fixture = Fixture::new(INSTALLED, false).await;
    fixture.status_at("status", JOIN_PENDING, true);
    assert_eq!(fixture.hold_trace().await, ["status", "status"]);
}

#[tokio::test]
async fn an_authentication_reject_is_not_replayed_when_the_correct_key_arrives() {
    let hub = InMemoryHub::new();
    let mut sender = Computer::new(&hub, 1);
    sender.replica = Replica::new(
        sender.db.clone(),
        hub.clone(),
        TestSealer::new([0xab; 32], 1),
        box_of(1),
    );
    memory(
        &sender,
        "pj-a",
        "An honest record encrypted with another fleet's epoch 1 key.",
    );
    sender.sync().await;

    let mut receiver = Computer::new(&hub, 2);
    receiver.sync().await;
    assert_eq!(receiver.replica.position().unwrap(), 1);
    assert!(receiver.live().is_empty());
    assert_eq!(
        receiver.texts("SELECT json_array(stream_seq, global_id, reason) FROM replica_rejects"),
        [serde_json::json!([
            1,
            sender.value::<String>("SELECT global_id FROM memories"),
            "not opened: fleet_epoch_open_failed under epoch 1, which this computer's vault holds"
        ])
        .to_string()]
    );

    let calls = Calls::default();
    receiver.replica = Replica::new(
        receiver.db.clone(),
        Arc::new(TraceHub(hub.clone(), calls.clone(), true)),
        Arc::new(TraceVault::new(
            TestSealer::new([0xab; 32], 1),
            calls.clone(),
        )),
        box_of(2),
    );
    assert_eq!(receiver.replica.run_round().await, Ok(0));
    assert_eq!(receiver.replica.position().unwrap(), 1);
    assert!(receiver.live().is_empty());
    assert_eq!(
        calls.take(),
        [
            "info",
            "get 1",
            "starts_consumer 1",
            "info",
            "get 1",
            "fetch 1"
        ]
    );
}

#[tokio::test]
async fn rejects_keep_global_ids_only_when_an_envelope_decodes() {
    let hub = InMemoryHub::new();
    let subject = super::wire::subject("memory", Some("project"), "pj-a").unwrap();
    hub.inject(
        &subject,
        Some("malformed-fixture"),
        b"not an envelope".to_vec(),
    );
    let global_id = "fixture-global-id";
    let item = TestSealer::new(KEY, 1)
        .seal_batch(&[SealInput {
            aad: super::wire::aad(global_id, 1, &subject),
            plaintext: zeroize::Zeroizing::new(b"not a message body".to_vec()),
        }])
        .await
        .unwrap()
        .pop()
        .unwrap();
    let envelope = super::wire::Envelope {
        global_id: global_id.into(),
        revision: 1,
        epoch: item.epoch,
        nonce: item.nonce,
        ciphertext: item.ciphertext,
    };
    hub.inject(&subject, Some("invalid-body-fixture"), envelope.to_bytes());

    let receiver = Computer::new(&hub, 2);
    assert_eq!(receiver.replica.follow().await, Ok(2));
    assert_eq!(receiver.replica.position().unwrap(), 2);
    assert_eq!(
        receiver.texts("SELECT json_array(stream_seq, global_id, reason) FROM replica_rejects ORDER BY stream_seq"),
        [r#"[1,null,"not a sealed envelope"]"#, r#"[2,"fixture-global-id","not a message body"]"#]
    );
}
