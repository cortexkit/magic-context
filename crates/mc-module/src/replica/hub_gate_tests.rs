use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::hub::{Ack, Hub, HubError, HubMessage, InMemoryHub, StreamInfo};
use super::hub_gate::{HubGate, HubStatus, MoveStatus};
use super::seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer};
use super::test_support::{box_of, memory, Computer, TestSealer, KEY};
use super::Replica;

const STREAM_ID: &str = "new fleet hub id";
const OTHER_ID: &str = "old fleet hub id";

#[derive(Clone, Copy)]
pub(super) enum Reply {
    Status(&'static str, Option<&'static str>),
    Unreadable,
    Refusal,
    Timeout,
    Failed,
}

#[derive(Clone, Default)]
struct Calls(Arc<Mutex<Vec<String>>>);

impl Calls {
    fn add(&self, call: impl Into<String>) {
        self.0.lock().unwrap().push(call.into());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct Status {
    reply: Mutex<Reply>,
    calls: Calls,
}

#[async_trait]
impl MoveStatus for Status {
    async fn read(&self) -> Option<HubStatus> {
        self.calls.add("status");
        match *self.reply.lock().unwrap() {
            Reply::Status(state, id) => Some(HubStatus {
                state: state.into(),
                installed_hub_id: id.map(str::to_owned),
            }),
            Reply::Unreadable | Reply::Refusal | Reply::Timeout | Reply::Failed => None,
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

struct TraceVault(Arc<TestSealer>, Calls);

#[async_trait]
impl Sealer for TraceVault {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        self.1.add(format!("seal {}", items.len()));
        self.0.seal_batch(items).await
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        self.1.add(format!("open {}", items.len()));
        self.0.open_batch(items).await
    }
}

struct Fixture {
    computer: Computer,
    stream: Arc<InMemoryHub>,
    gate: HubGate,
    status: Arc<Status>,
    calls: Calls,
}

impl Fixture {
    async fn new(reply: Reply, same_stream: bool) -> Self {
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
        memory(&computer, "pj-a", "Waiting in the outbox.");

        let calls = Calls::default();
        let status = Arc::new(Status {
            reply: Mutex::new(reply),
            calls: calls.clone(),
        });
        let gate = HubGate::new(status.clone());
        computer.replica = Replica::new(
            computer.db.clone(),
            Arc::new(TraceHub(stream.clone(), calls.clone(), !same_stream)),
            Arc::new(TraceVault(TestSealer::new(KEY, 1), calls.clone())),
            box_of(1),
        );
        if same_stream {
            computer
                .replica
                .caught_up
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Self {
            computer,
            stream,
            gate,
            status,
            calls,
        }
    }

    async fn round(&self, stream_id: Option<&str>) -> Option<usize> {
        self.computer
            .replica
            .round(&self.gate, stream_id)
            .await
            .unwrap()
    }

    fn outbox(&self) -> Vec<String> {
        self.computer.texts("SELECT json_array(id, kind, local_id, global_id, revision, created_at, state, sender, frozen) FROM replica_outbox ORDER BY id")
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
hold_case!(unreadable_status_holds, Reply::Unreadable, Some(STREAM_ID));
hold_case!(refused_status_holds, Reply::Refusal, Some(STREAM_ID));
hold_case!(status_timeout_holds, Reply::Timeout, Some(STREAM_ID));
hold_case!(failed_status_call_holds, Reply::Failed, Some(STREAM_ID));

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
async fn installed_steady_round_adds_only_one_status_read() {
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
    assert_eq!(&admitted[1..], baseline);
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
        Arc::new(TraceVault(TestSealer::new([0xab; 32], 1), calls.clone())),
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
