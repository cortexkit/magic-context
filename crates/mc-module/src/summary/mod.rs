//! Summaries: the summarizer that turns older messages into stored
//! summaries, and the history head that shows them to the model.
//!
//! The parsing, checks, prompt and rendering here are ported from the
//! TypeScript plugin and pinned against its goldens in `testdata/`.

pub mod account_wait;
pub mod chunk;
pub(crate) mod dates;
pub mod drain;
pub(crate) mod due;
pub mod fit;
pub(crate) mod follow;
pub mod hashes;
pub mod head;
pub(crate) mod hold;
pub mod index;
pub(crate) mod line;
pub(crate) mod no_model;
pub(crate) mod placement;

#[cfg(test)]
mod persistent_reasoning_corpus;
#[cfg(test)]
pub(crate) mod placement_tests;
pub mod prompt;
pub use crate::memory_profile::summary_prompts as prompts;
pub mod render;
#[cfg(test)]
pub(crate) mod render_before_line;
mod reply_object;
pub mod run;
pub(crate) mod runner_tags;
pub(crate) mod stretch;
pub use stretch::lab as history_lab;
pub use stretch::mark_stretch_rewrites;
pub(crate) mod telemetry;
pub mod trigger;
pub mod two_pass;
pub mod validate;

#[cfg(test)]
mod head_memories_joined_tests;
#[cfg(test)]
mod lanes_joined_tests;
#[cfg(test)]
mod line_replay_tests;
#[cfg(test)]
mod line_tests;
#[cfg(test)]
mod render_line_tests;
#[cfg(test)]
mod replay_tests;
