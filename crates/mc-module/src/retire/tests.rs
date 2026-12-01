//! Tests of the retire: the check's guards, the delete, the attribution
//! pass and the Setup write.

#[path = "attribution_tests.rs"]
mod attribution_tests;
#[path = "check_tests.rs"]
mod check_tests;
#[path = "delete_tests.rs"]
mod delete_tests;
#[path = "fence_cost_tests.rs"]
mod fence_cost_tests;
#[path = "fence_tests.rs"]
mod fence_tests;
#[path = "fixture_tests.rs"]
pub(crate) mod fixture_tests;
#[path = "inflight_tests.rs"]
mod inflight_tests;
#[path = "moved_tests.rs"]
mod moved_tests;
#[path = "replica_tests.rs"]
mod replica_tests;
#[path = "rescore_tests.rs"]
mod rescore_tests;
#[path = "schema_guard_tests.rs"]
mod schema_guard_tests;
#[path = "scrub_tests.rs"]
mod scrub_tests;
#[path = "setup_tests.rs"]
mod setup_tests;
#[path = "support_tests.rs"]
pub(crate) mod support_tests;
#[path = "tables_tests.rs"]
mod tables_tests;
#[path = "wire_tests.rs"]
mod wire_tests;

thread_local! {
    static SETUP_QUEUED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts each `session_agent` row a Setup queues, on the thread that ran
/// the Setup (a test's runtime runs every session worker on its thread).
pub(super) fn setup_queued() {
    SETUP_QUEUED.with(|count| count.set(count.get() + 1));
}

/// How many rows Setups on this thread queued so far.
pub(crate) fn setups_queued() -> usize {
    SETUP_QUEUED.with(std::cell::Cell::get)
}
