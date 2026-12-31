//! Tests that exercise the ports through the module that uses them.

#[path = "attribution/bus_joined_tests.rs"]
mod attribution;
#[path = "attribution/samples_tests.rs"]
mod attribution_samples;
#[path = "clock_note_samples_tests.rs"]
mod clock_note;
#[path = "config/compaction_joined_tests.rs"]
mod config_compaction;
#[path = "config/equivalence_tests.rs"]
mod config_equivalence;
#[path = "config/schema_tests.rs"]
mod config_schema;
#[path = "config/schema_titles_tests.rs"]
mod config_titles;
#[path = "config/shown_when_tests.rs"]
mod config_visibility;
#[path = "embedding/vault_tests.rs"]
mod embedding_vault;
#[path = "memory_context/pack_reader_tests.rs"]
mod pack_reader;
#[path = "memory_context/projects_place_reader_tests.rs"]
mod projects_place;
#[path = "spend/retrieval_joined_tests.rs"]
pub(crate) mod spend;
#[path = "embedding/synapse_tests.rs"]
pub(crate) mod synapse;
#[path = "config/task_schema_tests.rs"]
mod task_schema;
#[path = "workspace_members_tests.rs"]
pub(crate) mod workspace_members;
