//! A join applied while a sealed batch is being published: every record is
//! checked against the store right before its own publish.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::hub::{Ack, Hub, HubError, HubMessage, InMemoryHub, StreamInfo};
use super::join_status::JoinStatus;
use super::join_tests::{done, drain, owns, status_for, with_reader, JoinReader, HUB, NEW, OLD};
use super::seal::{OpenInput, Opened};
use super::test_support::{box_of, memory, Computer, TestSealer, KEY};
use super::wire;
use crate::context_db::ContextDb;
use crate::legacy_projects::joins;

/// A hub that applies the join, with no notice to the gate, while its
/// `after`th publish is being acknowledged.
struct JoinDuringPublish {
    inner: Arc<InMemoryHub>,
    db: Arc<ContextDb>,
    reader: Arc<JoinReader>,
    after: usize,
    published: AtomicUsize,
}

#[async_trait]
impl Hub for JoinDuringPublish {
    async fn publish(
        &self,
        subject: &str,
        message_id: &str,
        payload: Vec<u8>,
    ) -> Result<Ack, HubError> {
        let ack = self.inner.publish(subject, message_id, payload).await?;
        if self.published.fetch_add(1, Ordering::SeqCst) + 1 == self.after {
            joins::apply(&self.db, &done()).unwrap();
            *self.reader.0.lock().unwrap() = (Some(status_for(&done())), Some(vec![done()]));
        }
        Ok(ack)
    }
    async fn fetch(&self, after: u64, max: usize) -> Result<Vec<HubMessage>, HubError> {
        self.inner.fetch(after, max).await
    }
    async fn info(&self) -> Result<StreamInfo, HubError> {
        self.inner.info().await
    }
    async fn get(&self, seq: u64) -> Result<Option<HubMessage>, HubError> {
        self.inner.get(seq).await
    }
    async fn ack(&self, seq: u64) -> Result<(), HubError> {
        self.inner.ack(seq).await
    }
    async fn starts_consumer(&self, after: u64) -> bool {
        self.inner.starts_consumer(after).await
    }
}

/// Each message on the hub: its subject, its message id and the body it
/// carries, opened.
fn opened(hub: &InMemoryHub) -> Vec<(String, String, String)> {
    let sealer = TestSealer::new(KEY, 1);
    hub.messages()
        .into_iter()
        .map(|message| {
            let envelope: wire::Envelope = serde_json::from_slice(&message.payload).unwrap();
            let Opened::Plaintext(body) = sealer.open_one(&OpenInput {
                epoch: envelope.epoch,
                nonce: envelope.nonce,
                ciphertext: envelope.ciphertext,
                aad: wire::aad(&envelope.global_id, envelope.revision, &message.subject),
            }) else {
                panic!("a test message opens");
            };
            (
                message.subject,
                message.message_id.unwrap_or_default(),
                String::from_utf8(body.to_vec()).unwrap(),
            )
        })
        .collect()
}

/// `count` memories of the old project, sent in one batch by a hub that
/// applies the join after its `after`th publish.
async fn race(count: usize, after: usize) -> (Arc<InMemoryHub>, Computer, Arc<JoinReader>) {
    let inner = InMemoryHub::new();
    let a = Computer::new(&inner, 1);
    for index in 0..count {
        memory(&a, OLD, &format!("old claim number {index}"));
    }
    let reader = Arc::new(JoinReader(Mutex::new((
        Some(JoinStatus::Inactive),
        Some(vec![]),
    ))));
    let gate = with_reader(&a, reader.clone());
    let hub = Arc::new(JoinDuringPublish {
        inner: inner.clone(),
        db: a.db.clone(),
        reader: reader.clone(),
        after,
        published: AtomicUsize::new(0),
    });
    let replica = super::Replica::new(
        a.db.clone(),
        hub as Arc<dyn Hub>,
        TestSealer::new(KEY, 1),
        box_of(1),
    );
    replica.round(&gate, Some(HUB)).await.unwrap();
    (inner, a, reader)
}

fn under(messages: &[(String, String, String)], project: &str) -> Vec<String> {
    messages
        .iter()
        .filter(|(subject, _, _)| subject.contains(project))
        .map(|(_, _, body)| body.clone())
        .collect()
}

