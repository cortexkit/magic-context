//! Messages a newer build sent, read by an earlier build and again after
//! its update.

use std::sync::Arc;

use async_trait::async_trait;
use zeroize::Zeroizing;

use super::apply::unread;
use super::hub::{Ack, Hub, HubError, HubMessage, InMemoryHub, StreamInfo};
use super::seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer};
use super::test_support::{box_of, memory, Computer, Epochs, TestSealer, KEY};
use super::Replica;

/// The vault as an earlier build meets it: in a message that holds `only`,
/// what this build knows as `known` reads as `unknown`, something no build
/// so far knows.
pub(super) struct EarlierBuild {
    pub(super) only: &'static str,
    pub(super) known: &'static str,
    pub(super) unknown: &'static str,
}

impl EarlierBuild {
    /// It doesn't know the level of the memory that holds `text`.
    pub(super) fn without_the_level_of(text: &'static str) -> Self {
        Self {
            only: text,
            known: r#""level":"project""#,
            unknown: r#""level":"team""#,
        }
    }

    /// `computer` runs this earlier build from now on.
    pub(super) fn runs(computer: &mut Computer, hub: &Arc<InMemoryHub>, n: u8, build: Self) {
        computer.with_vault(hub, n, Arc::new(build), Arc::new(Epochs::default()));
    }
}

#[async_trait]
impl Sealer for EarlierBuild {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        TestSealer::new(KEY, 1).seal_batch(items).await
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        let opened = TestSealer::new(KEY, 1).open_batch(items).await?;
        Ok(opened
            .into_iter()
            .map(|item| match item {
                Opened::Plaintext(bytes) => {
                    let text = String::from_utf8(bytes.to_vec()).unwrap();
                    let text = if text.contains(self.only) {
                        assert!(text.contains(self.known), "nothing to be unknown");
                        text.replace(self.known, self.unknown)
                    } else {
                        text
                    };
                    Opened::Plaintext(Zeroizing::new(text.into_bytes()))
                }
                refused => refused,
            })
            .collect())
    }
}

/// `computer`'s store as an earlier build left it: its records name that
/// build.
fn left_by_an_earlier_build(computer: &Computer) {
    computer.execute(&format!(
        "UPDATE replica_rejects SET reason = replace(reason, '{}', 'ck-mc 0.0.1')",
        crate::version_line()
    ));
}

/// `computer` is updated to this build and starts again.
pub(super) fn update(computer: &mut Computer, hub: &Arc<InMemoryHub>, n: u8) {
    left_by_an_earlier_build(computer);
    computer.with_vault(hub, n, TestSealer::new(KEY, 1), Arc::new(Epochs::default()));
}

fn rejects(computer: &Computer) -> Vec<String> {
    computer.texts("SELECT stream_seq || ':' || reason FROM replica_rejects ORDER BY stream_seq")
}

#[tokio::test]
async fn a_memory_an_earlier_build_could_not_read_arrives_after_its_update() {
    let hub = InMemoryHub::new();
    let (a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    memory(&a, "pj-a", "Sent by a newer build.");
    memory(&a, "pj-a", "Known to every build.");
    a.sync().await;
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild::without_the_level_of("Sent by a newer build."),
    );
    b.sync().await;
    assert_eq!(b.live(), ["Known to every build."]);
    let left = rejects(&b);
    assert_eq!(left.len(), 1);
    assert!(left[0].starts_with(&format!(
        "1:{}",
        unread("the snapshot's level is not one of")
    )));

    // A restart of the same build reads nothing again.
    b.with_vault(
        &hub,
        2,
        TestSealer::new(KEY, 1),
        Arc::new(Epochs::default()),
    );
    b.sync().await;
    assert_eq!(rejects(&b), left);

    update(&mut b, &hub, 2);
    b.sync().await;
    assert_eq!(
        b.live(),
        ["Known to every build.", "Sent by a newer build."]
    );
    assert!(rejects(&b).is_empty());
    assert_eq!(b.replica.position().unwrap(), 2);
}

/// The builds before the mark recorded the bare reason.
#[tokio::test]
async fn a_memory_a_build_before_the_mark_could_not_read_arrives_after_its_update() {
    let hub = InMemoryHub::new();
    let (a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    memory(&a, "pj-a", "Sent by a newer build.");
    a.sync().await;
    let subject = super::wire::subject("memory", Some("project"), "pj-a").unwrap();
    hub.inject(
        &subject,
        Some("later-envelope"),
        br#"{"global_id":"store.m1","later":1}"#.to_vec(),
    );
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild::without_the_level_of("Sent by a newer build."),
    );
    b.sync().await;
    let unmark = format!(
        "UPDATE replica_rejects SET reason = replace(reason, '{}', '')",
        unread("")
    );
    b.execute(&unmark);
    let left = rejects(&b);
    assert_eq!(left.len(), 2);
    assert!(left[0].starts_with("1:the snapshot's level is not one of"));
    assert_eq!(left[1], "2:not a sealed envelope");

    update(&mut b, &hub, 2);
    b.sync().await;
    assert_eq!(b.live(), ["Sent by a newer build."]);
    // The one this build can't read either has its mark now, in place of the
    // bare record, so the next start doesn't read it again.
    assert_eq!(
        rejects(&b),
        [format!("2:{}", unread("not a sealed envelope"))]
    );
}

