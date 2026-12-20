use std::sync::Arc;

use cortexkit_role_tool_display::{schema, DisplayKind, DisplayLimits, WriteReply};
use tokio::sync::mpsc;

use super::{
    budget,
    discovery::Discovery,
    wire::{Description, Request, SendCheck, Wire, IO_TIMEOUT},
    Body, CallState, Observation, Work,
};
use crate::tool_views::ToolView;

pub(super) async fn drain(
    mut queue: mpsc::Receiver<Work>,
    discovery: Arc<Discovery>,
    wire: Arc<dyn Wire>,
) {
    let sender = Sender { discovery, wire };
    while let Some(work) = queue.recv().await {
        sender.deliver(work).await;
    }
}

struct Sender {
    discovery: Arc<Discovery>,
    wire: Arc<dyn Wire>,
}

impl Sender {
    async fn deliver(&self, work: Work) {
        let (call, is_start) = match &work {
            Work::Start(call) => (Arc::clone(call), true),
            Work::Final(call, _) => (Arc::clone(call), false),
        };
        if !call.live(is_start) {
            return;
        }
        let Some((observation, limits)) = self.describe(&call, is_start).await else {
            return;
        };
        let schema = call.tool.record_schema();
        match work {
            Work::Start(_) => {
                let Some(body) = call
                    .start
                    .get()
                    .cloned()
                    .filter(|body| schema::validate_start(body, &schema).is_ok())
                else {
                    return;
                };
                let write = call.write(DisplayKind::Start, body);
                if let Some(frame) = budget::frame(&write, &limits) {
                    self.write(&call, &observation, frame, true).await;
                }
            }
            Work::Final(_, facts) => {
                let Some((mut record, detail)) = (facts.0)() else {
                    return;
                };
                // A start may have reached the server even when its reply was
                // lost. A final record must preserve every possible start fact.
                if !preserve_start(call.start.get(), &mut record)
                    || schema::validate_record(&record, &schema).is_err()
                {
                    return;
                }
                let write = call.write(DisplayKind::Record, record);
                let Some(frame) = budget::frame(&write, &limits) else {
                    return;
                };
                if !self.write(&call, &observation, frame, false).await {
                    return;
                }
                if let Some(detail) = detail {
                    let mut write = call.write(DisplayKind::Detail, Body::new());
                    let Some(max_bytes) = budget::detail_budget(&write, &limits) else {
                        return;
                    };
                    let Some(body) =
                        budget::cut_detail(&detail, call.tool == ToolView::Search, max_bytes)
                    else {
                        return;
                    };
                    write.body = body;
                    if let Some(frame) = budget::frame(&write, &limits) {
                        self.write(&call, &observation, frame, false).await;
                    }
                }
            }
        }
    }

    async fn describe(
        &self,
        call: &Arc<CallState>,
        start: bool,
    ) -> Option<(Observation, DisplayLimits)> {
        let body = serde_jcs::to_vec(&Request {
            name: cortexkit_role_tool_provider::ops::ROLE_DESCRIBE,
            arguments: Body::new(),
        })
        .ok()?;
        let observation = self.discovery.refresh(self.wire.as_ref()).await?;
        if !observation.belongs_to(&call.generation) {
            return None;
        }
        let reply = self.call(call, &observation, body, start).await?;
        let Description { tool_display } = serde_json::from_slice(&reply).ok()?;
        tool_display.validate().ok()?;
        Some((observation, tool_display))
    }

    async fn write(
        &self,
        call: &Arc<CallState>,
        described: &Observation,
        frame: Vec<u8>,
        start: bool,
    ) -> bool {
        if !described.is_current() || !call.live(start) {
            return false;
        }
        // A bound route can outlive catalog eligibility. Refresh after
        // describe and before each kind, not only when opening a route.
        let Some(current) = self.discovery.refresh(self.wire.as_ref()).await else {
            return false;
        };
        if !current.same_generation(described) || current.target != described.target {
            return false;
        }
        self.call(call, &current, frame, start)
            .await
            .is_some_and(|reply| serde_json::from_slice::<WriteReply>(&reply).is_ok())
    }

    async fn call(
        &self,
        call: &Arc<CallState>,
        observation: &Observation,
        frame: Vec<u8>,
        start: bool,
    ) -> Option<Vec<u8>> {
        if !call.live(start) || !observation.belongs_to(&call.generation) {
            return None;
        }
        let call = Arc::clone(call);
        let generation = observation.clone();
        let admit: SendCheck =
            Box::new(move || generation.belongs_to(&call.generation) && call.live(start));
        tokio::time::timeout(
            IO_TIMEOUT,
            self.wire.call(&observation.target, frame, admit),
        )
        .await
        .ok()?
    }
}

fn preserve_start(start: Option<&Body>, record: &mut Body) -> bool {
    for (field, value) in start.into_iter().flatten() {
        if record.entry(field.clone()).or_insert_with(|| value.clone()) != value {
            return false;
        }
    }
    true
}
