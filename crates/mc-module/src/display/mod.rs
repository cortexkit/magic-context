//! Bounded, best-effort delivery of factual tool display data. The transport
//! admits calls; the engine owns only display liveness and delivery.

mod budget;
mod discovery;
pub(crate) mod manifests;
mod routes;
mod sender;
mod wire;

#[cfg(test)]
pub(crate) mod tests;

use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc, OnceLock,
};

use cortexkit_role_tool_display::{DisplayKind, DisplayWrite};
use serde::Serialize;
use serde_json::{Map, Value};
use subc_client_rs::RouteHandle;
use subc_protocol::{
    tool_call::{validate_call_key, validate_schema_pin},
    Principal,
};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    tool_facts::Facts,
    tool_views::{record::ExpandSelector, ToolView},
    transport::SubcRunnerClient,
};

pub(crate) use discovery::Observation;
pub(crate) use routes::RouteLease;

use self::{
    discovery::{Discovery, Generation},
    routes::Routes,
    sender::drain,
    wire::Wire,
};

const QUEUE_CAPACITY: usize = 16;
type Body = Map<String, Value>;

/// Owns the sole sender task; constructing the engine does not open a route.
pub(crate) struct Engine {
    queue: mpsc::Sender<Work>,
    routes: Routes,
    discovery: Arc<Discovery>,
    wire: Arc<dyn Wire>,
    sender: JoinHandle<()>,
}

impl Engine {
    pub(crate) fn start(client: Arc<SubcRunnerClient>) -> Self {
        Self::with_wire(client, QUEUE_CAPACITY)
    }

    fn with_wire(wire: Arc<dyn Wire>, capacity: usize) -> Self {
        let (queue, receiver) = mpsc::channel(capacity);
        let discovery = Arc::new(Discovery::default());
        let sender = tokio::spawn(drain(receiver, Arc::clone(&discovery), Arc::clone(&wire)));
        Self {
            queue,
            routes: Routes::default(),
            discovery,
            wire,
            sender,
        }
    }

    /// Call for every bind, including channels not eligible for display.
    pub(crate) fn rebind(&self, handle: RouteHandle, eligible: bool) {
        self.routes.rebind(handle, eligible);
    }

    pub(crate) fn bound(&self, handle: RouteHandle) {
        self.routes.bound(handle);
    }

    pub(crate) fn gone(&self, handle: RouteHandle) {
        self.routes.gone(handle);
    }

    pub(crate) fn resumed(&self) {
        self.routes.invalidate();
        self.discovery.invalidate();
    }

    pub(crate) fn shutdown(&self) {
        self.discovery.close();
        self.routes.invalidate();
        self.sender.abort();
    }

    pub(crate) fn route(&self, handle: RouteHandle) -> Option<RouteLease> {
        self.routes.lease(handle)
    }

    /// Not a grant. The caller must also prove the route's surface, role,
    /// and liveness and compare the attestation with this fresh observation.
    pub(crate) async fn display_provider(&self) -> Option<Observation> {
        self.discovery.refresh(self.wire.as_ref()).await
    }

