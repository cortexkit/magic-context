//! Replication rules shared by the live runtime and the deterministic model.
//! The ordering of a row is independent of the store, mailbox and clock used
//! to transport it.

mod engine;
pub mod hub;
mod rank;
pub mod store;
mod version;
pub mod wire;

#[cfg(any(test, feature = "test-support"))]
mod tests;

#[cfg(feature = "test-support")]
pub mod test_support {
    pub use crate::tests::{
        model::{run_generated, run_generated_mixed, ModelStore},
        FakeHub, Keys, SimTime,
    };
}

pub use engine::{health, may_leave, Activity, Engine, Health, Runtime};
pub use rank::{Change, Entropy, Lease, Rank, Stamp};
pub use version::{row_id, Content, Version};
