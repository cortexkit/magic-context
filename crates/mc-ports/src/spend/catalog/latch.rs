//! Durable withdrawal state. Price copies themselves never leave memory.

use std::path::{Path, PathBuf};

use fusiform_protocol::{CatalogTrust, CatalogUse};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::Catalog;
use crate::spend::{RETRY_FIRST, RETRY_MAX};

const KEY: &str = "ck_mc_catalog_withdrawal";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Withdrawal {
    pub(super) id: Option<String>,
    pub(super) held_id: Option<String>,
    pub(super) seen_at_ms: u64,
}

impl Withdrawal {
    pub(super) fn permits(&self, trust: &CatalogTrust) -> bool {
        trust.permits(Some(&trust.id)) == CatalogUse::Current
            && self.id.as_ref() != Some(&trust.id)
            && self.held_id.as_ref() != Some(&trust.id)
    }
}

#[async_trait::async_trait]
pub(super) trait LatchStore: Send + Sync {
    async fn load(&self) -> Result<Option<Withdrawal>, ()>;
    async fn save(&self, record: Option<Withdrawal>) -> Result<(), ()>;
}

pub(in crate::spend) struct McDb(pub(in crate::spend) PathBuf);

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = crate::sqlite_checkpoint::open_context(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(crate::context_db::CONTEXT_BUSY_TIMEOUT)?;
    // The catalog's connection must flush withdrawal commits even when the
    // module's other connections use WAL with synchronous=NORMAL.
    db.pragma_update(None, "synchronous", "FULL")?;
    Ok(db)
}

#[async_trait::async_trait]
impl LatchStore for McDb {
    async fn load(&self) -> Result<Option<Withdrawal>, ()> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let value: Option<String> = open(&path)
                .and_then(|db| {
                    db.query_row(
                        "SELECT value FROM context_store_meta WHERE key = ?1",
                        [KEY],
                        |row| row.get(0),
                    )
                    .optional()
                })
                .map_err(|_| ())?;
            value
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|_| ())
        })
        .await
        .map_err(|_| ())?
    }

    async fn save(&self, record: Option<Withdrawal>) -> Result<(), ()> {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let db = open(&path).map_err(|_| ())?;
            if let Some(record) = record {
                let value = serde_json::to_string(&record).map_err(|_| ())?;
                db.execute(
                    "INSERT INTO context_store_meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    (KEY, value),
                )
                .map_err(|_| ())?;
            } else {
                db.execute("DELETE FROM context_store_meta WHERE key = ?1", [KEY])
                    .map_err(|_| ())?;
            }
            Ok(())
        })
        .await
        .map_err(|_| ())?
    }
}

impl Catalog {
    pub(super) async fn load_latch(&self, store: &impl LatchStore) {
        let mut backoff = RETRY_FIRST;
        loop {
            if let Ok(withdrawal) = store.load().await {
                let mut state = self.state();
                state.withdrawal_reported = withdrawal.is_some();
                state.saved = withdrawal.is_some();
                state.withdrawal = withdrawal;
                state.loaded = true;
                self.0.refresh.notify_one();
                return;
            }
            if backoff == RETRY_FIRST {
                tracing::warn!(target: "mc_module::spend::catalog::latch", "ck-mc: cannot read the saved Model Catalog withdrawal; using the fixed Voyage estimate");
            }
            tokio::time::sleep(backoff).await;
            backoff = (2 * backoff).min(RETRY_MAX);
        }
    }

    pub(super) async fn persist(&self, store: &impl LatchStore) {
        self.load_latch(store).await;
        let mut backoff = RETRY_FIRST;
        loop {
            self.0.persist.notified().await;
            while let Some((withdrawal, recovery)) = self.pending_write() {
                let record = recovery.is_none().then(|| withdrawal.clone());
                if store.save(record).await.is_ok() {
                    backoff = RETRY_FIRST;
                    let mut state = self.state();
                    if state.withdrawal.as_ref() == Some(&withdrawal) && state.recovery == recovery
                    {
                        if recovery.is_some() {
                            state.withdrawal = None;
                            state.recovery = None;
                            state.saved = false;
                            self.0.refresh.notify_one();
                        } else {
                            state.saved = true;
                        }
                    } else {
                        // The file or a reply changed while a write was in flight.
                        // Do not admit prices using the superseded write.
                        state.saved = false;
                    }
                } else {
                    if backoff == RETRY_FIRST {
                        tracing::warn!(target: "mc_module::spend::catalog::latch", "ck-mc: cannot save the Model Catalog withdrawal state; Voyage prices remain disabled");
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (2 * backoff).min(RETRY_MAX);
                }
            }
        }
    }

    fn pending_write(&self) -> Option<(Withdrawal, Option<String>)> {
        let state = self.state();
        let record = state.withdrawal.clone()?;
        if state.saved {
            Some((record, Some(state.recovery.clone()?)))
        } else {
            Some((record, None))
        }
    }
}
