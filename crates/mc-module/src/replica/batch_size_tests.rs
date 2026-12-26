//! How much one vault call carries. The daemon between ck-mc and the vault
//! refuses a reply over 4 MiB, whatever the number of its items.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::hub::InMemoryHub;
use super::seal::{
    batch_len, OpenInput, Opened, SealError, SealInput, Sealed, Sealer, MAX_BATCH, MAX_BATCH_BYTES,
};
use super::test_support::{memory, Computer, Epochs, TestSealer, KEY};

const REPLY_LIMIT: usize = 4 * 1024 * 1024;

/// The vault behind the daemon: a call whose reply is over the daemon's
/// limit fails as a whole. It records each call's plaintext size.
struct BehindDaemon {
    vault: Arc<TestSealer>,
    calls: Mutex<Vec<usize>>,
}

impl BehindDaemon {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            vault: TestSealer::new(KEY, 1),
            calls: Mutex::default(),
        })
    }

    fn answer<T>(&self, plaintext: usize, reply: usize, answer: T) -> Result<T, SealError> {
        self.calls.lock().unwrap().push(plaintext);
        if reply > REPLY_LIMIT {
            return Err(SealError {
                code: "frame_too_large".into(),
                transient: true,
            });
        }
        Ok(answer)
    }

    fn largest_call(&self) -> usize {
        self.calls.lock().unwrap().iter().copied().max().unwrap()
    }
}

#[async_trait]
impl Sealer for BehindDaemon {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        let sealed = self.vault.seal_batch(items).await?;
        let plaintext = items.iter().map(|item| item.plaintext.len()).sum();
        let reply = sealed.iter().map(|item| item.ciphertext.len()).sum();
        self.answer(plaintext, reply, sealed)
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        let opened = self.vault.open_batch(items).await?;
        let plaintext: usize = opened
            .iter()
            .map(|item| match item {
                Opened::Plaintext(bytes) => bytes.len(),
                Opened::Refused { .. } => 0,
            })
            .sum();
        self.answer(plaintext, plaintext.div_ceil(3) * 4, opened)
    }
}

#[test]
fn a_batch_ends_at_its_count_or_its_size_and_always_holds_an_item() {
    assert_eq!(batch_len([]), 0);
    assert_eq!(batch_len([1; MAX_BATCH + 1]), MAX_BATCH);
    assert_eq!(batch_len([MAX_BATCH_BYTES + 1, 1]), 1);
    assert_eq!(batch_len([MAX_BATCH_BYTES - 1, 1, 1]), 2);
    assert_eq!(batch_len([1, MAX_BATCH_BYTES, 1]), 1);
}

#[tokio::test]
async fn many_long_memories_are_sent_and_read_within_the_reply_limit() {
    let hub = InMemoryHub::new();
    let (mut a, mut b) = (Computer::new(&hub, 1), Computer::new(&hub, 2));
    let (sending, reading) = (BehindDaemon::new(), BehindDaemon::new());
    a.with_vault(&hub, 1, sending.clone(), Arc::new(Epochs::default()));
    b.with_vault(&hub, 2, reading.clone(), Arc::new(Epochs::default()));
    a.replica.join().await.unwrap();
    for index in 0..MAX_BATCH {
        memory(&a, "pj-a", &format!("{index} {}", "x".repeat(15_000)));
    }
    a.publish_all().await;
    assert_eq!(hub.messages().len(), MAX_BATCH);
    assert_eq!(b.replica.follow().await, Ok(MAX_BATCH));
    assert_eq!(b.live(), a.live());
    assert!(sending.largest_call() <= MAX_BATCH_BYTES);
    assert!(reading.largest_call() <= MAX_BATCH_BYTES);
}

#[tokio::test]
async fn a_row_too_large_to_send_is_set_aside_before_sealing_and_the_others_go() {
    let hub = InMemoryHub::new();
    let mut a = Computer::new(&hub, 1);
    let vault = BehindDaemon::new();
    a.with_vault(&hub, 1, vault.clone(), Arc::new(Epochs::default()));
    a.replica.join().await.unwrap();
    memory(&a, "pj-a", "Before the large one.");
    memory(&a, "pj-a", &"x".repeat(REPLY_LIMIT));
    memory(&a, "pj-a", "After the large one.");
    let report = a.replica.publish().await.unwrap();
    assert_eq!((report.sent, report.too_large), (2, 1));
    assert_eq!(hub.messages().len(), 2);
    assert_eq!(
        a.texts("SELECT state FROM replica_outbox ORDER BY local_id"),
        ["published", "too_large", "published"]
    );
    assert!(vault.largest_call() < 60 * 1024);
}
