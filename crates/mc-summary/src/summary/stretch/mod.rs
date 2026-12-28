//! Storage, rendering and writing of stretch texts for older summaries.

// Startup marks old texts; the fold and background writer use the stretch primitives.
#[allow(dead_code)]
mod cut;
mod epoch;
#[allow(dead_code)]
mod input;
#[allow(dead_code)]
mod run;
#[allow(dead_code)]
mod store;

pub use epoch::mark_stretch_rewrites;

#[allow(unused_imports)]
pub(crate) use {
    cut::cut_history_stretches,
    input::{fingerprint, writer_input},
    run::history_run,
    store::{
        guard_history_stretch_fingerprints, history_stretches, stale_suffix, stretches, summaries,
        HistoryStretch, DELETE_STRETCH_SUFFIX,
    },
};

pub mod lab;
pub(crate) mod print;
pub(crate) mod write;

#[cfg(test)]
mod cut_tests;
#[cfg(test)]
mod run_tests;
