//! Magic Context as a compaction provider for llm-runners (ck-mc).
//!
//! A runner holds a session's transcript and renders every request. This
//! module decides how that history is shortened and says so as views: lists of
//! edits the runner applies before every request (see the
//! `cortexkit-role-compaction` contract crate).
//! Between two views the runner sends exactly what it sent before plus what is
//! new, so the provider's prompt cache keeps hitting; a new view rewrites the
//! cache once, so a view is only built on a pass that may pay for that.
//!
//! Per session, ck-mc keeps an index of the transcript in compact form
//! ([`index`]), the views it published, and the work it holds for the next
//! view (such as parts the model asked to drop). Everything a session receives
//! (notices, rides, tool calls) runs in order on that session's own worker
//! ([`module`]), so one slow session never holds up another.
//!
//! A pass ([`pass`]) decides whether the session may rebuild now; when it may,
//! every lane with work adds its edits ([`lanes`]) and one view carries them
//! ([`view_builder`]).
//!
//! Terms used throughout:
//! - **Pass:** one decision on a notice or a ride about whether a new view is
//!   built now. A **ride** is the runner telling ck-mc, before a request,
//!   that the request's bytes before the conversation change anyway (or it
//!   would not fit), so held work can land in it at no extra cost. A ride
//!   that only says the provider forgot its cache lands nothing by itself; a
//!   changed service priority lands it, too ([`pass::RideCauseKind`]).
//! - **Lane:** one kind of reduction (queued `ctx_reduce` drops, the age
//!   sweep, reasoning clearing, emergency drops, ...).
//! - **History head:** the two messages a head's view inserts at the start of
//!   the request. `m[0]` is the baseline: docs, the user profile, memories and
//!   the summaries as of the last **fold**, the rebuild that re-renders it.
//!   `m[1]` holds what changed since: newer summaries and memory changes.
//! - **Standalone:** the Magic Context plugin running inside a host
//!   (`packages/plugin`), whose behaviour the module matches.
//!
//! A reference such as "(compaction contract W1.3)" names a rule of that
//! contract by its id in CONTRACT.md, which ships in the
//! `cortexkit-role-compaction` crate.

// Unsafe is forbidden off Windows. Only Windows-only FFI without a safe standard
// library equivalent may opt in locally, with a SAFETY comment for every call;
// unsafe is otherwise rejected throughout the crate.
#![cfg_attr(not(windows), forbid(unsafe_code))]
#![cfg_attr(windows, deny(unsafe_code))]
// The tests in `dreamer/lab` spawn a deeply nested future. Proving that it is
// Send can exceed the compiler's default recursion limit. This only affects
// compilation.
#![cfg_attr(test, recursion_limit = "256")]

