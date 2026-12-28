//! The historian and its module-owned replay and cleanup entry points.

pub use mc_summary::summary::{
    account_wait, chunk, drain, fit, hashes, head, index, mark_stretch_rewrites, prompt, prompts,
    render, trigger, validate,
};
pub(crate) use mc_summary::summary::{
    dates, due, follow, hold, line, no_model, placement, runner_tags, telemetry,
};

#[cfg(test)]
pub(crate) use mc_summary::summary::{
    line_fixture_tests, persistent_reasoning_corpus, render_before_line, render_line_fixture_tests,
    reply_object, spend_limit_fixture,
};

#[path = "summary/run_wiring.rs"]
pub mod run;
#[path = "summary/stretch/wiring.rs"]
pub(crate) mod stretch;
#[path = "summary/two_pass/wiring.rs"]
pub mod two_pass;

pub use stretch::lab as history_lab;

#[cfg(test)]
#[path = "summary_joined_tests.rs"]
mod joined_tests;

#[cfg(test)]
pub(crate) use joined_tests::placement_tests;
