//! Tests of the retire: the check's guards, the delete, the attribution
//! pass and the Setup write.

use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "attribution_tests.rs"]
mod attribution_tests;
#[path = "check_tests.rs"]
mod check_tests;
#[path = "delete_tests.rs"]
mod delete_tests;
#[path = "fixture_tests.rs"]
pub(crate) mod fixture_tests;
#[path = "scrub_tests.rs"]
mod scrub_tests;
#[path = "support_tests.rs"]
pub(crate) mod support_tests;
#[path = "tables_tests.rs"]
mod tables_tests;
#[path = "wire_tests.rs"]
mod wire_tests;

static SETUP_QUEUED: AtomicUsize = AtomicUsize::new(0);

/// Counts each `session_agent` row a Setup queues.
pub(super) fn setup_queued() {
    SETUP_QUEUED.fetch_add(1, Ordering::SeqCst);
}

/// How many rows Setups queued so far in this test binary.
pub(crate) fn setups_queued() -> usize {
    SETUP_QUEUED.load(Ordering::SeqCst)
}
