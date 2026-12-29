//! Tests of the retire: the delete, the record a Setup writes, and what
//! the retire touches around them.

#[path = "cadence_tests.rs"]
mod cadence_tests;
#[path = "closed_tests.rs"]
mod closed_tests;
#[path = "decision_batch_tests.rs"]
mod decision_batch_tests;
#[path = "decision_cost_tests.rs"]
mod decision_cost_tests;
#[path = "decision_tests.rs"]
mod decision_tests;
#[path = "deferred_round_tests.rs"]
mod deferred_round_tests;
#[path = "delete_tests.rs"]
mod delete_tests;

#[path = "engram_tests.rs"]
mod engram_tests;
#[path = "evidence_tests.rs"]
mod evidence_tests;
#[path = "extra_columns_tests.rs"]
mod extra_columns_tests;
#[path = "fence_cost_tests.rs"]
mod fence_cost_tests;
#[path = "fence_tests.rs"]
mod fence_tests;
#[path = "file_text_tests.rs"]
mod file_text_tests;
#[path = "fixture_tests.rs"]
pub(crate) mod fixture_tests;
#[path = "holders_tests.rs"]
mod holders_tests;
#[path = "index_option_tests.rs"]
pub(crate) mod index_option_tests;
#[path = "inflight_tests.rs"]
mod inflight_tests;
#[path = "interruption_tests.rs"]
mod interruption_tests;
#[path = "legacy_tables_tests.rs"]
mod legacy_tables_tests;
#[path = "listing_tests.rs"]
mod listing_tests;
#[path = "lock_bound_tests.rs"]
mod lock_bound_tests;
#[path = "marker_tests.rs"]
mod marker_tests;
#[path = "member_tests.rs"]
mod member_tests;
#[path = "metadata_cost_tests.rs"]
mod metadata_cost_tests;
#[path = "move_records_tests.rs"]
mod move_records_tests;
#[path = "mover_guard_tests.rs"]
mod mover_guard_tests;
#[path = "parking_tests.rs"]
mod parking_tests;
#[path = "query_plan_tests.rs"]
mod query_plan_tests;
#[path = "record_tests.rs"]
mod record_tests;
#[path = "replica_tests.rs"]
mod replica_tests;
#[path = "rescore_tests.rs"]
mod rescore_tests;
#[path = "review4_probes_tests.rs"]
mod review4_probes_tests;
#[path = "review5_probes_tests.rs"]
mod review5_probes_tests;
#[path = "review6_probes_tests.rs"]
mod review6_probes_tests;
#[path = "schema_guard_tests.rs"]
mod schema_guard_tests;
#[path = "scrub_tests.rs"]
mod scrub_tests;
#[path = "secure_delete_tests.rs"]
mod secure_delete_tests;
#[path = "session_file_text_tests.rs"]
mod session_file_text_tests;
#[path = "setup_tests.rs"]
pub(crate) mod setup_tests;
#[path = "staging_discard_race_tests.rs"]
mod staging_discard_race_tests;
#[path = "staging_order_tests.rs"]
mod staging_order_tests;
#[path = "summary_only_delete_tests.rs"]
mod summary_only_delete_tests;
#[path = "support_tests.rs"]
pub(crate) mod support_tests;
#[path = "tables_tests.rs"]
mod tables_tests;
#[path = "triggers_tests.rs"]
mod triggers_tests;
#[path = "wal_tests.rs"]
mod wal_tests;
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