    /// Only call after admitting an eligible direct tool call and checking its
    /// served view pin. The cancellation check must own only a request token.
    pub(crate) fn begin(
        &self,
        route: RouteHandle,
        identity: CallIdentity,
        tool: ToolView,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Option<Call> {
        let route = self.route(route)?;
        let generation = self.discovery.snapshot()?;
        if cancelled() {
            return None;
        }
        let state = Arc::new(CallState {
            route,
            identity,
            tool,
            start: OnceLock::new(),
            generation,
            phase: AtomicU8::new(Phase::Running as u8),
            cancelled: Box::new(cancelled),
        });
        Some(Call {
            queue: self.queue.downgrade(),
            state: Some(state),
        })
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) struct CallIdentity {
    runner: Principal,
    key: String,
    pin: String,
}

impl CallIdentity {
    pub(crate) fn new(runner: Principal, key: &str, pin: &str) -> Option<Self> {
        if !matches!(&runner, Principal::Reserved { module_id } if !module_id.is_empty()) {
            return None;
        }
        validate_call_key(key).ok()?;
        validate_schema_pin(pin).ok()?;
        Some(Self {
            runner,
            key: key.to_owned(),
            pin: pin.to_owned(),
        })
    }
}

enum Phase {
    Running,
    Finished,
    Abandoned,
}

struct CallState {
    route: RouteLease,
    generation: Generation,
    identity: CallIdentity,
    tool: ToolView,
    start: OnceLock<Body>,
    phase: AtomicU8,
    cancelled: Box<dyn Fn() -> bool + Send + Sync>,
}

impl CallState {
    fn live(&self, start: bool) -> bool {
        let expected = if start {
            Phase::Running
        } else {
            Phase::Finished
        };
        self.generation.is_current()
            && self.route.is_live()
            && !(self.cancelled)()
            && self.phase.load(Ordering::Acquire) == expected as u8
    }

    fn write(&self, kind: DisplayKind, body: Body) -> DisplayWrite {
        DisplayWrite::new(
            self.identity.runner.clone(),
            &self.identity.key,
            kind,
            &self.identity.pin,
            body,
        )
    }
}

pub(crate) struct Call {
    queue: mpsc::WeakSender<Work>,
    state: Option<Arc<CallState>>,
}

impl Call {
    /// Attempt a start once, at the first history read. The selector comes
    /// from that execution, not from separately interpreting the input.
    pub(crate) fn start(&self, selector: ExpandSelector) {
        let Some(state) = self
            .state
            .as_ref()
            .filter(|state| state.tool == ToolView::Expand && state.live(true))
        else {
            return;
        };
        if let Some(body) = object(selector).filter(|body| !body.is_empty()) {
            if state.start.set(body).is_ok() {
                if let Some(queue) = self.queue.upgrade() {
                    let _ = queue.try_send(Work::Start(Arc::clone(state)));
                }
            }
        }
    }

    pub(crate) fn end(&self) {
        if let Some(state) = &self.state {
            state.phase.store(Phase::Finished as u8, Ordering::Release);
        }
    }

    /// End the running phase even when no record can be enqueued. The sender
    /// only receives owned observations, never a session or store handle.
    pub(crate) fn finish(mut self, facts: Option<FinalFacts>) {
        let state = self.state.take().expect("active display call");
        state.phase.store(Phase::Finished as u8, Ordering::Release);
        if let (Some(queue), Some(facts)) = (self.queue.upgrade(), facts) {
            if state.live(false) {
                let _ = queue.try_send(Work::Final(state, facts));
            }
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if let Some(state) = &self.state {
            state.phase.store(Phase::Abandoned as u8, Ordering::Release);
        }
    }
}

/// Only already-bounded producer facts cross the handoff. Defer conversion to
/// JSON, validation, and byte budgeting until the sender takes the work.
type EncodeFacts = Box<dyn FnOnce() -> Option<(Body, Option<Body>)> + Send>;

pub(crate) struct FinalFacts(EncodeFacts);

impl FinalFacts {
    pub(crate) fn from_collector(facts: crate::tool_facts::Collector, ms: i64) -> Option<Self> {
        use crate::tool_facts::{context::ContextFacts, items::ItemObservation};

        Some(match (facts.context, facts.items) {
            (Some(ContextFacts::Reduce(observed)), None) => Self::new(observed.facts, ms),
            (Some(ContextFacts::Keep(facts)), None) => Self::new(facts, ms),
            (Some(ContextFacts::Expand(facts)), None) => Self::new(facts, ms),
            (None, Some(ItemObservation::Memory(action, page))) => {
                Self::new(page.memory(action), ms)
            }
            (None, Some(ItemObservation::Note(action, page))) => Self::new(page.note(action), ms),
            (None, Some(ItemObservation::Search(facts))) => Self::new(facts, ms),
            _ => return None,
        })
    }
    pub(crate) fn new<A, F, D>(facts: Facts<A, F, D>, duration_ms: i64) -> Self
    where
        A: Serialize + Send + 'static,
        F: Serialize + Send + 'static,
        D: Serialize + Send + 'static,
    {
        Self(Box::new(move || {
            let (record, detail) = facts.into_record(duration_ms);
            Some((object(record)?, detail.and_then(object)))
        }))
    }
}

fn object(value: impl Serialize) -> Option<Body> {
    match serde_json::to_value(value).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

enum Work {
    Start(Arc<CallState>),
    Final(Arc<CallState>, FinalFacts),
}
