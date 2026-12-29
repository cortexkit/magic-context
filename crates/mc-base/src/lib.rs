//! Shared types and foundations for ck-mc.

/// Which stage of a slow view build took how long.
pub mod build_timing;
pub mod bus_subject;
pub mod byte_text;
pub mod calibration;
pub mod caveman;
pub mod cjk;
pub mod content_language;
pub mod count;
pub mod cron;
pub mod engram_catalog;
pub mod git_command;
pub mod hint_text;
/// What a panic in work on a task of its own leaves behind.
pub mod job_panic;
pub mod js_text;
pub mod log_findings;
pub mod markup;
pub mod model_family;
pub mod neutral;
pub mod notice_cost_timing;
pub mod number_text;
pub mod private_permissions;
#[cfg(any(test, feature = "test-support", feature = "context-db-timing"))]
pub mod search_write_timing;
/// One module process serves a store pair at a time.
pub mod serving_lock;
pub mod snapshot_paths;
pub mod spoken;
pub mod sqlite_checkpoint;
pub mod storage_name;
pub mod storage_paths;
pub mod storage_values;
pub mod strict_json;
pub mod synapse_catalog;
#[cfg(any(test, feature = "test-support"))]
pub mod test_log;
pub mod thread_protection;
pub mod tls;
pub mod tokens;
pub mod tool_output;
pub mod tool_timing;
pub mod wall_clock;
#[cfg(windows)]
pub mod windows_file;
pub mod write_lock_timing;

/// Magic Context's module id, as runners and core name it.
pub const MODULE_ID: &str = "magic-context";
