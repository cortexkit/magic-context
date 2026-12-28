//! Transcript and memory search, indexing, and upkeep.

pub(crate) use mc_base::notice_cost_timing;
#[cfg(any(test, feature = "context-db-timing"))]
pub(crate) use mc_base::search_write_timing;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use mc_base::test_log;
pub(crate) use mc_base::{
    caveman, cjk, git_command, js_text, neutral, spoken, sqlite_checkpoint, storage_name,
    synapse_catalog, thread_protection, tool_output, tool_timing, write_lock_timing,
};
#[cfg(test)]
pub(crate) use mc_db::sql_work;
pub(crate) use mc_db::{
    chunk_embedding, context_db, context_migrations, memory_levels, memory_profile, memory_writes,
    metadata_keys, moved_numbers, preset,
};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use mc_ports::routing;
pub(crate) use mc_ports::{client, config, embedding, reads, spend, vault};

pub mod search;
pub mod upkeep;
