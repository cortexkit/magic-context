use super::*;

use cortexkit_role_tool_display::{DisplayLimits, ViewReadCall, ViewReadRequest};
use cortexkit_role_tool_provider::call::SchemaPin;
use subc_client_rs::test_support::ModuleHarness;
use subc_protocol::{peer::RouteBindPeer, FrameType};
use tokio::sync::mpsc;

use crate::{
    context_db::{ContextDb, NoteScope},
    display::tests::{attestation, principal, provider, recording, Event, SERVER},
    memory_context::{ContextAnswer, ProjectContext},
    store::{Durable, SetupScope, Store},
};

#[path = "conformance_tests.rs"]
mod conformance;

const RUNNER: &str = "fixture-runner";
const CHAT: &str = "fixture-chat";
const HOST: &str = "fixture-host";
const PROJECT: &str = "served-project";
const SPAWN: u64 = 12;

#[tokio::test]
async fn review_late_scope_change() {
    let Fixture {
        _dir,
        handler,
        mut events,
        note_id,
    } = Fixture::new();
    let gate = handler.module.journal().gate().clone();
    let large_id = handler
        .module
        .store_db()
        .unwrap()
        .add_session_note(
            &NoteScope {
                harness: HOST.into(),
                session: CHAT.into(),
                project: Some(PROJECT.into()),
            },
            &"a".repeat(256 * 1024),
            None,
            1,
        )
        .unwrap()
        .to_string();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let reader = harness
        .bind_route(own(
            route(38, SERVER, MODULE_LEVEL_HARNESS, "display-views", true),
            SPAWN,
        ))
        .await;
    for (id, hold, release) in [
        (&note_id, true, false),
        (&note_id, true, true),
        (&note_id, false, false),
        (&large_id, true, true),
        (&large_id, false, false),
    ] {
        let corr = harness
            .send_request(reader, named("view.notes", read_args(vec![id.clone()])))
            .await;
        catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
        let Event::Catalog(second) = next_event(&mut events).await else {
            panic!("expected final check")
        };
        if hold {
            assert!(gate.try_hold_erasing(CHAT));
        }
        if release {
            gate.release_erasing(CHAT);
        }
        second.send(Some(vec![provider(SERVER, SPAWN)])).unwrap();
        let reply = harness.read_reply(reader, corr).await;
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        if hold {
            assert_eq!(body["code"], "view_scope_unavailable", "returned {body:?}");
            assert_eq!(reply.header.ty, FrameType::Error);
        } else if id == &large_id {
            assert_eq!(body["code"], "view_read_too_large", "returned {body:?}");
            assert_eq!(reply.header.ty, FrameType::Error);
        } else {
            assert_eq!(reply.header.ty, FrameType::Response);
            assert_eq!(
                body,
                json!({"items":[{"id":note_id,"found":true,"text":"A current session note.","facts":{"status":"active"}}]})
            );
        }
        if hold && !release {
            gate.release_erasing(CHAT);
        }
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn every_terminal_connection_end_closes_display() {
    for end in [
        subc_client_rs::ConnectionEnd::Goodbye,
        subc_client_rs::ConnectionEnd::Closed,
        subc_client_rs::ConnectionEnd::Eof,
        subc_client_rs::ConnectionEnd::Reset,
    ] {
        let Fixture {
            _dir,
            handler,
            mut events,
            ..
        } = Fixture::new();
        let bind = own(
            route(38, SERVER, MODULE_LEVEL_HARNESS, "display-views", true),
            SPAWN,
        );
        handler.on_bind(&bind).await;
        handler.on_bound(&bind.handle).await;
        let engine = handler.display.get().unwrap();
        let lease = engine.route(bind.handle).unwrap();
        handler.on_connection_end(end).await;
        assert!(!lease.is_live());
        assert!(engine.display_provider().await.is_none());
        assert!(
            events.try_recv().is_err(),
            "terminal {end:?} must not start discovery"
        );
    }
}

#[tokio::test]
async fn review_helper_discovery() {
    let pin = pin("ctx_expand", false);
    for discovery in [true, false] {
        for pins in [json!([]), json!([pin, "future-pin"])] {
            let args = json!({"pins":pins});
            let reply = helper_request(named(TOOL_VIEWS, args.clone()), discovery)
                .await
                .unwrap();
            let expected = crate::display::manifests::answer(&args).unwrap();
            assert_eq!(reply, expected);
            if pins.as_array().unwrap().is_empty() {
                assert_eq!(
                    serde_json::from_slice::<Value>(&reply).unwrap(),
                    json!({"views":{}})
                );
            }
        }
        for op in ["view.memories", "view.notes"] {
            let refused = helper_request(named(op, read_args(vec!["1".into()])), discovery)
                .await
                .unwrap_err();
            assert_eq!(refused.code, "display_read_denied");
        }
    }
}

async fn helper_request(bytes: Vec<u8>, discovery: bool) -> Result<Vec<u8>, Refusal> {
    dreamer_tool(
        &bytes,
        &[],
        discovery,
        || panic!("counted discovery as a tool"),
        |_, _| async { panic!("executed tool") },
    )
    .await
}

struct Fixture {
    _dir: tempfile::TempDir,
    handler: Handler,
    events: mpsc::UnboundedReceiver<Event>,
    note_id: String,
}

impl Fixture {
    fn new() -> Self {
        Self::configured(
            |_, _, _, _| {},
            |_, _| {},
            |_| crate::pass::Settings::default().into(),
        )
    }

    fn configured(
        seed: impl FnOnce(&ContextDb, &Store, &SessionRef, &mut Durable),
        runner: impl FnOnce(&mut SubcRunnerClient, &SessionRef),
        config: impl FnOnce(&std::path::Path) -> crate::config::Config,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_owned();
        let db_path = dir.path().join("context.db");
        drop(ContextDb::create_for_tests(&db_path).unwrap());
        let db = ContextDb::open(&db_path).unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let key = SessionRef::new(RUNNER, HOST, CHAT);
        let mut reply: Value = serde_json::from_str(include_str!(
            "../../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
        ))
        .unwrap();
        let mut reply = reply[0]["reply"].take();
        reply["result"]["domain"] = Value::Null;
        let context: ProjectContext = serde_json::from_value(reply["result"].clone()).unwrap();
        let (expected, load) =
            crate::memory_profile::project::prepare(ContextAnswer::Answer(context), Some(PROJECT));
        assert!(load.is_none());
        let mut durable = Durable {
            preset: Some(crate::catalog::Preset::Head.as_str().into()),
            setup_scope: Some(SetupScope {
                project: Some(Project {
                    id: PROJECT.into(),
                    root: root.clone(),
                }),
                workdir: Some(root),
                agent_id: None,
            }),
            ..Durable::default()
        };
        store.keep_memory_context(&key, expected);
        seed(&db, &store, &key, &mut durable);
        store.save(&key, &durable).unwrap();
        let note_id = db
            .add_session_note(
                &NoteScope {
                    harness: HOST.into(),
                    session: CHAT.into(),
                    project: Some(PROJECT.into()),
                },
                "A current session note.",
                None,
                1,
            )
            .unwrap()
            .to_string();
        let entorhinal = Arc::new(codemode_tests::TestEntorhinal::default());
        entorhinal.answer("context.project", reply);
        let mut client = SubcRunnerClient::new(
            dir.path().join("no-daemon"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        );
        client.test_entorhinal = Some(entorhinal);
        runner(&mut client, &key);
        let handler = Handler::new(Module::new(
            client,
            config(dir.path()),
            Some(db),
            Some(store),
        ));
        let (engine, events) = recording();
        assert!(handler.display.set(engine).is_ok());
        Self {
            _dir: dir,
            handler,
            events,
            note_id,
        }
    }
}

fn route(channel: u16, caller: &str, harness: &str, session: &str, role: bool) -> RouteBindRequest {
    let request = RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::ToolProvider {
            module_id: crate::MODULE_ID.into(),
        },
        BindIdentity::new(harness, session),
    )
    .with_principal(principal(caller));
    if role {
        request.with_role_versions([(TOOL_ROLE.0.into(), TOOL_ROLE.1.into())].into())
    } else {
        request
    }
}

fn own(request: RouteBindRequest, spawn: u64) -> RouteBindRequest {
    peer(request, spawn, CallerClaim::Own)
}

fn peer(request: RouteBindRequest, spawn: u64, claim: CallerClaim) -> RouteBindRequest {
    request.with_peer(RouteBindPeer::new().with_caller(Some(attestation(spawn, claim))))
}

fn named(op: &str, args: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"name": op, "arguments": args})).unwrap()
}

