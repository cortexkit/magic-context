//! What the replica tests share: a sealer that seals and opens as the vault
//! does, and stores that exchange messages through one in-memory hub.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::Serialize;
use zeroize::Zeroizing;

use super::hub::InMemoryHub;
use super::seal::{OpenInput, Opened, SealError, SealInput, Sealed, Sealer};
use super::wire::{decode, encode};
use super::Replica;
use crate::context_db::ContextDb;

#[cfg(feature = "memory-replica")]
pub(crate) async fn drain_for_measurement(replica: &Replica) -> Result<Option<usize>, String> {
    replica
        .drain_round(&super::hub_gate::Admission::ungated(), None)
        .await
}

/// The domain the vault binds Magic Context's seals to, chosen from the
/// attested caller.
pub(crate) const MAGIC_CONTEXT_DOMAIN: &str = "ck-fleet-epoch-aad/magic-context/v1";

/// The AEAD additional data the vault seals a caller's `aad` with: RFC 8785
/// `{"aad": <caller aad, base64url>, "epoch": e, "v": <caller domain>}`.
pub(crate) fn vault_aad(caller_aad: &[u8], epoch: u64, domain: &str) -> Vec<u8> {
    #[derive(Serialize)]
    struct Record<'a> {
        aad: String,
        epoch: u64,
        v: &'a str,
    }
    serde_jcs::to_vec(&Record {
        aad: encode(caller_aad),
        epoch,
        v: domain,
    })
    .unwrap()
}

/// Seals and opens as the vault does, under one epoch key held in the test:
/// XChaCha20-Poly1305 with the vault's additional data, a fresh 24-byte
/// nonce for each item, and the vault's per-item refusal for an item that
/// won't open.
pub(crate) struct TestSealer {
    key: [u8; 32],
    epoch: u64,
    domain: &'static str,
}

/// Every test sealer draws from one counter, so no two seals under the
/// shared test key ever use the same nonce.
static NONCES: AtomicU64 = AtomicU64::new(1);

impl TestSealer {
    pub(crate) fn new(key: [u8; 32], epoch: u64) -> Arc<Self> {
        Arc::new(Self::with_domain(key, epoch, MAGIC_CONTEXT_DOMAIN))
    }

    pub(crate) fn with_domain(key: [u8; 32], epoch: u64, domain: &'static str) -> Self {
        Self { key, epoch, domain }
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&self.key).into())
    }

    /// Open one item, as `fleet.epoch_open` does.
    pub(crate) fn open_one(&self, item: &OpenInput) -> Opened {
        let refused = || Opened::Refused {
            code: "fleet_epoch_open_failed".into(),
            class: "permanent".into(),
        };
        let (Ok(nonce), Ok(ciphertext)) = (decode(&item.nonce), decode(&item.ciphertext)) else {
            return refused();
        };
        if nonce.len() != 24 || item.epoch != self.epoch {
            return refused();
        }
        let aad = vault_aad(&item.aad, item.epoch, self.domain);
        match self.cipher().decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &ciphertext,
                aad: &aad,
            },
        ) {
            Ok(plaintext) => Opened::Plaintext(Zeroizing::new(plaintext)),
            Err(_) => refused(),
        }
    }
}

#[async_trait]
impl Sealer for TestSealer {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        items
            .iter()
            .map(|item| {
                let mut nonce = [0u8; 24];
                nonce[..8].copy_from_slice(&NONCES.fetch_add(1, Ordering::Relaxed).to_be_bytes());
                let aad = vault_aad(&item.aad, self.epoch, self.domain);
                let ciphertext = self
                    .cipher()
                    .encrypt(
                        XNonce::from_slice(&nonce),
                        Payload {
                            msg: &item.plaintext,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| SealError {
                        code: "store_error".into(),
                        transient: true,
                    })?;
                Ok(Sealed {
                    epoch: self.epoch,
                    nonce: encode(&nonce),
                    ciphertext: encode(&ciphertext),
                })
            })
            .collect()
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        Ok(items.iter().map(|item| self.open_one(item)).collect())
    }
}

