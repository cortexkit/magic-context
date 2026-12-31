use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use super::*;
use crate::replica::{
    change_over::{ScriptedCall, ScriptedManagement},
    hub::{Ack, Hub, HubMessage, InMemoryHub},
    hub_gate::{HubGate, HubStatus, MoveStatus},
    nats::{Fault, Following},
    test_support::{memory, Computer},
};

const HOME: &str = "fixture-home";
type Reply = Result<Option<RolloutInfo>, Fault>;

struct Streams<'a> {
    replies: Mutex<VecDeque<(&'static str, Reply)>>,
    moved: Option<&'a HubGate>,
}

impl Streams<'_> {
    fn new(replies: impl IntoIterator<Item = (&'static str, Reply)>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            moved: None,
        }
    }

    fn remaining(&self) -> usize {
        self.replies.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl HubStream for Streams<'_> {
    async fn publish(&self, _: &str, _: &str, _: Vec<u8>) -> Result<Ack, Fault> {
        panic!("a rollout probe must not send")
    }

    async fn info(&self) -> Result<StreamInfo, Fault> {
        panic!("a rollout probe uses a typed answer")
    }

    async fn get(&self, _: u64) -> Result<Option<HubMessage>, Fault> {
        panic!("this probe asks about streams, not messages")
    }

    async fn follow(&self, _: u64) -> Result<Following, Fault> {
        panic!("this probe does not open a reader")
    }

    async fn rollout_info(&self, name: &str) -> Reply {
        let next = self.replies.lock().unwrap().pop_front();
        let (expected, reply) = next.expect("unexpected stream probe");
        assert_eq!(name, expected);
        if name == STREAM {
            if let Some(gate) = self.moved {
                gate.registry_changed();
            }
        }
        reply
    }
}

fn found(info: StreamInfo, messages: u64, sealed: bool) -> Reply {
    Ok(Some(RolloutInfo {
        info,
        messages,
        sealed,
    }))
}

fn mailbox() -> (&'static str, Reply) {
    (
        HUB_MEMORY_BOX_STREAM,
        found(
            StreamInfo {
                created: "mailbox".into(),
                last_seq: 0,
                space: Default::default(),
            },
            0,
            false,
        ),
    )
}

fn waiting(node: &Computer) -> OldStream {
    assert_eq!(
        node.db
            .with_connection(|conn| db_change::stage(conn))
            .unwrap(),
        db_change::Stage::Legacy
    );
    assert!(!node.db.path.with_file_name("format-floor.json").exists());
    OldStream {
        last_seq: node.replica.position().unwrap(),
        gap: true,
    }
}

fn observed(manager: Management, at: i64, tail: Tail) -> Legacy {
    let created = match &tail {
        Tail::Present(info) => Some(info.created.clone()),
        Tail::Removed => None,
    };
    let mut legacy = Legacy::fixture(0, manager);
    legacy.loaded = true;
    legacy.seen = Some(Seen {
        at,
        hub: HOME.into(),
        created,
    });
    legacy.tail = Some(tail);
    legacy
}

async fn at_tail_with_unread() -> (Arc<InMemoryHub>, Computer, StreamInfo) {
    let hub = InMemoryHub::new();
    let source = Computer::new(&hub, 1);
    let node = Computer::new(&hub, 2);
    memory(&source, "pj-a", "The settled tail witness.");
    source.sync().await;
    node.sync().await;
    let tail = hub.info().await.unwrap();
    node.db.with_connection(|conn| conn.execute(
        "INSERT INTO replica_rejects(stream_seq,subject,reason,recorded_at) VALUES (1,'memory','unread by ck-mc old: unknown body',1)", [],
    )).unwrap();
    (hub, node, tail)
}

#[tokio::test(start_paused = true)]
async fn a_recent_unread_tail_cannot_start_the_final_sweep_or_conversion() {
    let (_hub, node, info) = at_tail_with_unread().await;
    let script = ScriptedManagement::new([], []);
    let mut legacy = observed(
        script.manager(),
        crate::memory_writes::now_ms() - GRACE + 60_000,
        Tail::Present(info),
    );
    let wire = Streams::new([]);
    assert!(
        !legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::ungated(),
                &Health::default(),
                &Notify::new()
            )
            .await
    );
    assert!(
        legacy.final_reread.is_none(),
        "grace has not expired, even at the sealed tail"
    );
    waiting(&node);
    script.assert_consumed();
}