#[tokio::test]
async fn fleet_join_landing_during_a_publish_stops_the_next_old_record() {
    let (inner, a, reader) = race(2, 1).await;
    let messages = opened(&inner);
    assert_eq!(
        messages.len(),
        1,
        "only the publish already awaited may finish"
    );
    assert_eq!(under(&messages, OLD).len(), 1);
    assert_eq!((owns(&a, OLD), owns(&a, NEW)), (0, 2));

    drain(&a, &with_reader(&a, reader)).await;
    let messages = opened(&inner);
    let new = under(&messages, NEW);
    for index in 0..2 {
        let text = format!("old claim number {index}");
        assert_eq!(
            new.iter().filter(|body| body.contains(&text)).count(),
            1,
            "{text}: {new:#?}"
        );
    }
    assert_eq!(under(&messages, OLD).len(), 1);
}

#[tokio::test]
async fn fleet_join_landing_after_the_second_of_three_publishes_stops_the_third() {
    let (inner, a, reader) = race(3, 2).await;
    let messages = opened(&inner);
    assert_eq!(messages.len(), 2);
    assert_eq!(under(&messages, OLD).len(), 2);
    drain(&a, &with_reader(&a, reader)).await;
    let new = under(&opened(&inner), NEW);
    for index in 0..3 {
        let text = format!("old claim number {index}");
        assert_eq!(
            new.iter().filter(|body| body.contains(&text)).count(),
            1,
            "{text}: {new:#?}"
        );
    }
}

#[tokio::test]
async fn fleet_join_record_check_sends_an_unjoined_batch_as_before() {
    let source = Computer::new(&InMemoryHub::new(), 1);
    for index in 0..5 {
        memory(&source, OLD, &format!("unjoined record {index}"));
    }
    let mut sent = Vec::new();
    for recheck in [false, true] {
        super::publish::RECHECK_EACH_RECORD.with(|cell| cell.set(recheck));
        let hub = InMemoryHub::new();
        let copy = Computer::open(&hub, 1, source.copy());
        let reader = Arc::new(JoinReader(Mutex::new((
            Some(JoinStatus::Inactive),
            Some(vec![]),
        ))));
        drain(&copy, &with_reader(&copy, reader)).await;
        // Each copy draws its own store and sender ids when it first joins
        // the stream; everything else must agree byte for byte.
        let mut ids =
            copy.texts("SELECT DISTINCT sender FROM replica_outbox WHERE sender IS NOT NULL");
        ids.push(copy.store_id());
        let normalize = |text: &str| {
            ids.iter().fold(text.to_owned(), |text, id| {
                text.replace(id.as_str(), "<id>")
            })
        };
        sent.push(
            opened(&hub)
                .into_iter()
                .map(|(subject, id, body)| (normalize(&subject), normalize(&id), normalize(&body)))
                .collect::<Vec<_>>(),
        );
    }
    super::publish::RECHECK_EACH_RECORD.with(|cell| cell.set(true));
    assert_eq!(sent[0].len(), 5);
    assert_eq!(sent[0], sent[1]);
}

#[tokio::test]
#[ignore = "timed sends of 5,000 memories with and without the per-record check; run explicitly"]
async fn fleet_join_measure_record_check_cost() {
    let source = Computer::new(&InMemoryHub::new(), 1);
    source.execute(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 5000)
         INSERT INTO memories (level, owner_id, category, origin_category, content, normalized_hash,
             first_seen_at, created_at, updated_at, last_seen_at)
         SELECT 'project', '{OLD}', 'swe:naming', 'NAMING', 'Memory ' || i, 'synthetic-' || i, 1, 1, 1, 1 FROM n;"
    ));
    for recheck in [false, true, false, true] {
        super::publish::RECHECK_EACH_RECORD.with(|cell| cell.set(recheck));
        let hub = InMemoryHub::new();
        let copy = Computer::open(&hub, 1, source.copy());
        let gate = with_reader(
            &copy,
            Arc::new(JoinReader(Mutex::new((
                Some(JoinStatus::Inactive),
                Some(vec![]),
            )))),
        );
        let started = std::time::Instant::now();
        drain(&copy, &gate).await;
        println!(
            "record check {recheck}: {} messages in {:?}, {} per {}-record batch",
            hub.messages().len(),
            started.elapsed(),
            if recheck {
                "two store reads per record and one"
            } else {
                "one store read"
            },
            super::BATCH,
        );
    }
    super::publish::RECHECK_EACH_RECORD.with(|cell| cell.set(true));
}