/// The epoch key every computer of a test's user holds.
pub(crate) const KEY: [u8; 32] = [0x31; 32];

/// A box id for computer `n` of a test.
pub(crate) fn box_of(n: u8) -> String {
    format!("{n:x}").repeat(32)
}

/// One computer of a test: a fresh store and its replica engine on the
/// shared hub.
pub(crate) struct Computer {
    pub db: Arc<ContextDb>,
    pub replica: Replica,
    _dir: tempfile::TempDir,
}

impl Computer {
    pub(crate) fn new(hub: &Arc<InMemoryHub>, n: u8) -> Self {
        let dir = tempfile::tempdir().unwrap();
        drop(ContextDb::create_for_tests(&dir.path().join("mc.db")).unwrap());
        Self::open(hub, n, dir)
    }

    /// Computer `n` running on the store in `dir`, which holds a
    /// `mc.db` already: a store copied or restored there.
    pub(crate) fn open(hub: &Arc<InMemoryHub>, n: u8, dir: tempfile::TempDir) -> Self {
        let db = Arc::new(ContextDb::open(&dir.path().join("mc.db")).unwrap());
        let replica = Replica::new(
            Arc::clone(&db),
            Arc::clone(hub) as Arc<dyn super::hub::Hub>,
            TestSealer::new(KEY, 1),
            box_of(n),
        );
        Self {
            db,
            replica,
            _dir: dir,
        }
    }