fn read_args(ids: Vec<String>) -> Value {
    serde_json::to_value(ViewReadRequest::new(
        ViewReadCall::new(principal(RUNNER), CHAT, "call-1"),
        ids,
    ))
    .unwrap()
}

async fn request(
    harness: &mut ModuleHarness,
    route: RouteHandle,
    body: Vec<u8>,
) -> subc_protocol::Frame {
    let corr = harness.send_request(route, body).await;
    harness.read_reply(route, corr).await
}

async fn next_event(events: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn catalog(
    events: &mut mpsc::UnboundedReceiver<Event>,
    entries: Vec<subc_client_rs::CatalogEntry>,
) {
    let Event::Catalog(reply) = next_event(events).await else {
        panic!("expected a fresh catalog lookup")
    };
    reply.send(Some(entries)).unwrap();
}

fn error(frame: subc_protocol::Frame, code: &str) -> subc_protocol::ErrorBody {
    assert_eq!(frame.header.ty, FrameType::Error, "{frame:?}");
    let body: subc_protocol::ErrorBody = serde_json::from_slice(&frame.body).unwrap();
    assert_eq!(body.code, code, "{body:?}");
    body
}

fn pin(tool: &str, earlier: bool) -> String {
    let report = crate::catalog::pin_report();
    report
        .iter()
        .find_map(|line| {
            let mut fields = line.split(' ');
            let name = fields.next()?;
            let semantics = fields.next()?.parse().ok()?;
            let digest = fields.next()?;
            (name == tool && (fields.next()? == "earlier") == earlier).then(|| {
                SchemaPin::new(tool, digest.to_owned(), semantics)
                    .encode()
                    .unwrap()
            })
        })
        .unwrap()
}

#[tokio::test]
async fn tool_views_is_named_discovery_on_classic_and_program_tool_routes() {
    use subc_protocol::scope::{ParentState, ScopeAttributes};

    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::new();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let known = pin("ctx_note", false);
    let earlier = pin("ctx_expand", true);
    let bytes = named(
        TOOL_VIEWS,
        json!({"pins":[known, "future-pin", earlier, known]}),
    );
    let mut expected = None;
    for (index, (harness_name, session, declared)) in [
        (MODULE_LEVEL_HARNESS, "", false),
        (MODULE_LEVEL_HARNESS, "", true),
        (HOST, CHAT, false),
        (HOST, CHAT, true),
    ]
    .into_iter()
    .enumerate()
    {
        let route = harness
            .bind_route(route(
                10 + index as u16,
                RUNNER,
                harness_name,
                session,
                declared,
            ))
            .await;
        let reply = request(&mut harness, route, bytes.clone()).await;
        assert_eq!(reply.header.ty, FrameType::Response);
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body.as_object().unwrap().len(), 1);
        assert_eq!(body["views"].as_object().unwrap().len(), 3);
        assert_eq!(body["views"][&known]["tool"]["name"], "ctx_note");
        assert_eq!(body["views"][&earlier], "unknown");
        assert_eq!(body["views"]["future-pin"], "unknown");
        let first = expected.get_or_insert_with(|| reply.body.clone());
        assert_eq!(&reply.body, first);
    }

    let agent = ScopeAttributes::new().with_agent_id(Some("fixture-agent".into()));
    let parent = principal("prefrontal");
    let head = route(20, RUNNER, HOST, CHAT, true).with_scope(
        ScopeStamp::new(parent.clone(), "head", 1, ScopeKind::Head)
            .with_owner_authorized(true)
            .with_attributes(agent.clone()),
    );
    harness.bind_route(head).await;
    for (channel, state) in [(21, ParentState::Pending), (22, ParentState::Linked)] {
        let program = route(channel, "basal", "decoy-host", "decoy-chat", false)
            .with_call_mode(CallMode::Codemode)
            .with_scope(
                ScopeStamp::new(parent.clone(), "program", 1, ScopeKind::Ephemeral)
                    .with_parent(Some(ScopeParent::new(parent.clone(), "head", 1)))
                    .with_parent_state(Some(state))
                    .with_attributes(agent.clone().with_run_id(Some("program-run".into()))),
            );
        let program = harness.bind_route(program).await;
        let reply = request(&mut harness, program, bytes.clone()).await;
        if state == ParentState::Linked {
            assert_eq!(reply.header.ty, FrameType::Response);
            assert_eq!(reply.body, *expected.as_ref().unwrap());
            let tool = pinned(
                "ctx_note",
                json!({"action":"dismiss","note_ids":[9999]}),
                Some("program-note"),
                &known,
            );
            let outcome = request(&mut harness, program, serde_json::to_vec(&tool).unwrap()).await;
            assert_eq!(outcome.header.ty, FrameType::Response, "{outcome:?}");
            let reply: Value = serde_json::from_slice(&outcome.body).unwrap();
            assert!(reply["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Error: Note #9999 not found"));
        } else {
            error(reply, "codemode_chat_unavailable");
        }
        error(
            request(
                &mut harness,
                program,
                named("view.notes", read_args(vec!["1".into()])),
            )
            .await,
            "display_read_denied",
        );
    }

    let unbound = harness
        .bind_route(route(23, RUNNER, MODULE_LEVEL_HARNESS, "", false))
        .await;
    let reply = request(&mut harness, unbound, named(TOOL_VIEWS, json!({"pins":[]}))).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&reply.body).unwrap(),
        json!({"views":{}})
    );
    let pins: Vec<_> = (0..64).map(|id| format!("opaque-{id}")).collect();
    let reply = request(
        &mut harness,
        unbound,
        named(TOOL_VIEWS, json!({"pins":pins})),
    )
    .await;
    let reply: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(reply["views"].as_object().unwrap().len(), 64);
    assert!(pins.iter().all(|pin| reply["views"][pin] == "unknown"));
    for (args, field) in [
        (json!({"pins": vec!["x"; 65]}), "pins"),
        (json!({"pins":"x"}), "pins"),
        (json!({"pins":["valid", "\n"]}), "pins[1]"),
        (json!({"pins":[42]}), "pins[0]"),
    ] {
        let refusal = error(
            request(&mut harness, unbound, named(TOOL_VIEWS, args)).await,
            "invalid_request",
        );
        assert_eq!(refusal.detail.unwrap()["field"], field);
    }
    let legacy_envelope =
        serde_json::to_vec(&json!({"method":TOOL_VIEWS,"params":{"pins":[]}})).unwrap();
    error(
        request(&mut harness, unbound, legacy_envelope).await,
        "invalid_params",
    );
    assert!(
        events.try_recv().is_err(),
        "discovery must not query or notify display"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn named_view_reads_compare_live_caller_authority_and_return_the_bare_page() {
    let Fixture {
        _dir,
        handler,
        mut events,
        note_id,
    } = Fixture::new();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let args = read_args(vec!["9999".into(), note_id.clone()]);
    let notes = named("view.notes", args.clone());
    for (channel, identity) in [(30, MODULE_LEVEL_HARNESS), (31, "occipital")] {
        let route = harness
            .bind_route(own(
                route(channel, SERVER, identity, "view-read", true),
                SPAWN,
            ))
            .await;
        let corr = harness.send_request(route, notes.clone()).await;
        for _ in 0..2 {
            catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
        }
        let reply = harness.read_reply(route, corr).await;
        assert_eq!(reply.header.ty, FrameType::Response, "{reply:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&reply.body).unwrap(),
            json!({"items":[
                {"id":"9999","found":false},
                {"id":note_id,"found":true,"text":"A current session note.","facts":{"status":"active"}},
            ]})
        );
    }

    for bind in [
        route(32, SERVER, MODULE_LEVEL_HARNESS, "view-read", true),
        peer(
            route(33, SERVER, MODULE_LEVEL_HARNESS, "view-read", true),
            SPAWN,
            CallerClaim::Relay,
        ),
        own(
            route(34, SERVER, MODULE_LEVEL_HARNESS, "view-read", false),
            SPAWN,
        ),
        own(
            route(35, SERVER, MODULE_LEVEL_HARNESS, "view-read", true),
            SPAWN,
        )
        .with_scope(ScopeStamp::new(
            principal(SERVER),
            "not-unscoped",
            1,
            ScopeKind::Head,
        )),
    ] {
        let route = harness.bind_route(bind).await;
        error(
            request(&mut harness, route, notes.clone()).await,
            "display_read_denied",
        );
    }
    for (channel, caller, spawn) in [(36, "different-reader", SPAWN), (37, SERVER, SPAWN + 1)] {
        let route = harness
            .bind_route(own(
                route(channel, caller, MODULE_LEVEL_HARNESS, "view-read", true),
                spawn,
            ))
            .await;
        let corr = harness.send_request(route, notes.clone()).await;
        catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
        error(harness.read_reply(route, corr).await, "display_read_denied");
    }

    let reader = harness
        .bind_route(own(
            route(38, SERVER, MODULE_LEVEL_HARNESS, "display-views", true),
            SPAWN,
        ))
        .await;
    for (args, field) in [
        (
            {
                let mut extra = args.clone();
                extra["unexpected"] = json!(true);
                extra
            },
            "unexpected",
        ),
        (read_args(vec![]), "ids"),
    ] {
        let corr = harness
            .send_request(reader, named("view.memories", args))
            .await;
        for _ in 0..2 {
            catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
        }
        let refusal = error(harness.read_reply(reader, corr).await, "invalid_params");
        assert_eq!(refusal.detail.unwrap()["field"], field);
    }
    let corr = harness
        .send_request(
            reader,
            named("view.memories", read_args(vec!["9999".into()])),
        )
        .await;
    for _ in 0..2 {
        catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
    }
    let result = harness.read_reply(reader, corr).await;
    assert_eq!(result.header.ty, FrameType::Response);
    assert_eq!(
        serde_json::from_slice::<Value>(&result.body).unwrap(),
        json!({"items":[{"id":"9999","found":false}]})
    );
    let corr = harness.send_request(reader, notes.clone()).await;
    catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
    catalog(&mut events, vec![provider(SERVER, SPAWN + 1)]).await;
    error(
        harness.read_reply(reader, corr).await,
        "display_read_denied",
    );

    let mut management = own(
        route(39, SERVER, MODULE_LEVEL_HARNESS, "view-read", true),
        SPAWN,
    );
    management.target = RouteTarget::ManagementSurface {
        module_id: crate::MODULE_ID.into(),
    };
    let management = harness.bind_route(management).await;
    let refused = request(&mut harness, management, notes).await;
    assert_eq!(refused.header.ty, FrameType::Error);
    assert_ne!(
        serde_json::from_slice::<Value>(&refused.body).unwrap()["code"],
        "display_read_denied"
    );
    for (channel, (role, version)) in [(46, HOOK_ROLE), (47, COMPACTION_ROLE)] {
        let unrelated = harness
            .bind_route(own(
                route(channel, SERVER, "occipital", "display-views", false)
                    .with_role_versions([(role.into(), version.into())].into()),
                SPAWN,
            ))
            .await;
        let known = request(&mut harness, unrelated, named("view.notes", args.clone())).await;
        let unknown = request(
            &mut harness,
            unrelated,
            named("view.unrecognized", args.clone()),
        )
        .await;
        assert_eq!(known.header.ty, FrameType::Error);
        let known: Value = serde_json::from_slice(&known.body).unwrap();
        let unknown: Value = serde_json::from_slice(&unknown.body).unwrap();
        assert_eq!(known["code"], unknown["code"]);
        assert_ne!(known["code"], "display_read_denied");
    }
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

fn pinned(name: &str, arguments: Value, key: Option<&str>, pin: &str) -> Value {
    let mut request = json!({"name":name,"arguments":arguments,"schema_pin":pin});
    if let Some(key) = key {
        request["call_key"] = json!(key);
    }
    request
}

async fn describe(events: &mut mpsc::UnboundedReceiver<Event>) -> crate::display::tests::WireCall {
    catalog(events, vec![provider(SERVER, SPAWN)]).await;
    let Event::Call(describe) = next_event(events).await else {
        panic!("expected a pinned role.describe")
    };
    assert_eq!(
        describe.json,
        json!({"name":"role.describe","arguments":{}})
    );
    describe
}

fn description() -> Value {
    json!({"tool_display":DisplayLimits::new(4096, 4096, 0, 0)})
}

async fn record(events: &mut mpsc::UnboundedReceiver<Event>, key: &str, schema: &str) -> Value {
    assert!(describe(events).await.respond(Some(description())).await);
    write(events, key, schema, "record").await
}

async fn write(
    events: &mut mpsc::UnboundedReceiver<Event>,
    key: &str,
    schema: &str,
    kind: &str,
) -> Value {
    catalog(events, vec![provider(SERVER, SPAWN)]).await;
    let Event::Call(write) = next_event(events).await else {
        panic!("expected a pinned display.write")
    };
    assert_eq!(write.json["name"], "display.write");
    assert_eq!(write.json["arguments"]["call_key"], key);
    assert_eq!(write.json["arguments"]["kind"], kind);
    assert_eq!(write.json["arguments"]["runner"], json!(principal(RUNNER)));
    assert_eq!(write.json["arguments"]["schema_pin"], schema);
    let body = write.json["arguments"]["body"].clone();
    assert!(write.respond(Some(json!({"result":"stored"}))).await);
    body
}

#[tokio::test]
async fn admitted_handler_replies_before_delivery_and_records_typed_outcome_without_caller_text() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::new();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let direct = harness
        .bind_route(own(route(41, RUNNER, HOST, CHAT, true), 1))
        .await;
    let unverified = harness
        .bind_route(route(42, RUNNER, HOST, CHAT, true))
        .await;
    let brokered = harness
        .bind_route(peer(
            route(43, RUNNER, HOST, CHAT, true),
            1,
            CallerClaim::Brokered,
        ))
        .await;
    let note = pin("ctx_note", false);
    let missing_note = json!({"action":"dismiss","note_ids":[9999]});
    let baseline = request(
        &mut harness,
        direct,
        named("ctx_note", missing_note.clone()),
    )
    .await;
    assert_eq!(baseline.header.ty, FrameType::Response);
    let reply: Value = serde_json::from_slice(&baseline.body).unwrap();
    assert_eq!(
        reply["content"][0]["text"],
        "Error: Note #9999 not found in your session/project or already dismissed."
    );
    assert!(reply.get("isError").is_none());

    let encoded = |value: &Value| serde_json::to_vec(value).unwrap();
    let missing = pinned("ctx_note", missing_note.clone(), None, &note);
    let valid = pinned("ctx_note", missing_note, Some("direct-note-error"), &note);
    let mut relayed = valid.clone();
    relayed["origin"] = json!(subc_protocol::tool_call::CallOrigin::new(
        principal(RUNNER),
        "relay-origin"
    )
    .with_schema_pin(&note));
    for (route, body) in [
        (direct, missing),
        (direct, relayed),
        (unverified, valid.clone()),
        (brokered, valid.clone()),
    ] {
        let response = request(&mut harness, route, encoded(&body)).await;
        assert_eq!(response.header.ty, FrameType::Response);
        assert_eq!(response.body, baseline.body);
    }

    let earlier = pin("ctx_memory", true);
    let input = json!({"action":"get","ids":[9999]});
    let baseline_memory = request(&mut harness, direct, named("ctx_memory", input.clone())).await;
    let historical = request(
        &mut harness,
        direct,
        encoded(&pinned("ctx_memory", input, Some("historical"), &earlier)),
    )
    .await;
    assert_eq!(historical.header.ty, FrameType::Response);
    assert_eq!(historical.body, baseline_memory.body);

    let search_pin = pin("ctx_search", false);
    let input = json!({"query":"fixture query", "sources":["note"]});
    let ordinary = request(&mut harness, direct, named("ctx_search", input.clone())).await;
    let mut forked = pinned("ctx_search", input, Some("read-only-fork"), &search_pin);
    forked["fork_id"] = json!("read-only-fork");
    let forked = request(&mut harness, direct, encoded(&forked)).await;
    assert_eq!(forked.header.ty, FrameType::Response);
    assert_eq!(forked.body, ordinary.body);

    let long = pin("ctx_expand", false);
    let no_setup = harness
        .bind_route(own(route(44, RUNNER, HOST, "no-setup", true), 1))
        .await;
    let refused = request(
        &mut harness,
        no_setup,
        encoded(&pinned(
            "ctx_expand",
            json!({"message":1}),
            Some("not-admitted"),
            &long,
        )),
    )
    .await;
    assert_eq!(refused.header.ty, FrameType::Response);
    let refused: Value = serde_json::from_slice(&refused.body).unwrap();
    assert_eq!(
        refused,
        json!({"content":[{"type":"text","text":"ctx_expand works only in a session Magic Context compacts."}],"isError":true})
    );
    let unbound = harness
        .bind_route(own(route(45, RUNNER, MODULE_LEVEL_HARNESS, "", true), 1))
        .await;
    error(
        request(&mut harness, unbound, encoded(&valid)).await,
        codes::ROUTE_UNBOUND,
    );

    // Read the terminal frame before providing even the first catalog answer.
    let response = request(&mut harness, direct, encoded(&valid)).await;
    assert_eq!(response.body, baseline.body);
    let fact = record(&mut events, "direct-note-error", &note).await;
    assert_eq!(fact["outcome"], "error");
    assert_eq!(fact["effect"], "none");
    for field in ["action", "ids", "readIds", "label", "reason"] {
        assert!(fact.get(field).is_none(), "{field}: {fact}");
    }
    assert!(fact["durationMs"].as_u64().is_some());

    let secret = "caller note title sentinel\nwith further note contents";
    let write = pinned(
        "ctx_note",
        json!({"action":"write","content":secret}),
        Some("direct-note-save"),
        &note,
    );
    let response = request(&mut harness, direct, encoded(&write)).await;
    assert_eq!(response.header.ty, FrameType::Response);
    let fact = record(&mut events, "direct-note-save", &note).await;
    assert_eq!(fact["outcome"], "success");
    assert_eq!(fact["action"], "write");
    assert!(fact.get("label").is_none());
    assert!(!fact.to_string().contains("caller note title sentinel"));
    catalog(&mut events, vec![provider(SERVER, SPAWN)]).await;
    let Event::Call(detail) = next_event(&mut events).await else {
        panic!("expected detail for the saved note")
    };
    assert_eq!(detail.json["arguments"]["kind"], "detail");
    assert_eq!(detail.json["arguments"]["call_key"], "direct-note-save");
    assert!(!detail
        .json
        .to_string()
        .contains("caller note title sentinel"));
    assert!(detail.respond(Some(json!({"result":"stored"}))).await);
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}

#[tokio::test]
async fn channel_rebind_revokes_queued_handler_work_even_without_display_on_the_replacement() {
    let Fixture {
        _dir,
        handler,
        mut events,
        ..
    } = Fixture::new();
    let mut harness = ModuleHarness::start(|_| handler, []).await;
    let original = harness
        .bind_route(own(route(51, RUNNER, HOST, CHAT, true), 1))
        .await;
    let pin = pin("ctx_note", false);
    let input = json!({"action":"dismiss","note_ids":[9999]});
    let call =
        |key| serde_json::to_vec(&pinned("ctx_note", input.clone(), Some(key), &pin)).unwrap();
    let outcome = request(&mut harness, original, call("closing-route")).await;
    assert_eq!(outcome.header.ty, FrameType::Response);
    let pending = describe(&mut events).await;

    let mut replacement = route(51, "new-runner", HOST, "other-chat", false);
    replacement.handle = RouteHandle::detached(51, 2);
    harness.bind_route(replacement).await;
    assert!(!pending.respond(Some(description())).await);

    let fresh = harness
        .bind_route(own(route(52, RUNNER, HOST, CHAT, true), 1))
        .await;
    let result = request(&mut harness, fresh, call("fresh-route")).await;
    assert_eq!(result.body, outcome.body);
    record(&mut events, "fresh-route", &pin).await;
    assert!(events.try_recv().is_err());
    harness.shutdown().await;
}
