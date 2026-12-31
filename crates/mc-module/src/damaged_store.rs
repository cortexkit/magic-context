//! The health and refusal reported while an own store cannot be opened.

pub use mc_db::startup_error::{Damage, Sign, StartupError, StoreFile};
use subc_client_rs::{HealthReport, HealthStatus};

/// Answers every call. Not `store_unavailable`, which callers may repeat:
/// this passes only when a person restores the file.
pub const REFUSAL: &str = "store_damaged";
const CONTEXT_SUMMARY: &str = "Magic Context can't go on with any chat, because its database with memories, notes and summaries is damaged. If you have no backup, send a report. To choose a backup, run `ck restore`.";
const SESSIONS_SUMMARY: &str = "Magic Context can't go on with any chat, because one of its databases is damaged. If you have no backup, send a report. To choose a backup, run `ck restore`.";

pub(crate) fn summary(damage: Damage) -> &'static str {
    match damage.store {
        StoreFile::Context => CONTEXT_SUMMARY,
        StoreFile::Sessions => SESSIONS_SUMMARY,
    }
}

pub(crate) fn health(damage: Damage) -> HealthReport {
    HealthReport {
        status: HealthStatus::Failing,
        detail: Some(damage.to_string()),
        summary: Some(summary(damage).into()),
        ..HealthReport::ok()
    }
}
