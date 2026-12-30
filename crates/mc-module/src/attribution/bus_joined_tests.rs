//! The attribution facts: their ids and bodies, recording one per child,
//! the `attribution.read` pages and who may read them, and the outbox that
//! puts each fact on the bus with its body.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::attribution::test_support::{child, put, put_in, rows, store, summary, MAX_BODY_BYTES};
use crate::attribution::*;
use crate::bus::tests::TestBus;
use crate::bus::{
    AttributionEvents, Bus, BusSession, EventPublisher, PayloadPublisher, SessionFactory,
    SocketProbe,
};
use cortexkit_bus_naming::AccountNames;
use cortexkit_bus_trait::{ContentDigest, Headers, PublishReceipt};
use sha2::{Digest, Sha256};
struct FactBus {
    last: tokio::sync::mpsc::UnboundedSender<(String, Headers, Vec<u8>)>,
    refuse: String,
}

#[async_trait::async_trait]
impl SessionFactory for Arc<FactBus> {
    async fn open(&self) -> Result<BusSession, String> {
        Ok(BusSession::fixed(
            AccountNames::derive("box_test").unwrap(),
            Box::new(self.clone()),
        )
        .with_payloads(Box::new(self.clone())))
    }

    async fn replace(&self, _: &mut BusSession, _: SocketProbe) -> Result<bool, String> {
        unreachable!("the fact bus never renews its fixed session")
    }
}

#[async_trait::async_trait]
impl EventPublisher for Arc<FactBus> {
    async fn publish(
        &self,
        _: &str,
        _: &str,
        _: ContentDigest,
        _: Headers,
    ) -> Result<PublishReceipt, String> {
        unreachable!("the fact bus publishes only events with bodies")
    }
}

#[async_trait::async_trait]
impl PayloadPublisher for Arc<FactBus> {
    async fn publish(&self, subject: &str, headers: &Headers, body: &[u8]) -> Result<bool, String> {
        self.last
            .send((subject.into(), headers.clone(), body.into()))
            .unwrap();
        if headers.get("Nats-Msg-Id") == Some(&self.refuse) {
            Err("nats_publish_unacknowledged".into())
        } else {
            Ok(false)
        }
    }
}

async fn handled_fact(
    bus: &Bus,
    attempts: &mut tokio::sync::mpsc::UnboundedReceiver<(String, Headers, Vec<u8>)>,
) -> (String, Headers, Vec<u8>) {
    tokio::time::timeout(Duration::from_secs(60), async {
        let payload = attempts
            .recv()
            .await
            .expect("the committed fact must reach the bus");
        // The publish and its sent stamp run under the session guard. The
        // fixture reports an attempt before returning its scripted answer.
        drop(bus.session().await.unwrap());
        payload
    })
    .await
    .expect("the committed fact must be attempted and its answer handled")
}

