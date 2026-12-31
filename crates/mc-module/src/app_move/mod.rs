//! Move a standalone plugin's old store while its apps are offline.

mod account;
mod chat_notes;
mod chats;
mod cleanup;
mod engine;
mod listing;
mod operations;
mod personal;
mod projects;
mod replacement;
mod settings;
mod source;
mod state;
mod units;
mod unmanaged;
mod wire;

#[cfg(test)]
mod tests;

use cortexkit_role_compaction::wire::Refusal;

pub(crate) use engine::Engine;
pub(crate) use unmanaged::{lookup_root, UnmanagedRoot};
pub(crate) const SERVICE_ID: &str = "mc-app-move/v1";
pub(crate) const OPS: [&str; 8] = wire::OPS;

fn busy() -> Refusal {
    Refusal::new("busy", "The database is busy. Try again shortly.", None)
}

fn internal(error: impl std::fmt::Display) -> Refusal {
    tracing::warn!(%error, "ck-mc: the offline move could not proceed");
    Refusal::new("internal", "The move could not continue.", None)
}

fn database(error: rusqlite::Error) -> Refusal {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => busy(),
        _ => internal(error),
    }
}
