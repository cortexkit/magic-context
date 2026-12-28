//! The dreamer's task kinds. Each implements [`super::task::Task`]: it reads
//! its owner's rows, splits the work into batches, and writes what an
//! accepted reply proposes once the reply passes the kind's own checks.

pub mod classify;
pub mod compress_cues;
pub mod curate;
pub mod curate_workspace;
mod directive;
// Scheduling and finalization call the keeper's pass and recovery entry points.
#[allow(dead_code)]
pub mod keeper {
    pub mod bench;
    mod carried;
    pub mod daily_list;
    pub mod finalize;
    pub mod gate;
    pub mod lines;
    pub(crate) mod merge;
    pub mod mirror;
    pub mod offers;
    pub mod page;
    pub mod proposals;
    pub(crate) mod select;
    pub mod session;
    mod siblings;
    pub mod tools;
    pub use mc_db::memory_until as until;
}
pub mod lift_workspace;
pub mod maintain_docs;
pub mod map_memories;
pub mod reflect_events;
pub mod refresh_primers;
pub mod review_user_memories;
pub mod verify;

#[cfg(test)]
mod desk_tests;

/// Common eligibility for maintenance tasks that only work on live rows.
/// Queries using this predicate bind the same `:now` for their entire read.
const LIVE_MEMORY: &str = "status IN ('active', 'permanent') AND superseded_by_memory_id IS NULL
                           AND (expires_at IS NULL OR expires_at > :now)";
