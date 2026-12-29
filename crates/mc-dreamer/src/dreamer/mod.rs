//! The dreamer: background tasks that keep memories accurate and useful
//! between sessions (classify, curate, verify against the code, review what
//! the person's sessions show about them, and so on).
//!
//! Each task kind comes from the memory profile a project or the person
//! resolved, and runs on a schedule ([`engine`]). One message of a run goes
//! to a model routing picks ([`run`]); its reply proposes changes, and
//! nothing it proposes is written until it passes the task's own checks.

pub mod branches;
mod chat_filter;
pub mod checkout;
pub use mc_base::cron;
pub mod dropped;
pub mod engine;
pub mod git_path;
pub mod guidance;
pub mod lab;
pub mod lease;
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod lease_double;
pub mod plan;
mod restart;
#[cfg(feature = "test-support")]
pub mod restart_test_support {
    pub use super::restart::{pid_namespace, recover, start_run, Liveness, Recovery};
}
pub mod run;
pub mod runtime;
mod sidekick;
pub mod skip;
pub mod store;
pub mod task;
pub mod tasks;

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod curate_replay_tests;
#[cfg(test)]
mod curate_workspace_replay_tests;
#[cfg(test)]
mod docs_replay_tests;
#[cfg(test)]
mod lift_replay_tests;
#[cfg(test)]
mod map_replay_tests;
#[cfg(test)]
mod primer_replay_tests;
#[cfg(test)]
mod reflect_replay_tests;
#[cfg(test)]
mod replay_tests;
#[cfg(test)]
mod review_replay_tests;
#[cfg(test)]
mod verify_replay_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildRouteMiss {
    Unregistered,
    Session,
    Workdir,
}

impl ChildRouteMiss {
    pub fn warning_reason(self) -> Option<&'static str> {
        match self {
            Self::Unregistered => None,
            Self::Session => Some("session mismatch"),
            Self::Workdir => Some("workdir mismatch"),
        }
    }
}

/// Every task kind the module runs. A profile's task of any other kind is
/// not scheduled.
pub fn tasks() -> Vec<Box<dyn task::Task>> {
    vec![
        Box::new(tasks::classify::Classify),
        Box::new(tasks::compress_cues::CompressCues),
        Box::new(tasks::curate::Curate),
        Box::new(tasks::curate_workspace::CurateWorkspace),
        Box::new(tasks::keeper::session::Keeper),
        Box::new(tasks::lift_workspace::LiftWorkspace),
        Box::new(tasks::maintain_docs::MaintainDocs::default()),
        Box::new(tasks::map_memories::MapMemories),
        Box::new(tasks::reflect_events::ReflectEvents),
        Box::new(tasks::refresh_primers::RefreshPrimers),
        Box::new(tasks::verify::Verify { broad: false }),
        Box::new(tasks::verify::Verify { broad: true }),
        Box::new(tasks::review_user_memories::ReviewUserMemories),
    ]
}
