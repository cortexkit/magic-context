//! Summaries: the summarizer that turns older messages into stored
//! summaries, and the history head that shows them to the model.
//!
//! The parsing, checks, prompt and rendering here are ported from the
//! TypeScript plugin and pinned against its goldens in `testdata/`.

pub mod account_wait;
pub mod chunk;
pub mod dates;
pub mod drain;
pub mod due;
pub mod fit;
pub mod follow;
pub mod hashes;
pub mod head;
pub mod hold;
pub mod index;
pub mod line;
#[cfg(any(test, feature = "test-support"))]
pub mod line_fixture_tests;
pub mod no_model;
pub mod payer;
pub mod placement;

#[cfg(any(test, feature = "test-support"))]
pub mod persistent_reasoning_corpus;
pub mod prompt;
pub use crate::memory_profile::summary_prompts as prompts;
pub mod render;
#[cfg(any(test, feature = "test-support"))]
pub mod render_before_line;
#[cfg(any(test, feature = "test-support"))]
pub mod render_line_fixture_tests;
pub mod reply_object;
pub mod run;
pub mod runner_tags;
#[cfg(any(test, feature = "test-support"))]
#[path = "spend_limit_fixture_tests.rs"]
pub mod spend_limit_fixture;
pub mod stretch;
#[cfg(any(test, feature = "test-support"))]
#[path = "workspace_fixture_tests.rs"]
pub mod workspace_fixture;
pub use stretch::mark_stretch_rewrites;
pub mod telemetry;
pub mod trigger;
pub mod two_pass;
pub mod validate;

#[cfg(test)]
mod head_memories_joined_tests;
#[cfg(test)]
mod lanes_joined_tests;
#[cfg(test)]
mod line_tests;
#[cfg(test)]
mod render_line_tests;
