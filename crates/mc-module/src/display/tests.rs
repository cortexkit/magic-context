use std::{
    cell::Cell,
    future::Future,
    pin::pin,
    sync::atomic::AtomicBool,
    task::{Context, Poll, Waker},
};

use cortexkit_role_tool_display::{canonical_body, DisplayLimits, TOOL_DISPLAY_CAPABILITY};
use serde_json::json;
use subc_client_rs::{async_trait, CatalogEntry};
use subc_control::RouteTargetPin;
use subc_protocol::{
    manifest::CapabilityDeclarations,
    peer::{CallerAttestation, CallerClaim, CallerOrigin},
    RouteTarget,
};
use tokio::sync::oneshot;

use crate::tool_views::{
    detail::{ItemDetail, NoteItem},
    read::NoteFacts,
    record::{Effect, Expand, ExpandPage, Note, Outcome},
    summary::{ExpandAction, NoteAction},
};

use super::{
    discovery::Target,
    wire::{guarded_send, pinned_route, SendCheck},
    *,
};

pub(crate) const SERVER: &str = "display-provider";
const DAEMON: &str = "incarnation-a";

#[test]
fn guarded_send_rechecks_liveness_before_resuming_a_parked_operation() {
    for remains_live in [true, false] {
        let live = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&live);
        let sent = Cell::new(false);
        let (resume, parked) = oneshot::channel::<()>();
        let mut operation = pin!(guarded_send(
            Box::new(move || check.load(Ordering::Acquire)),
            async {
                parked.await.unwrap();
                sent.set(true);
                "answer"
            },
        ));
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(operation.as_mut().poll(&mut context), Poll::Pending);
        assert!(!sent.get());

        live.store(remains_live, Ordering::Release);
        resume.send(()).unwrap();
        assert_eq!(
            operation.as_mut().poll(&mut context),
            Poll::Ready(remains_live.then_some("answer")),
        );
        assert_eq!(sent.get(), remains_live);
    }
}

pub(crate) fn provider(name: &str, spawn: u64) -> CatalogEntry {
    let mut entry = CatalogEntry::new(name, vec![], vec![]);
    entry.capabilities = Some(CapabilityDeclarations {
        provides: vec![TOOL_DISPLAY_CAPABILITY.into()],
        requires: vec![],
        must_never_reach: vec![],
    });
    entry.incarnation = Some(DAEMON.into());
    entry.spawn = Some(spawn);
    entry
}

fn target(spawn: u64) -> Target {
    Target {
        module_id: SERVER.into(),
        pin: RouteTargetPin {
            incarnation: DAEMON.into(),
            spawn,
        },
    }
}

