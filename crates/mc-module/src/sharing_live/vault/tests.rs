use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::*;
use crate::replica::seal::{SealError, Sealed};

struct Record(Option<u64>);

#[async_trait::async_trait]
impl FleetEpochs for Record {
    async fn status(&self) -> EpochStatus {
        EpochStatus {
            current: self.0,
            highest_held: self.0,
        }
    }
}

#[derive(Default)]
struct TestVault {
    epoch: AtomicU64,
    calls: AtomicUsize,
    outcome: Mutex<Option<Opened>>,
}

#[async_trait::async_trait]
impl Sealer for TestVault {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].aad, b"binding");
        assert_eq!(items[0].plaintext.as_slice(), b"contents");
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(vec![Sealed {
            epoch: self.epoch.load(Ordering::Relaxed),
            nonce: encode(&[17; NONCE_BYTES]),
            ciphertext: encode(&[33; TAG_BYTES + 8]),
        }])
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].epoch, 9);
        assert_eq!(items[0].aad, b"binding");
        assert_eq!(decode(&items[0].nonce).unwrap(), [17; NONCE_BYTES]);
        assert_eq!(decode(&items[0].ciphertext).unwrap(), [33; TAG_BYTES + 8]);
        self.outcome
            .lock()
            .unwrap()
            .take()
            .map(|one| vec![one])
            .ok_or(SealError {
                code: "timeout".into(),
                transient: true,
            })
    }
}

#[tokio::test]
async fn use_the_vaults_epoch_after_discarding_a_seal_for_the_wrong_header() {
    let vault = Arc::new(TestVault::default());
    vault.epoch.store(9, Ordering::Relaxed);
    let seal = VaultSeal::new(vault.clone());
    assert_eq!(seal.newest_key(), None);
    assert_eq!(
        seal.seal(8, b"binding", b"contents").await,
        Err(Error::Unavailable)
    );
    assert_eq!(vault.calls.load(Ordering::Relaxed), 0);

    seal.refresh(&Record(Some(8))).await;
    assert_eq!(seal.newest_key(), Some(8));
    assert_eq!(
        seal.seal(8, b"binding", b"contents").await,
        Err(Error::Unavailable)
    );
    seal.refresh(&Record(Some(8))).await;
    assert_eq!(seal.newest_key(), Some(9));
    let raw = seal.seal(9, b"binding", b"contents").await.unwrap();
    assert_eq!(raw[0], FORMAT);
    assert_eq!(raw[1..25], [17; NONCE_BYTES]);
    assert_eq!(raw[25..], [33; TAG_BYTES + 8]);

    *vault.outcome.lock().unwrap() = Some(Opened::Plaintext(Zeroizing::new(b"contents".to_vec())));
    assert_eq!(seal.open(9, b"binding", &raw).await.unwrap(), b"contents");
    seal.refresh(&Record(None)).await;
    assert_eq!(seal.newest_key(), None);
}

#[tokio::test]
async fn only_an_explicit_authentication_refusal_is_broken() {
    let vault = Arc::new(TestVault::default());
    vault.epoch.store(9, Ordering::Relaxed);
    let seal = VaultSeal::new(vault.clone());
    seal.refresh(&Record(Some(9))).await;
    let raw = seal.seal(9, b"binding", b"contents").await.unwrap();
    for (code, expected) in [
        (epochs::UNAVAILABLE, Error::MissingKey),
        (epochs::OPEN_FAILED, Error::Broken),
        ("vault_locked", Error::Unavailable),
        ("store_error", Error::Unavailable),
    ] {
        *vault.outcome.lock().unwrap() = Some(Opened::Refused {
            code: code.into(),
            class: "permanent".into(),
        });
        assert_eq!(seal.open(9, b"binding", &raw).await, Err(expected));
    }
    assert_eq!(
        seal.open(9, b"binding", &raw).await,
        Err(Error::Unavailable)
    );
    assert_eq!(
        seal.open(9, b"binding", &[FORMAT]).await,
        Err(Error::Unavailable)
    );
    assert_eq!(
        seal.open(9, b"binding", &[FORMAT + 1]).await,
        Err(Error::Unsupported)
    );
}