#[tokio::test]
async fn a_fact_goes_on_the_bus_with_its_body_right_after_its_commit() {
    let (_dir, db) = store();
    let db = Arc::new(db);
    let (last, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let bus = Arc::new(Bus::with_factory(Arc::new(Arc::new(FactBus {
        last,
        refuse: fact_id(&child("b")),
    }))));
    let events = Arc::new(AttributionEvents::over(bus.clone()));
    let wake = Arc::new(tokio::sync::Notify::new());
    db.wake_on_attribution_facts(Arc::clone(&wake));
    let publisher = tokio::spawn(crate::bus::run_attribution_events(
        events,
        Arc::clone(&db),
        wake,
    ));
    let purpose = summary();
    let attribution = Attribution {
        db: &db,
        purpose: &purpose,
        deletion_fence: None,
    };
    attribution.record(&child("a"));
    let (subject, headers, body) = handled_fact(&bus, &mut attempts).await;
    let first = rows(&db);
    let stored = &first[0].1;
    assert!(
        first[0].2.is_some(),
        "an acknowledged fact must be stamped sent"
    );
    assert_eq!(
        subject,
        "ck.box_test.event.magic-context.attribution_fact.v1"
    );
    assert_eq!(body, stored.as_bytes(), "the payload is the stored fact");
    assert_eq!(
        headers,
        std::collections::BTreeMap::from([
            ("Nats-Msg-Id".to_owned(), fact_id(&child("a"))),
            (
                "Ck-Content-Digest".to_owned(),
                format!("{:x}", Sha256::digest(stored.as_bytes()))
            ),
        ])
    );
    assert!(body.len() < MAX_BODY_BYTES);

    // The stream sees the next fact and withholds its acknowledgement.
    attribution.record(&child("b"));
    let (_, refused, _) = handled_fact(&bus, &mut attempts).await;
    assert_eq!(refused["Nats-Msg-Id"], fact_id(&child("b")));
    assert_eq!(rows(&db)[1].2, None, "unacknowledged, so still unsent");
    assert!(
        attempts.try_recv().is_err(),
        "one publish attempt per commit wake"
    );
    publisher.abort();
    assert!(publisher.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn an_unsent_fact_goes_out_on_a_later_round() {
    let (_dir, db) = store();
    put(&db, &child("a"), &summary(), 1);
    let test_bus = TestBus::new();
    let events = AttributionEvents::over(test_bus.bus());
    // The stream doesn't acknowledge the event: the fact stays unsent.
    test_bus.refuse_payloads.store(true, Ordering::Relaxed);
    events.publish(&db).await;
    assert_eq!(rows(&db)[0].2, None);
    // The bus is down: the fact waits, and the outage is logged once.
    test_bus.refuse_payloads.store(false, Ordering::Relaxed);
    test_bus.down.store(true, Ordering::Relaxed);
    events.publish(&db).await;
    events.publish(&db).await;
    assert_eq!(rows(&db)[0].2, None);
    assert!(test_bus.payloads.lock().unwrap().is_empty());
    // Up again, the dreamer's next minute tick sends it, once.
    test_bus.down.store(false, Ordering::Relaxed);
    events.publish(&db).await;
    assert!(rows(&db)[0].2.is_some());
    events.publish(&db).await;
    let sent = test_bus.payloads.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].2, rows(&db)[0].1.as_bytes());
    assert_eq!(
        test_bus.opened.load(Ordering::Relaxed),
        1,
        "unacknowledged publishes did not replace the session"
    );
}

#[tokio::test]
async fn an_attribution_backlog_yields_the_bus_between_batches() {
    use std::future::Future;
    let (_dir, db) = store();
    let db = Arc::new(db);
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for index in 0..120 {
            put_in(&tx, &child(&index.to_string()), &summary(), 1);
        }
        tx.commit().unwrap();
    });
    let test_bus = TestBus::new();
    let bus = test_bus.bus();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *test_bus.pause_payload.lock().unwrap() = Some((started.clone(), release.clone()));
    let events = AttributionEvents::over(bus.clone());
    let drain = tokio::spawn(async move { events.publish(&db).await });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();

    let acquire = bus.session();
    tokio::pin!(acquire);
    std::future::poll_fn(|cx| {
        assert!(acquire.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    release.notify_one();
    let guard = tokio::time::timeout(Duration::from_secs(2), acquire)
        .await
        .unwrap()
        .unwrap();
    let acknowledged = test_bus.payloads.lock().unwrap().len();
    drop(guard);
    drain.await.unwrap();
    assert_eq!(
        acknowledged, 50,
        "the queued bus user waited for one batch, not the backlog"
    );
    assert_eq!(test_bus.payloads.lock().unwrap().len(), 120);
}

#[tokio::test]
async fn a_round_sends_every_unsent_fact_a_batch_at_a_time() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        for index in 0..120 {
            put_in(&tx, &child(&index.to_string()), &summary(), 1);
        }
        tx.commit().unwrap();
    });
    let test_bus = TestBus::new();
    AttributionEvents::over(test_bus.bus()).publish(&db).await;
    assert!(rows(&db)
        .iter()
        .all(|(_, _, published)| published.is_some()));
    let sent = test_bus.payloads.lock().unwrap();
    assert_eq!(sent.len(), 120);
    // Oldest first, each once.
    let ids: Vec<&str> = sent
        .iter()
        .map(|(_, headers, _, _)| headers["Nats-Msg-Id"].as_str())
        .collect();
    let expected: Vec<String> = (0..120)
        .map(|index| fact_id(&child(&index.to_string())))
        .collect();
    assert_eq!(ids, expected);
}
