//! Boundaries that differ when the app, not an agent, owns the chat.

use cortexkit_role_compaction::read::SessionRef;
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

#[cfg(test)]
mod guard_tests;
pub(crate) mod projects;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) const OWNER_WAY_MISSING: &str = "owner_way_missing";

pub(crate) fn setup_required() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        "setup_required",
        "Set up this personal chat in the app first.",
    )
}

/// A provider cannot register a child under another module's personal scope.
/// Keep one admission decision for jobs belonging to a chat or a project.
pub(crate) fn background_way(personal: bool) -> Result<(), &'static str> {
    if personal {
        Err(OWNER_WAY_MISSING)
    } else {
        Ok(())
    }
}

pub(crate) fn report_scope_change(key: &SessionRef) {
    static REPORTED: LazyLock<Mutex<HashSet<SessionRef>>> = LazyLock::new(Mutex::default);
    if REPORTED
        .lock()
        .expect("scope change reports")
        .insert(key.clone())
    {
        tracing::error!(runner = %key.runner, harness = %key.harness, session = %key.session,
            "ck-mc: the chat's scope changed between personal and managed; using the current stamp");
    }
}
