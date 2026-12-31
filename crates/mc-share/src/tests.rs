#[cfg(test)]
mod contracts;
#[cfg(test)]
pub(crate) mod courses;
mod memory_hub;
pub(crate) mod model;
mod scheduler;

#[cfg(feature = "test-support")]
pub use memory_hub::MemoryHub as FakeHub;
#[cfg(test)]
pub(crate) use memory_hub::MemoryHub;

use std::{
    collections::BTreeSet,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

use crate::{
    wire::{Error, Seal},
    Content, Entropy, Rank, Runtime, Version,
};

/// No runtime is necessary for the in-memory traits. Panicking on Pending
/// prevents a test from accidentally spinning on an unimplemented adapter.
pub(crate) fn run<T>(future: impl Future<Output = T>) -> T {
    try_run(future).expect("in-memory I/O must complete on the first poll")
}

fn try_run<T>(future: impl Future<Output = T>) -> Option<T> {
    let mut future = pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => Some(value),
        Poll::Pending => None,
    }
}

#[derive(Clone, Debug)]
pub struct Keys(BTreeSet<u64>);

impl Keys {
    pub fn new(keys: impl IntoIterator<Item = u64>) -> Self {
        Self(keys.into_iter().collect())
    }
}

// Test framing only: the epoch and AAD must match, and damage is detectable.
// This does not encrypt anything.
fn tag(epoch: u64, aad: &[u8], plaintext: &[u8]) -> u64 {
    aad.iter().chain(plaintext).fold(epoch, |value, byte| {
        value.rotate_left(5).wrapping_mul(17) ^ u64::from(*byte)
    })
}

impl Seal for Keys {
    fn newest_key(&self) -> Option<u64> {
        self.0.last().copied()
    }

    async fn seal(&self, epoch: u64, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if !self.0.contains(&epoch) {
            return Err(Error::MissingKey);
        }
        let mut bytes = tag(epoch, aad, plaintext).to_be_bytes().to_vec();
        bytes.extend_from_slice(plaintext);
        Ok(bytes)
    }

    async fn open(&self, epoch: u64, aad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, Error> {
        if !self.0.contains(&epoch) {
            return Err(Error::MissingKey);
        }
        if ciphertext.len() < 8
            || tag(epoch, aad, &ciphertext[8..]).to_be_bytes() != ciphertext[..8]
        {
            return Err(Error::Broken);
        }
        Ok(ciphertext[8..].to_vec())
    }
}

pub struct SimTime {
    clock: i64,
    rng: u64,
}

impl SimTime {
    pub fn seed(seed: u64) -> Self {
        Self {
            clock: 1_798_000_000_000,
            rng: seed,
        }
    }

    fn draw(&mut self, maximum: u64) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        (z ^ (z >> 31)) % maximum
    }
}

fn entropy(random: u128) -> Entropy {
    Entropy {
        actor: random as u64,
        last: (random >> 64) as u64,
        tie: random.rotate_left(21) as u64,
    }
}

pub(crate) fn body(id: &str, rank: Rank, text: &str, links: &[&str]) -> Version {
    let fields = serde_json::json!({"text": text, "links": links})
        .as_object()
        .unwrap()
        .clone();
    Version::new(id.to_owned(), rank, Content::Body { fields }).unwrap()
}

impl Runtime for SimTime {
    fn now_ms(&self) -> i64 {
        self.clock
    }

    fn random(&mut self) -> u128 {
        (u128::from(self.draw(u64::MAX)) << 64) | u128::from(self.draw(u64::MAX))
    }
}
