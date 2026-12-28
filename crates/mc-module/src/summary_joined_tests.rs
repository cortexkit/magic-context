//! Historian suites that also use the sessions store, transport or module.

use crate::summary::*;

#[path = "summary/follow_joined_tests.rs"]
mod follow;
#[path = "summary/line_replay_tests.rs"]
mod line_replay_tests;
#[path = "summary/persistent_reasoning_compaction_tests.rs"]
mod persistent_reasoning_compaction_tests;
#[path = "summary/placement_tests.rs"]
pub(crate) mod placement_tests;
#[path = "summary/replay_tests.rs"]
mod replay_tests;