#[tokio::test(start_paused = true)]
async fn a_gap_must_start_then_exhaust_a_fresh_reread_sweep() {
    use std::sync::atomic::Ordering;

    let (_hub, node, info) = at_tail_with_unread().await;
    node.replica.reread_to.store(i64::MAX, Ordering::SeqCst);
    let script = ScriptedManagement::new([], []);
    let mut legacy = observed(
        script.manager(),
        crate::memory_writes::now_ms() - GRACE,
        Tail::Present(info),
    );
    let wire = Streams::new([]);
    let admission = Admission::ungated();
    let health = Health::default();
    let key = Notify::new();
    assert!(
        !legacy
            .begin_if_ready(&node.replica, &wire, Some(HOME), &admission, &health, &key)
            .await
    );
    assert!(
        !node.replica.rereads_exhausted(),
        "an older sweep is not enough"
    );
    assert!(legacy.final_reread.is_some());
    assert!(
        !legacy
            .begin_if_ready(&node.replica, &wire, Some(HOME), &admission, &health, &key)
            .await
    );
    waiting(&node);
    script.assert_consumed();
}

struct Installation(Mutex<VecDeque<bool>>);

#[async_trait::async_trait]
impl MoveStatus for Installation {
    async fn read(&self) -> Option<HubStatus> {
        let installed = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected admission check");
        Some(HubStatus {
            state: if installed { "installed" } else { "moving" }.into(),
            installed_hub_id: Some(HOME.into()),
        })
    }
}

#[tokio::test(start_paused = true)]
async fn capability_and_admission_are_rechecked_before_probing_the_tail_again() {
    let node = Computer::new(&InMemoryHub::new(), 2);
    let age = crate::memory_writes::now_ms();
    let health = Health::default();
    let key = Notify::new();
    let wire = Streams::new([]);
    let unavailable = ScriptedManagement::new([Some(false)], []);
    let mut legacy = observed(unavailable.manager(), age, Tail::Removed);
    assert!(
        !legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::ungated(),
                &health,
                &key
            )
            .await
    );
    unavailable.assert_consumed();
    waiting(&node);

    let capable = ScriptedManagement::new([Some(true)], []);
    let mut legacy = observed(capable.manager(), age, Tail::Removed);
    let gate = HubGate::new(Arc::new(Installation(Mutex::new(VecDeque::from([false])))));
    assert!(
        !legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::new(&gate, Some(HOME)),
                &health,
                &key
            )
            .await
    );
    capable.assert_consumed();
    waiting(&node);
}

#[tokio::test(start_paused = true)]
async fn identical_deleted_positions_cannot_reuse_an_old_hubs_observation() {
    let node = Computer::new(&InMemoryHub::new(), 2);
    let now = crate::memory_writes::now_ms();
    let script = ScriptedManagement::new([Some(true)], []);
    let mut legacy = observed(script.manager(), now, Tail::Removed);
    let wire = Streams::new([mailbox(), (STREAM, Ok(None))]);
    assert!(
        !legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some("a different hub"),
                &Admission::ungated(),
                &Health::default(),
                &Notify::new()
            )
            .await
    );
    assert_eq!(legacy.seen.as_ref().unwrap().hub, "a different hub");
    assert_eq!(
        waiting(&node),
        OldStream {
            last_seq: 0,
            gap: true
        }
    );
    assert_eq!(wire.remaining(), 0);
    script.assert_consumed();
}

#[tokio::test(start_paused = true)]
async fn without_the_old_stream_only_edits_of_the_last_ninety_days_take_a_stamp() {
    let node = Computer::new(&InMemoryHub::new(), 2);
    let before = crate::memory_writes::now_ms();
    let script = ScriptedManagement::new([Some(true)], []);
    let mut legacy = observed(script.manager(), before, Tail::Removed);
    let wire = Streams::new([mailbox(), (STREAM, Ok(None))]);
    assert!(
        legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::ungated(),
                &Health::default(),
                &Notify::new()
            )
            .await
    );
    let stamped_from: i64 = node.db.with_connection(|conn| {
        conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM context_store_meta
              WHERE key = 'shared_memories_stamped_from'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    });
    let ninety_days = 90 * 24 * 60 * 60 * 1000;
    let after = crate::memory_writes::now_ms();
    assert!((before - ninety_days..=after - ninety_days).contains(&stamped_from));
    script.assert_consumed();
}

#[tokio::test(start_paused = true)]
async fn a_move_during_the_final_probe_is_checked_before_writing_the_floor() {
    let node = Computer::new(&InMemoryHub::new(), 2);
    let script = ScriptedManagement::new([Some(true)], []);
    let mut legacy = observed(
        script.manager(),
        crate::memory_writes::now_ms(),
        Tail::Removed,
    );
    let gate = HubGate::new(Arc::new(Installation(Mutex::new(VecDeque::from([
        true, false,
    ])))));
    let mut wire = Streams::new([mailbox(), (STREAM, Ok(None))]);
    wire.moved = Some(&gate);
    assert!(
        !legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::new(&gate, Some(HOME)),
                &Health::default(),
                &Notify::new()
            )
            .await
    );
    waiting(&node);
    assert_eq!(
        wire.remaining(),
        0,
        "the move arrives at the last probe, not before"
    );
    script.assert_consumed();
}

