use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use super::super::DAY;
use super::*;
use crate::replica::{
    epochs::UnknownEpochs,
    hub::{Hub, InMemoryHub},
    removal,
    seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer},
    test_support::{box_of, Computer, TestSealer, Vault, KEY},
    wire::{self, Body, Envelope, Writer},
};

const REFUSAL: (&str, &str) = ("fleet_epoch_unavailable", "transient");

struct ArrivingKey {
    vault: Arc<Vault>,
    next_open: AtomicBool,
}

#[async_trait::async_trait]
impl Sealer for ArrivingKey {
    async fn seal_batch(&self, _: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        panic!("a drain must not send a message")
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        let opened = self.vault.open_batch(items).await?;
        // The outstanding batch was answered with the old keys. Later
        // rereads see the key that arrived while its rows were arriving.
        if self.next_open.swap(false, Ordering::SeqCst) {
            self.vault.receive(3);
        }
        Ok(opened)
    }
}

fn writer(box_id: u8, actor: &str) -> Writer {
    Writer {
        box_id: box_of(box_id),
        store_id: "fixture".into(),
        actor: actor.into(),
        dreamer_epoch: None,
    }
}

async fn send(hub: &InMemoryHub, epoch: u64, id: &str, revision: i64, data: Vec<u8>) {
    let subject = wire::subject("memory", Some("project"), "pj-a").unwrap();
    let sealed = TestSealer::new(KEY, epoch)
        .seal_batch(&[SealInput {
            aad: wire::aad(id, revision, &subject),
            plaintext: zeroize::Zeroizing::new(data),
        }])
        .await
        .unwrap()
        .remove(0);
    let envelope = Envelope {
        global_id: id.into(),
        revision,
        epoch,
        nonce: sealed.nonce,
        ciphertext: sealed.ciphertext,
    };
    hub.inject(
        &subject,
        Some(&wire::message_id(id, revision, "fixture")),
        envelope.to_bytes(),
    );
}

async fn body(hub: &InMemoryHub, epoch: u64, id: &str, revision: i64, content: &str) {
    let body = Body {
        kind: "memory".into(),
        global_id: id.into(),
        revision,
        base_revision: revision - 1,
        change: if revision == 1 { "create" } else { "update" }.into(),
        writer: writer(2, "agent"),
        snapshot: serde_json::json!({
            "owner_id":"pj-a", "level":"project", "category":"swe:architecture",
            "origin_category":"ARCHITECTURE", "content":content, "normalized_hash":content,
            "first_seen_at":1, "last_seen_at":1, "created_at":1, "updated_at":1, "status":"active"
        })
        .as_object()
        .cloned(),
        status_before_archive: None,
        person_edited: None,
    };
    send(hub, epoch, id, revision, body.to_bytes()).await;
}

#[tokio::test(start_paused = true)]
async fn expired_key_holds_leave_gaps_but_never_cut_off_readable_messages() {
    let hub = InMemoryHub::new();
    body(&hub, 1, "fixture.m1", 1, "Old revision").await;
    body(&hub, 3, "fixture.m2", 1, "Can arrive late").await;
    body(&hub, 1, "fixture.m1", 2, "New revision past the first hold").await;
    body(&hub, 4, "fixture.m3", 1, "No key ever arrives").await;
    body(&hub, 1, "fixture.m4", 1, "Removed past both holds").await;

    let mut witness = Computer::new(&hub, 4);
    witness.with_vault(
        &hub,
        4,
        Vault::new(&[1, 3, 4], REFUSAL),
        Arc::new(UnknownEpochs),
    );
    witness.follow_all().await;
    let id = witness.value("SELECT id FROM memories WHERE global_id = 'fixture.m4'");
    let digest = witness
        .db
        .with_connection(|conn| removal::content_digest(conn, "memory", id))
        .unwrap()
        .unwrap();
    let removal = serde_json::json!({
        "kind": removal::KIND,
        "row_kind": "memory",
        "global_id": "fixture.m4",
        "revision": 1,
        "base_revision": 0,
        "change": "delete",
        "writer": writer(2, "project_removal"),
        "digest": digest,
        "removal_id": "88888888888888888888888888888888",
        "shared_with": [box_of(2), box_of(3)],
    });
    send(
        &hub,
        1,
        "fixture.m4",
        1,
        serde_json::to_vec(&removal).unwrap(),
    )
    .await;
    let info = hub.info().await.unwrap();
    let tail = info.last_seq;
    assert_eq!(tail, 6);
    let mut late = Computer::new(&hub, 2);
    let mut absent = Computer::new(&hub, 3);
    let arriving = Arc::new(ArrivingKey {
        vault: Vault::new(&[1], REFUSAL),
        next_open: AtomicBool::new(false),
    });
    late.with_vault(&hub, 2, arriving.clone(), Arc::new(UnknownEpochs));
    absent.with_vault(&hub, 3, Vault::new(&[1], REFUSAL), Arc::new(UnknownEpochs));
    let mut legacy = Legacy::new(
        FirstRun { local: 1, hub: 1 },
        Management::new(crate::transport::SharedConsumer::to(
            "unused-test-bus".into(),
        )),
    );
    legacy.seen = Some(Seen {
        at: DAY,
        hub: "home".into(),
        created: Some(info.created.clone()),
    });
    legacy.tail = Some(Tail::Present(info));
    let observed = Instant::now();
    let wall_time = || DAY + observed.elapsed().as_millis() as i64;
    let admission = Admission::ungated();
    tokio::time::advance(Duration::from_secs(13 * 24 * 3600)).await;
    assert_eq!(legacy.cutoff_at(wall_time()), None);
    for node in [&late, &absent] {
        assert!(node
            .replica
            .drain_round(&admission, legacy.cutoff_at(wall_time()))
            .await
            .is_err());
        assert_eq!(node.replica.position().unwrap(), 1);
        assert_eq!(node.live(), ["Old revision"]);
    }

    tokio::time::advance(Duration::from_secs(24 * 3600)).await;
    assert_eq!(legacy.cutoff_at(wall_time()), Some(tail));
    arriving.next_open.store(true, Ordering::SeqCst);
    for node in [&late, &absent] {
        assert_eq!(
            ready(&node.db, legacy.tail.as_ref().unwrap(), true).unwrap(),
            None
        );
        node.replica
            .drain_round(&admission, legacy.cutoff_at(wall_time()))
            .await
            .unwrap();
        assert_eq!(node.replica.position().unwrap(), tail);
        assert_eq!(
            ready(&node.db, legacy.tail.as_ref().unwrap(), true).unwrap(),
            Some(OldStream {
                last_seq: tail,
                gap: true
            })
        );
    }
    assert_eq!(
        late.live(),
        ["Can arrive late", "New revision past the first hold"]
    );
    assert_eq!(absent.live(), ["New revision past the first hold"]);
    let missing = &format!(
        "SELECT CAST(stream_seq AS TEXT) FROM replica_rejects WHERE {UNREAD} ORDER BY stream_seq"
    );
    assert_eq!(late.texts(missing), ["4"]);
    assert_eq!(absent.texts(missing), ["2", "4"]);
}
