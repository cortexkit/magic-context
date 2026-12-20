use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use cortexkit_role_tool_display::TOOL_DISPLAY_CAPABILITY;
use subc_client_rs::CatalogEntry;
use subc_control::RouteTargetPin;
use subc_protocol::{peer::CallerAttestation, peer::CallerClaim, Principal};

use super::wire::{Wire, IO_TIMEOUT};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) module_id: String,
    pub(super) pin: RouteTargetPin,
}

fn resolve(entries: Vec<CatalogEntry>) -> Option<Target> {
    let mut declarers = entries.into_iter().filter(|entry| {
        entry.capabilities.as_ref().is_some_and(|claims| {
            claims
                .provides
                .iter()
                .any(|name| name == TOOL_DISPLAY_CAPABILITY)
        })
    });
    let entry = declarers.next()?;
    // Count declarers before considering readiness or pins. A warming second
    // provider makes the previously serving provider ambiguous too.
    if declarers.next().is_some() || !entry.ready || !entry.is_running() {
        return None;
    }
    Some(Target {
        module_id: entry.module_id,
        pin: RouteTargetPin {
            incarnation: entry.incarnation?,
            spawn: entry.spawn?,
        },
    })
    .filter(|target| !target.module_id.is_empty() && !target.pin.incarnation.is_empty())
}

#[derive(Clone, Default)]
pub(super) struct Generation(Arc<AtomicBool>);

impl Generation {
    fn revoke(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(super) fn is_current(&self) -> bool {
        !self.0.load(Ordering::Acquire)
    }

    fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && self.is_current()
    }
}

#[derive(Clone)]
pub(crate) struct Observation {
    pub(super) target: Target,
    generation: Generation,
}

impl Observation {
    pub(super) fn belongs_to(&self, generation: &Generation) -> bool {
        self.generation.matches(generation)
    }

    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        self.belongs_to(&other.generation)
    }

    pub(crate) fn authorizes(
        &self,
        principal: Option<&Principal>,
        caller: Option<&CallerAttestation>,
    ) -> bool {
        self.generation.is_current()
            && matches!(principal, Some(Principal::Reserved { module_id }) if *module_id == self.target.module_id)
            && caller.is_some_and(|caller| {
                caller.claim == CallerClaim::Own
                    && caller.incarnation == self.target.pin.incarnation
                    && caller.spawn == self.target.pin.spawn
            })
    }

    pub(super) fn is_current(&self) -> bool {
        self.generation.is_current()
    }
}

#[derive(Default)]
struct State {
    issued: u64,
    published: u64,
    generation: Generation,
    target: Option<Target>,
    closed: bool,
}

#[derive(Default)]
pub(super) struct Discovery(Mutex<State>);

impl Discovery {
    pub(super) fn snapshot(&self) -> Option<Generation> {
        let state = self.0.try_lock().ok()?;
        (!state.closed).then(|| state.generation.clone())
    }

    pub(super) async fn refresh(&self, wire: &dyn Wire) -> Option<Observation> {
        let ticket = {
            let mut state = self.0.lock().expect("display discovery");
            if state.closed {
                return None;
            }
            state.issued = state.issued.checked_add(1)?;
            state.issued
        };
        let target = tokio::time::timeout(IO_TIMEOUT, wire.catalog())
            .await
            .ok()
            .flatten()
            .and_then(resolve);
        let mut state = self.0.lock().expect("display discovery");
        if state.closed || ticket <= state.published {
            // A slow lookup cannot revive an earlier target or undo a newer
            // lookup's fail-closed result.
            return None;
        }
        state.published = ticket;
        if target.is_none() || (state.target.is_some() && state.target != target) {
            state.generation.revoke();
            state.generation = Generation::default();
        }
        // A generation can acquire its first target lazily but cannot change
        // targets. Even a temporary gap revokes work queued for that target.
        state.target = target.clone();
        Some(Observation {
            target: target?,
            generation: state.generation.clone(),
        })
    }

    pub(super) fn invalidate(&self) {
        let mut state = self.0.lock().expect("display discovery");
        state.generation.revoke();
        state.generation = Generation::default();
        state.target = None;
        // A lookup issued on the old connection cannot publish after resume.
        state.published = state.issued;
    }

    pub(super) fn close(&self) {
        let mut state = self.0.lock().expect("display discovery");
        state.closed = true;
        state.generation.revoke();
    }
}