pub(crate) fn principal(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

pub(crate) fn attestation(spawn: u64, claim: CallerClaim) -> CallerAttestation {
    CallerAttestation::new(
        DAEMON,
        spawn,
        1,
        claim,
        true,
        CallerOrigin::Release,
        "approved",
    )
    .unwrap()
}

fn limits(start: bool, record: u64, detail: u64) -> DisplayLimits {
    let mut limits = DisplayLimits::new(record, detail, 0, 0);
    limits.start = start;
    limits
}

pub(crate) enum Event {
    Catalog(oneshot::Sender<Option<Vec<CatalogEntry>>>),
    Call(WireCall),
}

pub(crate) struct WireCall {
    target: Target,
    pub(crate) json: Value,
    reply: oneshot::Sender<Option<Vec<u8>>>,
    admitted: oneshot::Receiver<bool>,
}

impl WireCall {
    pub(crate) async fn respond(self, reply: Option<Value>) -> bool {
        self.reply
            .send(reply.map(|value| serde_json::to_vec(&value).unwrap()))
            .unwrap();
        self.admitted.await.unwrap()
    }
}

struct Controlled(mpsc::UnboundedSender<Event>);

pub(crate) fn recording() -> (Arc<Engine>, mpsc::UnboundedReceiver<Event>) {
    let (tx, events) = mpsc::unbounded_channel();
    (
        Arc::new(Engine::with_wire(Arc::new(Controlled(tx)), QUEUE_CAPACITY)),
        events,
    )
}

#[async_trait]
impl Wire for Controlled {
    async fn catalog(&self) -> Option<Vec<CatalogEntry>> {
        let (reply, result) = oneshot::channel();
        self.0.send(Event::Catalog(reply)).ok()?;
        result.await.ok()?
    }

    async fn call(&self, target: &Target, body: Vec<u8>, admit: SendCheck) -> Option<Vec<u8>> {
        let (reply, result) = oneshot::channel();
        let (admitted, decision) = oneshot::channel();
        self.0
            .send(Event::Call(WireCall {
                target: target.clone(),
                json: serde_json::from_slice(&body).unwrap(),
                reply,
                admitted: decision,
            }))
            .ok()?;
        let result = result.await.ok()?;
        let live = admit();
        admitted.send(live).ok()?;
        result.filter(|_| live)
    }
}

struct Fixture {
    engine: Engine,
    events: mpsc::UnboundedReceiver<Event>,
    route: RouteHandle,
    cancelled: Arc<AtomicBool>,
}

impl Fixture {
    fn new(capacity: usize) -> Self {
        let (tx, events) = mpsc::unbounded_channel();
        let engine = Engine::with_wire(Arc::new(Controlled(tx)), capacity);
        let route = RouteHandle::detached(12, 1);
        engine.rebind(route, true);
        engine.bound(route);
        Self {
            engine,
            events,
            route,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn begin(&self, key: &str, tool: ToolView, start: Option<ExpandSelector>) -> Call {
        let cancelled = self.cancelled.clone();
        let call = self
            .engine
            .begin(
                self.route,
                CallIdentity::new(principal("runner"), key, "tp1-pin").unwrap(),
                tool,
                move || cancelled.load(Ordering::Acquire),
            )
            .unwrap();
        if let Some(start) = start {
            call.start(start);
        }
        call
    }

    async fn event(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
        tokio::time::timeout(wire::IO_TIMEOUT * 2, events.recv())
            .await
            .expect("expected a wire event")
            .unwrap()
    }

    async fn catalog_event(
        events: &mut mpsc::UnboundedReceiver<Event>,
    ) -> oneshot::Sender<Option<Vec<CatalogEntry>>> {
        match Self::event(events).await {
            Event::Catalog(reply) => reply,
            Event::Call(call) => {
                panic!("expected a fresh catalog lookup, got {}", call.json["name"])
            }
        }
    }

    async fn catalog(&mut self, spawn: u64) {
        Self::catalog_event(&mut self.events)
            .await
            .send(Some(vec![provider(SERVER, spawn)]))
            .unwrap();
    }

    async fn call(&mut self, spawn: u64, name: &str) -> WireCall {
        let Event::Call(call) = Self::event(&mut self.events).await else {
            panic!("expected {name}, got catalog lookup")
        };
        assert_eq!(call.target, target(spawn));
        assert_eq!(call.json["name"], name);
        call
    }

    async fn describe(&mut self, spawn: u64, limits: DisplayLimits) {
        self.catalog(spawn).await;
        let describe = self.call(spawn, "role.describe").await;
        assert_eq!(
            describe.json,
            json!({"name": "role.describe", "arguments": {}})
        );
        assert!(
            describe
                .respond(Some(json!({"tool_display": limits, "another_role": {}})))
                .await
        );
    }

    async fn write(&mut self, spawn: u64, kind: &str, key: &str) -> WireCall {
        self.catalog(spawn).await;
        let write = self.call(spawn, "display.write").await;
        let args = &write.json["arguments"];
        assert_eq!(args["kind"], kind);
        assert_eq!(args["call_key"], key);
        assert_eq!(args["schema_pin"], "tp1-pin");
        assert_eq!(args["runner"], json!(principal("runner")));
        write
    }

    async fn prove_next_final(&mut self, spawn: u64, key: &str) {
        self.describe(spawn, limits(true, 1024, 1024)).await;
        assert!(
            self.write(spawn, "record", key)
                .await
                .respond(stored())
                .await
        );
    }
}

fn stored() -> Option<Value> {
    Some(json!({"result": "stored"}))
}

#[tokio::test]
async fn resume_discards_an_in_flight_catalog_observation() {
    let (engine, mut events) = recording();
    let (previous, ()) = tokio::join!(engine.display_provider(), async {
        let reply = Fixture::catalog_event(&mut events).await;
        engine.resumed();
        reply.send(Some(vec![provider(SERVER, 1)])).unwrap();
    });
    assert!(
        previous.is_none(),
        "a lookup issued before resume published on the new connection"
    );

    let (current, ()) = tokio::join!(engine.display_provider(), async {
        Fixture::catalog_event(&mut events)
            .await
            .send(Some(vec![provider(SERVER, 2)]))
            .unwrap();
    });
    assert!(current.unwrap().authorizes(
        Some(&principal(SERVER)),
        Some(&attestation(2, CallerClaim::Own))
    ));
}

fn selector() -> ExpandSelector {
    ExpandSelector {
        tag: Some(41),
        ..Default::default()
    }
}

fn expand(outcome: Outcome) -> FinalFacts {
    let error = matches!(outcome, Outcome::Error);
    FinalFacts::new(
        Facts::new(
            outcome,
            (!error).then_some(ExpandAction::Expand),
            Some(Effect::None),
            (!error).then_some(1),
            Expand {
                selector: ExpandSelector::default(),
                page: ExpandPage::default(),
            },
            None::<()>,
        ),
        17,
    )
}

fn notes() -> FinalFacts {
    FinalFacts::new(
        Facts::new(
            Outcome::Success,
            Some(NoteAction::Read),
            Some(Effect::None),
            Some(2),
            Note::default(),
            Some(ItemDetail {
                items: vec![
                    NoteItem {
                        id: "1".into(),
                        facts: NoteFacts::default(),
                        age: None,
                    },
                    NoteItem {
                        id: "2".into(),
                        facts: NoteFacts::default(),
                        age: Some("é".repeat(60)),
                    },
                ],
                cut: None,
            }),
        ),
        9,
    )
}

#[tokio::test]
async fn lifecycle_is_lazy_and_binding_uses_full_handle() {
    // The production constructor owns the same lazy worker. No connection file
    // is opened unless the worker or a view read starts discovery.
    let engine = Engine::start(Arc::new(SubcRunnerClient::new(
        "unused".into(),
        Arc::new(crate::child_scopes::ChildScopes::new(crate::MODULE_ID)),
    )));
    assert_eq!(engine.queue.capacity(), QUEUE_CAPACITY);
    let a = RouteHandle::detached(1, 1);
    let b = RouteHandle::detached(1, 2);
    engine.rebind(a, true);
    assert!(engine.route(a).is_none());
    engine.bound(a);
    let lease = engine.route(a).unwrap();
    engine.rebind(b, true);
    assert!(!lease.is_live());
    engine.bound(a);
    assert!(engine.route(b).is_none());
    engine.bound(b);
    engine.gone(a);
    assert!(engine.route(b).unwrap().is_live());
    engine.resumed();
    assert!(engine.route(b).is_none());
    assert!(CallIdentity::new(principal("runner"), "not valid", "tp1-pin").is_none());
    assert!(CallIdentity::new(Principal::Unverified, "key", "tp1-pin").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_sent_start_is_followed_by_the_same_selector_in_an_error_record() {
    let mut f = Fixture::new(2);
    assert!(f.events.try_recv().is_err());
    let call = f.begin("slow", ToolView::Expand, Some(selector()));
    f.describe(1, limits(true, 200, 200)).await;
    let start = f.write(1, "start", "slow").await;
    assert_eq!(start.json["arguments"]["body"], json!({"tag": 41}));
    assert!(start.respond(stored()).await);
    call.finish(Some(expand(Outcome::Error)));
    f.describe(1, limits(true, 200, 200)).await;
    let end = f.write(1, "record", "slow").await;
    assert_eq!(
        end.json["arguments"]["body"],
        json!({ "tag": 41, "durationMs": 17, "outcome": "error", "effect": "none" })
    );
    assert!(end.respond(stored()).await);
}

#[tokio::test(start_paused = true)]
async fn finishing_at_the_wire_boundary_suppresses_start_but_not_final() {
    let mut f = Fixture::new(2);
    let call = f.begin("finishes", ToolView::Expand, Some(selector()));
    f.describe(1, limits(true, 200, 200)).await;
    let start = f.write(1, "start", "finishes").await;
    call.finish(Some(expand(Outcome::Success)));
    assert!(!start.respond(stored()).await);
    f.prove_next_final(1, "finishes").await;
}

#[tokio::test(start_paused = true)]
async fn no_start_without_advertisement_or_for_an_empty_selector() {
    let mut f = Fixture::new(2);
    let noop = f.begin("empty", ToolView::Expand, Some(ExpandSelector::default()));
    let search = f.begin("search", ToolView::Search, None);
    assert_eq!(f.engine.queue.capacity(), 2);
    let call = f.begin("slow", ToolView::Expand, Some(selector()));
    f.describe(1, limits(false, 200, 200)).await;
    call.finish(Some(expand(Outcome::Success)));
    f.prove_next_final(1, "slow").await;
    drop((noop, search));
}

#[tokio::test(start_paused = true)]
async fn backpressure_drops_work_without_waiting_and_shutdown_revokes_leases() {
    let mut f = Fixture::new(1);
    let slow = f.begin("occupies-sender", ToolView::Expand, Some(selector()));
    let parked = Fixture::catalog_event(&mut f.events).await;
    f.begin("queued", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.begin("must-drop", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    assert_eq!(f.engine.queue.capacity(), 0);
    slow.finish(None);
    parked.send(Some(vec![provider(SERVER, 1)])).unwrap();
    f.prove_next_final(1, "queued").await;
    f.begin("new", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.prove_next_final(1, "new").await;
    let live = f.engine.route(f.route).unwrap();
    let call = f.begin("shutdown", ToolView::Expand, Some(selector()));
    let _parked = Fixture::catalog_event(&mut f.events).await;
    drop(f.engine);
    assert!(!live.is_live());
    call.finish(Some(expand(Outcome::Success)));
    assert!(f.events.recv().await.is_none());
}

async fn observe(f: &mut Fixture, entries: Option<Vec<CatalogEntry>>) -> Option<Observation> {
    let (observed, ()) = tokio::join!(f.engine.display_provider(), async {
        Fixture::catalog_event(&mut f.events)
            .await
            .send(entries)
            .unwrap();
    });
    observed
}

#[tokio::test(start_paused = true)]
async fn ambiguity_loss_replacement_and_failed_refresh_revoke_reads_and_queued_work() {
    let mut warming = provider("second", 3);
    warming.ready = false;
    let mut lost_capability = provider(SERVER, 1);
    lost_capability.capabilities = None;
    let mut unpinned = provider(SERVER, 1);
    unpinned.spawn = None;
    for (entries, new_spawn) in [
        (Some(vec![provider(SERVER, 1), warming]), None),
        (Some(vec![lost_capability]), None),
        (Some(vec![unpinned]), None),
        (Some(vec![]), None),
        (None, None),
        (Some(vec![provider(SERVER, 2)]), Some(2)),
    ] {
        let mut f = Fixture::new(3);
        let principal = principal(SERVER);
        let own = attestation(1, CallerClaim::Own);
        let initial = observe(&mut f, Some(vec![provider(SERVER, 1)]))
            .await
            .unwrap();
        assert!(initial.authorizes(Some(&principal), Some(&own)));
        f.begin("in-flight", ToolView::Expand, None)
            .finish(Some(expand(Outcome::Success)));
        f.describe(1, limits(true, 200, 200)).await;
        let write = f.write(1, "record", "in-flight").await;
        f.begin("stale", ToolView::Expand, None)
            .finish(Some(expand(Outcome::Success)));
        let current = observe(&mut f, entries).await;
        assert!(!initial.authorizes(Some(&principal), Some(&own)));
        match new_spawn {
            None => assert!(current.is_none()),
            Some(spawn) => {
                let current = current.unwrap();
                assert!(!current.same_generation(&initial));
                assert!(!current.authorizes(Some(&principal), Some(&own)));
                assert!(current.authorizes(
                    Some(&principal),
                    Some(&attestation(spawn, CallerClaim::Own))
                ));
            }
        }
        assert!(!write.respond(stored()).await);
        // The original target may even return after a gap; its earlier queued
        // work was revoked, while work admitted now can go to the live target.
        let spawn = new_spawn.unwrap_or(1);
        f.begin("fresh", ToolView::Expand, None)
            .finish(Some(expand(Outcome::Success)));
        let first = Fixture::catalog_event(&mut f.events).await;
        first.send(Some(vec![provider(SERVER, spawn)])).unwrap();
        // Revoked work must not touch the wire again. The next request is the
        // fresh lookup's describe, and only the fresh record may get through.
        let describe = f.call(spawn, "role.describe").await;
        assert!(
            describe
                .respond(Some(json!({"tool_display": limits(true, 200, 200)})))
                .await
        );
        assert!(
            f.write(spawn, "record", "fresh")
                .await
                .respond(stored())
                .await
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_catalog_answer_cannot_reinstate_a_revoked_provider() {
    let mut f = Fixture::new(1);
    let stale = f.engine.display_provider();
    tokio::pin!(stale);
    let earlier = tokio::select! {
        reply = Fixture::catalog_event(&mut f.events) => reply,
        _ = &mut stale => panic!("the first catalog lookup did not wait for a reply"),
    };
    let (newer, ()) = tokio::join!(f.engine.display_provider(), async {
        Fixture::catalog_event(&mut f.events)
            .await
            .send(None)
            .unwrap();
    });
    assert!(newer.is_none());
    earlier.send(Some(vec![provider(SERVER, 1)])).unwrap();
    assert!(stale.await.is_none());
}

#[tokio::test(start_paused = true)]
async fn catalog_identity_alone_never_confers_read_authority() {
    let mut f = Fixture::new(1);
    let initial = observe(&mut f, Some(vec![provider(SERVER, 1)]))
        .await
        .unwrap();
    let current = observe(&mut f, Some(vec![provider(SERVER, 1)]))
        .await
        .unwrap();
    let own = attestation(1, CallerClaim::Own);
    assert!(initial.same_generation(&current));
    assert!(current.authorizes(Some(&principal(SERVER)), Some(&own)));
    assert!(!current.authorizes(Some(&principal(SERVER)), None));
    assert!(!current.authorizes(Some(&principal("another")), Some(&own)));
    assert!(!current.authorizes(
        Some(&principal(SERVER)),
        Some(&attestation(2, CallerClaim::Own))
    ));
    assert!(!current.authorizes(
        Some(&principal(SERVER)),
        Some(&attestation(1, CallerClaim::Brokered))
    ));
}

#[tokio::test(start_paused = true)]
async fn replacement_between_describe_and_write_cannot_inherit_the_served_limits() {
    let mut f = Fixture::new(2);
    f.begin("stale", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.describe(1, limits(true, 200, 200)).await;
    f.catalog(2).await;
    // Admit new work only after the replacement has been observed.
    let observed = observe(&mut f, Some(vec![provider(SERVER, 2)]))
        .await
        .unwrap();
    assert_eq!(observed.target, target(2));
    f.begin("fresh", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.prove_next_final(2, "fresh").await;
}

#[tokio::test(start_paused = true)]
async fn cancelling_losing_reusing_or_resuming_a_route_revokes_delivery_at_the_wire_boundary() {
    for transition in ["cancel", "lost", "reused", "resume"] {
        for start in [false, true] {
            let mut f = Fixture::new(2);
            let call = f.begin("stale", ToolView::Expand, start.then(selector));
            let call = if start {
                Some(call)
            } else {
                call.finish(Some(expand(Outcome::Success)));
                None
            };
            f.describe(1, limits(true, 200, 200)).await;
            let frame = f
                .write(1, if start { "start" } else { "record" }, "stale")
                .await;
            match transition {
                "cancel" => f.cancelled.store(true, Ordering::Release),
                "lost" => f.engine.gone(f.route),
                "reused" => f
                    .engine
                    .rebind(RouteHandle::detached(f.route.channel, 2), false),
                "resume" => f.engine.resumed(),
                _ => unreachable!(),
            }
            assert!(
                !frame.respond(stored()).await,
                "{transition}, start={start}"
            );
            if let Some(call) = call {
                call.finish(Some(expand(Outcome::Success)));
            }
            f.cancelled = Arc::default();
            f.route = RouteHandle::detached(f.route.channel, 3);
            f.engine.rebind(f.route, true);
            f.engine.bound(f.route);
            f.begin("fresh", ToolView::Expand, None)
                .finish(Some(expand(Outcome::Success)));
            f.prove_next_final(1, "fresh").await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn smaller_limits_cut_whole_detail_items_without_touching_record_counts() {
    let mut f = Fixture::new(2);
    f.begin("cut", ToolView::Note, None).finish(Some(notes()));
    let cut = json!({"truncated": true, "omittedItems": 1, "items": [{"id": "1", "facts": {}}]});
    let max = canonical_body(cut.as_object().unwrap()).unwrap().len();
    f.describe(1, limits(false, 128, max as u64)).await;
    let record = f.write(1, "record", "cut").await;
    assert_eq!(record.json["arguments"]["body"]["count"], 2);
    assert!(record.respond(stored()).await);
    let detail = f.write(1, "detail", "cut").await;
    assert_eq!(detail.json["arguments"]["body"], cut);
    assert!(detail.respond(stored()).await);

    f.begin("zero-detail", ToolView::Note, None)
        .finish(Some(notes()));
    f.describe(1, limits(false, 128, 0)).await;
    assert!(
        f.write(1, "record", "zero-detail")
            .await
            .respond(stored())
            .await
    );
    f.begin("after-zero", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.prove_next_final(1, "after-zero").await;
}

#[tokio::test(start_paused = true)]
async fn a_start_can_fit_when_the_final_record_cannot() {
    let mut f = Fixture::new(2);
    let call = f.begin("small", ToolView::Expand, Some(selector()));
    let small = limits(true, 10, 1024);
    f.describe(1, small.clone()).await;
    assert!(f.write(1, "start", "small").await.respond(stored()).await);
    call.finish(Some(expand(Outcome::Error)));
    f.describe(1, small).await;
    f.begin("zero", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.describe(1, limits(true, 0, 0)).await;
    f.begin("fresh", ToolView::Expand, None)
        .finish(Some(expand(Outcome::Success)));
    f.prove_next_final(1, "fresh").await;
}

#[tokio::test(start_paused = true)]
async fn describe_refusals_do_not_write_or_retry() {
    let mut f = Fixture::new(1);
    for reply in [
        Some(json!({"code": "module_warming", "message": "not ready"})),
        None,
    ] {
        f.begin("refused", ToolView::Expand, None)
            .finish(Some(expand(Outcome::Success)));
        f.catalog(1).await;
        assert!(f.call(1, "role.describe").await.respond(reply).await);
        f.begin("fresh", ToolView::Expand, None)
            .finish(Some(expand(Outcome::Success)));
        f.prove_next_final(1, "fresh").await;
    }
}

#[test]
fn pinned_provider_route_never_uses_management_or_route_open_retries() {
    let (route, _, pin, options) = pinned_route(&target(2));
    assert_eq!(
        route,
        RouteTarget::ToolProvider {
            module_id: SERVER.into()
        }
    );
    assert_eq!(pin, target(2).pin);
    assert_eq!(
        options.role_versions.unwrap(),
        [("tool-provider".into(), "v1".into())].into()
    );
    assert_eq!(options.route_retry.max_attempts, 1);
    assert!(options.scope.is_none());
}

#[test]
fn search_detail_cuts_paired_hits_and_utf8_groups_and_keeps_prior_omission_count() {
    let group = json!({"title": "é", "lines": [{"text": "💡"}]});
    let expected =
        json!({"groups": [group], "hits": [{"id": "1"}], "truncated": true, "omittedItems": 11});
    let full = json!({"groups": [group, {"title": "x".repeat(100)}], "hits": [{"id": "1"}, {"id": "2"}],
        "truncated": true, "omittedItems": 10});
    let cap = canonical_body(expected.as_object().unwrap()).unwrap().len();
    assert_eq!(
        Value::Object(budget::cut_detail(full.as_object().unwrap(), true, cap).unwrap()),
        expected
    );
    let shorter = budget::cut_detail(full.as_object().unwrap(), true, cap - 1).unwrap();
    assert_eq!(
        Value::Object(shorter),
        json!({"truncated": true, "omittedItems": 12})
    );
    assert!(budget::cut_detail(full.as_object().unwrap(), true, 0).is_none());
}

#[test]
fn frame_budget_rejects_envelope_and_header_overflow_even_with_a_small_valid_body() {
    let mut write = DisplayWrite::new(
        principal(&"a".repeat(subc_protocol::MAX_DELIVERED_FRAME_LEN)),
        "key",
        DisplayKind::Detail,
        "tp1-pin",
        Body::new(),
    );
    let served = limits(false, 0, 8);
    assert!(cortexkit_role_tool_display::validate_write(&write, &served).is_ok());
    assert!(budget::frame(&write, &served).is_none());
    write.runner = principal("runner");
    assert!(budget::frame(&write, &served).is_some());
}