#[tokio::test]
async fn a_message_the_updated_build_cannot_read_either_waits_for_the_next_one() {
    let hub = InMemoryHub::new();
    let subject = super::wire::subject("memory", Some("project"), "pj-a").unwrap();
    hub.inject(
        &subject,
        Some("later-envelope"),
        br#"{"global_id":"store.m1","later":1}"#.to_vec(),
    );
    let mut b = Computer::new(&hub, 2);
    b.sync().await;
    let marked = format!("1:{}", unread("not a sealed envelope"));
    assert_eq!(rejects(&b), std::slice::from_ref(&marked));
    update(&mut b, &hub, 2);
    assert_eq!(b.replica.follow().await, Ok(1));
    assert_eq!(b.replica.follow().await, Ok(0));
    assert_eq!(rejects(&b), [marked]);
}

/// A and C change one memory at the same revision and C's lands later, so
/// C's decides it on every computer. B reads A's only after C's.
#[tokio::test]
async fn a_message_read_again_late_does_not_replace_a_later_one() {
    let hub = InMemoryHub::new();
    let (a, mut b, c) = (
        Computer::new(&hub, 1),
        Computer::new(&hub, 2),
        Computer::new(&hub, 3),
    );
    memory(&a, "pj-a", "Shared.");
    a.sync().await;
    c.sync().await;
    a.execute("UPDATE memories SET content = 'Changed by A.'");
    c.execute("UPDATE memories SET content = 'Changed by C.'");
    a.publish_all().await;
    c.publish_all().await;
    a.follow_all().await;
    assert_eq!(a.live(), ["Changed by C."]);
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild::without_the_level_of("Changed by A."),
    );
    b.sync().await;
    assert_eq!(rejects(&b).len(), 1);
    update(&mut b, &hub, 2);
    b.sync().await;
    assert_eq!(b.live(), ["Changed by C."]);
    assert!(rejects(&b).is_empty());
}

/// The stream, whose message 1 can't be fetched by its sequence.
struct FirstOutOfReach(Arc<InMemoryHub>);

#[async_trait]
impl Hub for FirstOutOfReach {
    async fn publish(&self, subject: &str, id: &str, payload: Vec<u8>) -> Result<Ack, HubError> {
        self.0.publish(subject, id, payload).await
    }
    async fn fetch(&self, after: u64, max: usize) -> Result<Vec<HubMessage>, HubError> {
        self.0.fetch(after, max).await
    }
    async fn info(&self) -> Result<StreamInfo, HubError> {
        self.0.info().await
    }
    async fn get(&self, seq: u64) -> Result<Option<HubMessage>, HubError> {
        if seq == 1 {
            return Err(HubError("no answer".into()));
        }
        self.0.get(seq).await
    }
    async fn ack(&self, seq: u64) -> Result<(), HubError> {
        self.0.ack(seq).await
    }
}

#[tokio::test]
async fn a_message_that_cannot_be_read_again_does_not_hold_the_stream() {
    let hub = InMemoryHub::new();
    let (a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    memory(&a, "pj-a", "Sent by a newer build.");
    memory(&a, "pj-a", "Known to every build.");
    a.sync().await;
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild::without_the_level_of("Sent by a newer build."),
    );
    b.sync().await;
    memory(&a, "pj-a", "Sent after the update.");
    a.sync().await;

    left_by_an_earlier_build(&b);
    let left = rejects(&b);
    b.replica = Replica::new(
        b.db.clone(),
        Arc::new(FirstOutOfReach(hub.clone())),
        TestSealer::new(KEY, 1),
        box_of(2),
    );
    b.sync().await;
    assert_eq!(
        b.live(),
        ["Known to every build.", "Sent after the update."]
    );
    assert_eq!(rejects(&b), left);

    // Once the hub no longer holds it, its record is an ordinary one that
    // goes with age.
    hub.forget(1);
    update(&mut b, &hub, 2);
    b.sync().await;
    assert_eq!(
        rejects(&b),
        ["1:the hub no longer holds this message, which an earlier build could not read"]
    );
}

#[tokio::test]
async fn records_of_unread_messages_go_with_the_stream_they_name() {
    let hub = InMemoryHub::new();
    let (a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    memory(&a, "pj-a", "Sent by a newer build.");
    a.sync().await;
    EarlierBuild::runs(
        &mut b,
        &hub,
        2,
        EarlierBuild::without_the_level_of("Sent by a newer build."),
    );
    b.sync().await;
    left_by_an_earlier_build(&b);
    let b = Computer::open(&InMemoryHub::new(), 2, b.copy());
    b.sync().await;
    assert!(rejects(&b).is_empty());
}
