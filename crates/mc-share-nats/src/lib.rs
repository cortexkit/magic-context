//! JetStream transport for shared memories on an already provisioned hub.
//! This crate does not provision streams, sign in on the caller's behalf,
//! interpret the stored envelopes, or run the replication engine.

mod connection;
mod protocol;
mod reader;
mod streams;
mod witness;

#[cfg(feature = "test-support")]
pub mod test_support;

pub use connection::{Dial, NatsHub, NatsSession};
