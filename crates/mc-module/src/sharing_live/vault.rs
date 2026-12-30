use std::sync::{Arc, Mutex, PoisonError};

use mc_share::wire::{Error, Seal, MAX_SEAL_GROWTH};
use zeroize::Zeroizing;

use crate::replica::{
    epochs::{self, EpochStatus, FleetEpochs, Unopened},
    seal::{OpenInput, Opened, SealInput, Sealer},
    wire::{decode, encode},
};

const FORMAT: u8 = 1;
// The vault's XChaCha20-Poly1305 nonce has a fixed length, so the raw
// format needs no length field between it and the encrypted body.
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;

pub(super) struct VaultSeal {
    vault: Arc<dyn Sealer>,
    keys: Mutex<Keys>,
}

#[derive(Default)]
struct Keys {
    record: EpochStatus,
    sealed_with: Option<u64>,
}

impl VaultSeal {
    pub(super) fn new(vault: Arc<dyn Sealer>) -> Self {
        Self {
            vault,
            keys: Mutex::default(),
        }
    }

    pub(super) async fn refresh(&self, epochs: &dyn FleetEpochs) {
        let status = epochs.status().await;
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        if status != keys.record || status.highest_held.is_none() {
            keys.sealed_with = None;
        }
        // The local epoch record can lag the vault's seal reply. Do not
        // retry indefinitely with the old key just because that record is
        // the same on the next burst. A new or unknown record takes over.
        keys.record = status;
    }

    fn status(&self) -> EpochStatus {
        self.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record
    }
}

impl Seal for VaultSeal {
    fn newest_key(&self) -> Option<u64> {
        let keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        keys.sealed_with.or(keys.record.highest_held)
    }

    async fn seal(&self, epoch: u64, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if self.newest_key() != Some(epoch) {
            return Err(Error::Unavailable);
        }
        let mut items = self
            .vault
            .seal_batch(&[SealInput {
                aad: aad.to_vec(),
                plaintext: Zeroizing::new(plaintext.to_vec()),
            }])
            .await
            .map_err(|_| Error::Unavailable)?;
        if items.len() != 1 {
            return Err(Error::Unavailable);
        }
        let item = items.pop().ok_or(Error::Unavailable)?;
        if item.epoch != epoch {
            self.keys
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .sealed_with = Some(item.epoch);
            // The authenticated header includes the requested epoch. It
            // cannot be relabelled to match the key in the vault's response.
            return Err(Error::Unavailable);
        }
        let nonce = decode(&item.nonce).map_err(|_| Error::Unavailable)?;
        let ciphertext = decode(&item.ciphertext).map_err(|_| Error::Unavailable)?;
        if nonce.len() != NONCE_BYTES || ciphertext.len() < TAG_BYTES {
            return Err(Error::Unavailable);
        }
        let size = 1 + nonce.len() + ciphertext.len();
        if size.saturating_sub(plaintext.len()) > MAX_SEAL_GROWTH {
            return Err(Error::TooLarge);
        }
        let mut raw = Vec::with_capacity(size);
        raw.push(FORMAT);
        raw.extend(nonce);
        raw.extend(ciphertext);
        Ok(raw)
    }

    async fn open(&self, epoch: u64, aad: &[u8], raw: &[u8]) -> Result<Vec<u8>, Error> {
        let (format, bytes) = raw.split_first().ok_or(Error::Unavailable)?;
        if *format != FORMAT {
            return Err(Error::Unsupported);
        }
        let (nonce, ciphertext) = bytes
            .split_at_checked(NONCE_BYTES)
            .ok_or(Error::Unavailable)?;
        if ciphertext.len() < TAG_BYTES {
            return Err(Error::Unavailable);
        }
        let mut items = self
            .vault
            .open_batch(&[OpenInput {
                epoch,
                nonce: encode(nonce),
                ciphertext: encode(ciphertext),
                aad: aad.to_vec(),
            }])
            .await
            .map_err(|_| Error::Unavailable)?;
        if items.len() != 1 {
            return Err(Error::Unavailable);
        }
        match items.pop().ok_or(Error::Unavailable)? {
            // Wipe plaintext buffers owned here; on success the wire
            // decoder takes this allocation as its compressed input.
            Opened::Plaintext(mut bytes) => Ok(std::mem::take(&mut *bytes)),
            Opened::Refused { code, class } => {
                match epochs::unopened(&code, &class, epoch, self.status()) {
                    Unopened::Skip(_) => Err(Error::Broken),
                    Unopened::Hold {
                        missing: Some(_), ..
                    } => Err(Error::MissingKey),
                    Unopened::Hold { .. } => Err(Error::Unavailable),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