pub mod agent_data;
pub mod app_read;
/// What each child session ck-mc starts is for, for Astrocyte's spend
/// attribution.
pub(crate) use mc_ports::attribution;
#[cfg(test)]
mod base_joined_tests;
#[cfg(test)]
mod db_joined_tests;
/// Which stage of a slow view build took how long.
pub(crate) use mc_base::build_timing;
pub mod bus;
pub(crate) use mc_base::bus_subject;
pub(crate) use mc_base::byte_text;
pub use mc_base::calibration;
pub mod catalog;
pub(crate) use mc_ports::catalog_definition;
#[cfg(test)]
mod category_names_tests;
pub mod causes {
    pub use mc_ports::causes::published_list;
    pub(crate) use mc_ports::causes::*;
}
#[cfg(test)]
mod causes_tests;
pub use mc_base::caveman;
pub(crate) use mc_base::cjk;
pub use mc_base::content_language;
#[cfg(test)]
pub(crate) use mc_db::chunk_embedding;
pub use mc_db::context_db;
pub(crate) use mc_db::context_migrations;
pub use mc_ports::child_scopes;
pub use mc_ports::client;
pub use mc_ports::clock_note;
pub use mc_ports::config;
pub mod context_read;
pub mod damaged_store;
pub use mc_base::count;
pub use mc_db::context_store_startup;
mod diagnostics_findings;
pub(crate) use mc_dreamer::docs_proposals;
pub mod doctor;
pub(crate) use mc_dreamer::dreamer;
#[cfg(test)]
mod dreamer_joined_tests;
#[cfg(test)]
mod embedded_text_tests;
pub use mc_ports::embedding;
/// Following Entorhinal's change markers over the bus.
pub(crate) mod entorhinal_changes;
pub mod expand;
/// The `mc-harness-switch/v1` service: prefrontal checks and moves a chat's
/// memory to another harness on this computer.
pub mod harness_switch;
/// The memories a history head may show, and the one selection that picks them.
pub use mc_view::head_memories;
mod health;
#[cfg(test)]
use mc_summary::historian_telemetry_reader;
mod app_move;
pub mod import;
/// What a panic in work on a task of its own leaves behind.
pub(crate) use mc_base::job_panic;
pub use mc_base::js_text;
pub use mc_db::keeper_protect;
pub use mc_view::lanes;
pub use mc_view::{index, injection};
/// Moving the 0.49 plugin's project rows to Entorhinal's project ids.
pub(crate) mod legacy_projects;
pub(crate) use mc_base::log_findings;
/// The memory categories a session's profile declares.
pub use mc_db::memory_categories;
pub use mc_view::memory;
/// The bus wake sent after memories a history head can show changed.
pub(crate) mod memory_changed;
pub(crate) use mc_db::memory_dates;
pub(crate) use mc_ports::memory_context;
/// A simulation of the head's memory selection over a store copy, run only
/// when asked (`--ignored`), and its tests on synthetic stores.
#[cfg(test)]
mod memory_desk_tests;
pub use mc_db::memory_levels;
pub use mc_db::memory_line;
/// The 0.49 head's memory selection, which tests compare against.
#[cfg(test)]
pub(crate) use mc_view::memory_legacy;
mod memory_pack_service;
pub use mc_db::memory_profile;
/// The selection a head's memory blocks show.
pub(crate) use mc_view::memory_render;
#[cfg(test)]
mod memory_render_sim_tests;
pub mod memory_tool;
pub(crate) use mc_base::model_family;
pub use mc_db::memory_writes;
pub(crate) use mc_db::metadata_keys;
pub mod management;
pub mod module;
mod move_batches;
pub mod move_in;
pub mod move_renumber;
pub use mc_base::neutral;
pub(crate) use mc_db::moved_numbers;
pub use mc_view::mural;
pub mod notes;
mod personal;
pub use mc_base::notice_cost_timing;
pub use mc_view::{nudges, pass};
pub mod pre_user;
pub use mc_db::preset;
pub(crate) use mc_ports::prefrontal;
pub use mc_ports::reads;
pub use mc_view::reduce;
pub use mc_view::{project_docs, prompt_notes};
#[cfg(test)]
mod rehearsal_test_support;
pub mod rekey;
pub mod replica;
pub mod restore;
/// Deleting a retired agent's chat data.
pub(crate) mod retire;
#[cfg(feature = "memory-replica")]
mod sharing_live;
#[cfg(any(test, feature = "context-db-timing"))]
pub use mc_base::search_write_timing;
/// One module process serves a store pair at a time.
pub use mc_base::serving_lock;
pub use mc_ports::route;
pub use mc_ports::routing;
pub use mc_ports::run_ends;
pub use mc_ports::runner_capabilities;
pub use mc_search::search;
pub use retire::fence::settle_retire_fence;
pub mod session;
pub(crate) use mc_base::sqlite_checkpoint;
#[doc(hidden)]
pub use mc_ports::spend;
/// What a module process does, in order, before it serves.
pub mod start;
pub(crate) use mc_ports::stop_session;
pub mod store;
pub(crate) use mc_base::strict_json;
pub(crate) use mc_db::store_text;
#[path = "summary_wiring.rs"]
pub mod summary;
#[cfg(test)]
mod thalamus_media_samples_tests;
pub use mc_base::thread_protection;
#[cfg(test)]
mod thread_protection_tests;
pub(crate) use mc_base::tls;
pub use mc_base::tokens;
pub(crate) use mc_base::tool_output;
pub use mc_base::tool_timing;
mod tool_write;
pub mod transport;
pub use mc_search::upkeep;
mod user_commands;
pub(crate) use mc_base::wall_clock;
#[cfg(windows)]
pub(crate) use mc_base::windows_file;
pub(crate) use mc_base::write_lock_timing;
pub use mc_db::workspace;
pub use mc_ports::vault;
pub(crate) use mc_ports::workspace_members;
pub use mc_view::view_builder;

pub use mc_base::MODULE_ID;

/// The display name `ck setup`, `ck doctor`, `ck health` and the apps show
/// for this module. Declared on the manifest ([`transport::manifest_for`]);
/// kept here, next to the module id, so a rename touches both.
pub const MODULE_DISPLAY_NAME: &str = "Context and Memory Manager";

pub use mc_base::engram_catalog;
#[cfg(test)]
mod log_manifest_tests;
#[cfg(test)]
mod ports_joined_tests;
#[cfg(test)]
mod pre_tool_hook_tests;
#[cfg(test)]
mod replaced_outcome_tests;
#[cfg(test)]
mod search_joined_tests;
pub use mc_base::private_permissions;
#[cfg(test)]
mod sealed_pairs_tests;
pub(crate) use mc_base::snapshot_paths;
#[cfg(test)]
pub(crate) use mc_db::sql_work;
#[cfg(test)]
mod stopped_reply_tests;
pub use mc_base::storage_name;
pub use mc_base::storage_paths;
pub(crate) use mc_base::storage_values;
#[cfg(test)]
pub(crate) use mc_base::test_log;

/// The version line ck-mc reports: its package version, and the commit it
/// was built from when the build set `MC_BUILD_SHA`.
pub fn version_line() -> String {
    match option_env!("MC_BUILD_SHA")
        .map(str::trim)
        .filter(|sha| !sha.is_empty())
    {
        Some(sha) => format!("ck-mc {} ({sha})", env!("CARGO_PKG_VERSION")),
        None => format!("ck-mc {}", env!("CARGO_PKG_VERSION")),
    }
}