#[tokio::test(start_paused = true)]
async fn a_key_notification_at_the_last_probe_reopens_the_final_sweep() {
    use std::sync::atomic::Ordering;

    let (_hub, node, info) = at_tail_with_unread().await;
    let script = ScriptedManagement::new([Some(true), Some(true)], []);
    let mut legacy = observed(
        script.manager(),
        crate::memory_writes::now_ms() - GRACE,
        Tail::Present(info.clone()),
    );
    let health = Health::default();
    let admission = Admission::ungated();
    let key = Notify::new();
    let wire = Streams::new([
        mailbox(),
        (STREAM, found(info.clone(), 1, true)),
        mailbox(),
        (STREAM, found(info, 1, true)),
    ]);
    assert!(
        !legacy
            .begin_if_ready(&node.replica, &wire, Some(HOME), &admission, &health, &key)
            .await
    );
    node.replica.reread_to.store(i64::MAX, Ordering::SeqCst);
    key.notify_one();
    assert!(
        !legacy
            .begin_if_ready(&node.replica, &wire, Some(HOME), &admission, &health, &key)
            .await
    );
    assert!(!node.replica.rereads_exhausted());
    waiting(&node);
    node.replica.reread_to.store(i64::MAX, Ordering::SeqCst);
    assert!(
        legacy
            .begin_if_ready(&node.replica, &wire, Some(HOME), &admission, &health, &key)
            .await
    );
    assert_eq!(
        node.db
            .with_connection(|conn| db_change::stage(conn))
            .unwrap(),
        db_change::Stage::Converting
    );
    script.assert_consumed();
}

#[tokio::test(start_paused = true)]
async fn only_a_fresh_store_with_an_empty_old_stream_can_seal_without_grace() {
    let now = crate::memory_writes::now_ms();
    let health = Health::default();
    let node = Computer::new(&InMemoryHub::new(), 2);
    for (fresh, messages, should_seal) in [(true, 0, true), (true, 1, false), (false, 0, false)] {
        let mut caps = vec![Some(true), Some(true)];
        let mut replies = vec![(HUB_MEMORY_BOX_STREAM, Ok(None))];
        let old = || {
            (
                STREAM,
                found(
                    StreamInfo {
                        created: "old".into(),
                        last_seq: messages,
                        space: Default::default(),
                    },
                    messages,
                    false,
                ),
            )
        };
        if fresh {
            replies.push(old());
        }
        if fresh && messages > 0 {
            caps.push(Some(true));
            replies.push(old());
        }
        let mut calls = vec![ScriptedCall::ReadOld];
        calls.extend(should_seal.then_some(ScriptedCall::Seal(now)));
        let script = ScriptedManagement::new(caps, calls);
        let wire = Streams::new(replies);
        let mut legacy = Legacy::new(
            FirstRun {
                local: if fresh { 0 } else { now },
                hub: now,
            },
            script.manager(),
        );
        legacy
            .poll(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::ungated(),
                &health,
            )
            .await;
        assert_eq!(wire.remaining(), 0);
        script.assert_consumed();
    }
}

#[tokio::test(start_paused = true)]
async fn messages_that_appear_behind_the_known_end_stop_the_conversion() {
    for grew in [true, false] {
        let hub = InMemoryHub::new();
        let source = Computer::new(&hub, 1);
        let node = Computer::new(&hub, 2);
        memory(&source, "pj-a", "The last message before the seal.");
        source.sync().await;
        node.sync().await;
        let end = hub.info().await.unwrap();
        if grew {
            // A restored hub can open the old stream again under the same name
            // and creation time. The probe below still reports the known end.
            memory(&source, "pj-a", "Written after the hub was restored.");
            source.sync().await;
            assert!(hub.info().await.unwrap().last_seq > end.last_seq);
        }
        let script = ScriptedManagement::new([Some(true)], []);
        let mut legacy = observed(
            script.manager(),
            crate::memory_writes::now_ms(),
            Tail::Present(end.clone()),
        );
        let wire = Streams::new([mailbox(), (STREAM, found(end, 1, true))]);
        let begun = legacy
            .begin_if_ready(
                &node.replica,
                &wire,
                Some(HOME),
                &Admission::ungated(),
                &Health::default(),
                &Notify::new(),
            )
            .await;
        assert_eq!(begun, !grew);
        if grew {
            waiting(&node);
        }
        script.assert_consumed();
    }
}
