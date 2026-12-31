//! The shared context database, its migrations, and memory writes.

pub(crate) use mc_base::byte_text;
pub(crate) use mc_base::cjk;
pub(crate) use mc_base::git_command;
pub(crate) use mc_base::log_findings;
pub(crate) use mc_base::markup;
pub(crate) use mc_base::private_permissions;
pub(crate) use mc_base::serving_lock;
pub(crate) use mc_base::snapshot_paths;
pub(crate) use mc_base::sqlite_checkpoint;
pub(crate) use mc_base::storage_name;
pub(crate) use mc_base::storage_paths;
pub(crate) use mc_base::storage_values;
pub(crate) use mc_base::strict_json;
#[cfg(test)]
pub(crate) use mc_base::test_log;
pub(crate) use mc_base::tool_output;
pub(crate) use mc_base::wall_clock;

pub mod chat_sources;
pub mod chunk_embedding;
pub mod closed_chats;
pub mod context_db;
pub mod context_migrations;
pub mod context_store_startup;
pub mod import_holds;
pub mod keeper_protect;
pub mod local_moves;
/// The memory categories a session's profile declares.
pub mod memory_categories;
pub mod memory_dates;
pub mod memory_levels;
pub mod memory_line;
pub mod memory_profile;
pub mod memory_until;
pub mod memory_writes;
pub mod metadata_keys;
pub mod moved_numbers;
pub mod preset;
pub mod replica_projection;
pub mod replica_writer;
pub mod restored_notices;
pub mod schema_compat;
pub mod search_gaps;
pub mod shared_changes;
pub mod shared_store;
pub mod side_chats;
pub mod spend_restrictions;
#[cfg(any(test, feature = "test-support"))]
pub mod sql_work;
pub mod startup_error;
pub mod store_text;
pub mod summary_dates;
pub mod workspace;
