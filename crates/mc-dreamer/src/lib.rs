//! Scheduled background maintenance and the documentation proposals it produces.

pub mod docs_proposals;
pub mod dreamer;

#[cfg(windows)]
use mc_base::windows_file;
use mc_base::{
    count, git_command, job_panic, storage_paths, thread_protection, tool_output, MODULE_ID,
};
use mc_db::{
    context_db, context_migrations, keeper_protect, memory_categories, memory_levels, memory_line,
    memory_profile, memory_writes, preset,
};
use mc_ports::{
    attribution, child_scopes, client, config, embedding, memory_context, role_leases, route,
    routing, spend, workspace_members,
};
use mc_search::{search, upkeep};
use mc_summary::summary;
use mc_view::{head_memories, mural, pass, project_docs};

#[cfg(test)]
use mc_base::storage_name;
#[cfg(any(test, feature = "test-support"))]
use mc_base::{sqlite_checkpoint, test_log};
#[cfg(any(test, feature = "test-support"))]
use mc_ports::{run_ends, runner_capabilities};
