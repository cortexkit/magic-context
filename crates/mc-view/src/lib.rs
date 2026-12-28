//! Transcript edits, reduction lanes and the data rendered in a session view.

pub mod head_memories;
pub mod index;
pub mod injection;
pub mod lanes;
pub mod memory;
#[cfg(any(test, feature = "test-support"))]
pub mod memory_legacy;
pub mod memory_render;
pub mod mural;
pub mod nudges;
pub mod pass;
pub mod project_docs;
pub mod prompt_notes;
pub mod reduce;
pub mod view_builder;

#[cfg(windows)]
use mc_base::windows_file;
use mc_base::{
    build_timing, caveman, count, markup, neutral, notice_cost_timing, spoken, tokens, MODULE_ID,
};
#[cfg(test)]
use mc_db::memory_writes;
#[cfg(any(test, feature = "test-support"))]
use mc_db::workspace;
use mc_db::{context_db, memory_categories, memory_profile};
use mc_ports::{clock_note, config};