    /// A copy of the store as it is now, in a folder of its own, as a
    /// backup takes it.
    pub(crate) fn copy(&self) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("mc.db");
        self.db.with_connection(|conn| {
            conn.execute("VACUUM INTO ?1", [target.to_str().unwrap()])
                .unwrap()
        });
        dir
    }

    /// The id this store's global ids are formed under.
    pub(crate) fn store_id(&self) -> String {
        self.db
            .with_connection(|conn| super::store_id(conn))
            .unwrap()
    }

    /// The live memories' texts, in order.
    pub(crate) fn live(&self) -> Vec<String> {
        self.texts(&format!(
            "SELECT content FROM memories WHERE {} ORDER BY content",
            crate::context_migrations::LIVE
        ))
    }

    /// Run `sql` on the store, as a writer outside the engine would.
    pub(crate) fn execute(&self, sql: &str) {
        self.db
            .with_connection(|conn| conn.execute_batch(sql))
            .unwrap();
    }

    pub(crate) fn value<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        self.db
            .with_connection(|conn| conn.query_row(sql, [], |row| row.get(0)))
            .unwrap()
    }

    pub(crate) fn texts(&self, sql: &str) -> Vec<String> {
        self.db.with_connection(|conn| {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    /// Follow the stream until nothing new arrives.
    pub(crate) async fn follow_all(&self) {
        while self.replica.follow().await.unwrap() > 0 {}
    }

    /// Send the outbox until it has nothing left to send.
    pub(crate) async fn publish_all(&self) {
        loop {
            let report = self.replica.publish().await.unwrap();
            if report.sent == 0 {
                break;
            }
        }
    }

    /// Join, then exchange until this computer and the stream agree.
    pub(crate) async fn sync(&self) {
        self.replica.join().await.unwrap();
        self.publish_all().await;
        self.follow_all().await;
    }
}

/// Insert a project memory as a writer would, returning its id.
pub(crate) fn memory(computer: &Computer, owner: &str, content: &str) -> i64 {
    computer.db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO memories (level, owner_id, category, origin_category, content,
                 normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
             VALUES ('project', ?1, 'swe:architecture', 'ARCHITECTURE', ?2, ?3, 1, 1, 1, 1)",
            rusqlite::params![
                owner,
                content,
                crate::memory_writes::normalized_hash(content)
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    })
}

pub(crate) use mc_db::replica_writer::test_support::{
    assert_captured, assert_changes_captured, mark_sent, queued, revisions, state,
};

/// A vault holding some fleet epochs, each under the test key: it opens an
/// item of an epoch it holds as the vault does, and refuses an item of an
/// epoch it doesn't hold with the code and class it was made with (the
/// vault before its update answers `fleet_epoch_open_failed`, the updated
/// one `fleet_epoch_unavailable`). It can also refuse a whole call, or
/// answer `corrupt` for an epoch whose key copy is damaged.
pub(crate) struct Vault {
    held: std::sync::Mutex<Vec<u64>>,
    missing: (String, String),
    corrupt: std::sync::Mutex<Vec<u64>>,
    refuse_call: std::sync::Mutex<Option<&'static str>>,
    /// How many open calls reached it.
    pub(crate) opens: std::sync::atomic::AtomicUsize,
}

impl Vault {
    pub(crate) fn new(held: &[u64], missing: (&str, &str)) -> Arc<Self> {
        Arc::new(Self {
            held: std::sync::Mutex::new(held.to_vec()),
            missing: (missing.0.to_owned(), missing.1.to_owned()),
            corrupt: std::sync::Mutex::default(),
            refuse_call: std::sync::Mutex::default(),
            opens: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// The vault receives epoch `epoch`.
    pub(crate) fn receive(&self, epoch: u64) {
        self.held.lock().unwrap().push(epoch);
    }

    /// The vault's copy of `epoch`'s key is damaged.
    pub(crate) fn damage(&self, epoch: u64) {
        self.corrupt.lock().unwrap().push(epoch);
    }

    /// The next whole call is refused with `code`.
    pub(crate) fn refuse_next_call(&self, code: &'static str) {
        *self.refuse_call.lock().unwrap() = Some(code);
    }
}

#[async_trait]
impl Sealer for Vault {
    async fn seal_batch(&self, items: &[SealInput]) -> Result<Vec<Sealed>, SealError> {
        let epoch = self.held.lock().unwrap().iter().copied().max().unwrap_or(1);
        TestSealer::with_domain(KEY, epoch, MAGIC_CONTEXT_DOMAIN)
            .seal_batch(items)
            .await
    }

    async fn open_batch(&self, items: &[OpenInput]) -> Result<Vec<Opened>, SealError> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        if let Some(code) = self.refuse_call.lock().unwrap().take() {
            return Err(SealError {
                code: code.to_owned(),
                transient: false,
            });
        }
        let held = self.held.lock().unwrap().clone();
        let corrupt = self.corrupt.lock().unwrap().clone();
        Ok(items
            .iter()
            .map(|item| {
                if corrupt.contains(&item.epoch) {
                    Opened::Refused {
                        code: "corrupt".into(),
                        class: "permanent".into(),
                    }
                } else if held.contains(&item.epoch) {
                    TestSealer::with_domain(KEY, item.epoch, MAGIC_CONTEXT_DOMAIN).open_one(item)
                } else {
                    Opened::Refused {
                        code: self.missing.0.clone(),
                        class: self.missing.1.clone(),
                    }
                }
            })
            .collect())
    }
}

/// The hub's epoch record as a test sets it.
#[derive(Default)]
pub(crate) struct Epochs(pub(crate) std::sync::Mutex<super::epochs::EpochStatus>);

#[async_trait]
impl super::epochs::FleetEpochs for Epochs {
    async fn status(&self) -> super::epochs::EpochStatus {
        *self.0.lock().unwrap()
    }
}

impl Computer {
    /// This computer's engine sealing and opening through `sealer`, and
    /// reading the epoch record from `epochs`.
    pub(crate) fn with_vault(
        &mut self,
        hub: &Arc<InMemoryHub>,
        n: u8,
        sealer: Arc<dyn Sealer>,
        epochs: Arc<dyn super::epochs::FleetEpochs>,
    ) {
        self.replica = Replica::new(
            Arc::clone(&self.db),
            Arc::clone(hub) as Arc<dyn super::hub::Hub>,
            sealer,
            box_of(n),
        )
        .with_epochs(epochs);
    }
}
