//! Storage, rendering and writing of stretch texts for older summaries.

// The fold and the background writer are the production callers of these
// primitives. Until they are wired in, only the tests exercise them.
#[allow(dead_code)]
mod cut;
mod epoch;
#[allow(dead_code)]
mod input;
#[allow(dead_code)]
mod run;
#[allow(dead_code)]
mod store;

#[allow(unused_imports)]
pub(crate) use {
    cut::cut_history_stretches,
    input::{fingerprint, writer_input},
    run::history_run,
    store::HistoryStretch,
};

pub mod lab;
pub(crate) mod print;
pub(crate) mod write;

#[cfg(test)]
mod cut_tests;
#[cfg(test)]
mod run_tests;
