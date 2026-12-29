//! Boundaries that differ when the app, not an agent, owns the chat.

use cortexkit_role_compaction::read::SessionRef;
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

#[cfg(test)]
mod guard_tests;
pub(crate) mod projects;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) fn setup_required() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        "setup_required",
        "Set up this personal chat in the app first.",
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Work {
    Summary,
    Stretch,
    SummaryLab,
    ManagedPayerFollow,
    Nightly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Way {
    Agents,
    OwnApp,
    Unavailable,
}

impl Way {
    pub(crate) fn agents(self) -> bool {
        self == Self::Agents
    }

    pub(crate) fn available(self) -> bool {
        self != Self::Unavailable
    }
}

/// A provider cannot register a child under another module's personal scope.
/// Work that cannot run through the app must never fall back to an agent.
pub(crate) fn way(personal: bool, work: Work) -> Way {
    match (personal, work) {
        (false, _) => Way::Agents,
        (true, Work::Summary | Work::Nightly) => Way::OwnApp,
        (true, Work::Stretch | Work::SummaryLab | Work::ManagedPayerFollow) => Way::Unavailable,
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
