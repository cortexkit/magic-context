//! Index and upkeep tests that also exercise upper-crate operations.

#[path = "search/background_joined_tests.rs"]
mod background;

#[path = "upkeep/chunks_joined_tests.rs"]
pub(crate) mod chunks;
#[path = "search/memory_head_joined_tests.rs"]
mod memory_levels;
#[path = "search/message_index_pairing_faults_tests.rs"]
mod pairing_faults;
#[path = "search/rerank/module_tests.rs"]
mod rerank;
#[path = "search/rerank/budget_joined_tests.rs"]
mod rerank_budget;
#[path = "search/retire_hold_tests.rs"]
mod retire_hold;
#[path = "search/retire_park_tests.rs"]
mod retire_park;
#[path = "search/message_rows_joined_tests.rs"]
mod row_map;
#[path = "search/message_row_map_cleanup_tests.rs"]
mod row_map_cleanup;
#[path = "search/session_joined_tests.rs"]
mod session;
#[path = "upkeep/module_joined_tests.rs"]
mod upkeep_module;
