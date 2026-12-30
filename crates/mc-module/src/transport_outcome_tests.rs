//! Which failed runner calls may still have reached the runner. A caller
//! that hands the runner a view must not undo it when only the answer was
//! lost, so the error has to say so.

use super::*;
use crate::routing::Router;
use cortexkit_role_tool_provider::{
    catalog::{check_capability_guides, CatalogRequest, SystemTextItem},
    vectors::CAPABILITY_GUIDES_JSON,
};

/// A loopback daemon that records outgoing binds and serves only the small
/// set of replies needed to exercise the real consumer transport.
struct RouteWire {
    scratch: tempfile::TempDir,
    listener: tokio::net::TcpListener,
    info: subc_transport::ConnectionInfo,
    release_reply: Option<Value>,
}

impl RouteWire {
    async fn start() -> Self {
        use subc_transport::{ConnectionInfo, Endpoint};
        let scratch = tempfile::tempdir().unwrap();
        crate::private_permissions::tighten_tree(scratch.path());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let info = ConnectionInfo {
            schema: 1,
            wire_version: Some(subc_protocol::PROTOCOL_VERSION),
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: vec![42; 32],
            daemon_id: [43; 16],
            pid: std::process::id(),
            daemon_ver: "0.54.0".into(),
        };
        subc_transport::connection_file::write_atomic(
            scratch.path().join("connection.json"),
            &info,
        )
        .unwrap();
        Self {
            scratch,
            listener,
            info,
            release_reply: None,
        }
    }

    fn client(&self) -> SubcRunnerClient {
        SubcRunnerClient::new(
            self.scratch.path().join("connection.json"),
            Arc::new(ChildScopes::new("test-consumer")),
        )
    }

    async fn observe<T>(
        &self,
        call: impl std::future::Future<Output = T>,
    ) -> (T, Vec<Value>, Vec<Value>) {
        use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
        use subc_transport::{authenticate_server, read_frame, write_frame};
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::pin!(call);
            let (mut stream, _) = tokio::select! {
                accepted = self.listener.accept() => accepted.unwrap(),
                _ = &mut call => panic!("the call ended before connecting"),
            };
            let authenticated = authenticate_server(&mut stream, &self.info.key, &self.info.daemon_id, &self.info.daemon_ver, Duration::from_secs(5));
            tokio::select! {
                result = authenticated => { result.unwrap(); }
                _ = &mut call => panic!("the call ended before authentication"),
            }
            let mut binds = Vec::new();
            let mut calls = Vec::new();
            loop {
                let request = tokio::select! {
                    result = &mut call => return (result, binds, calls),
                    frame = read_frame(&mut stream) => frame.unwrap().unwrap(),
                };
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let response = if request.header.channel == 0 {
                    match body["op"].as_str() {
                        Some("server.describe") => json!({"op":"server.describe", "protocol_ver":PROTOCOL_VERSION, "subc_ops":[], "capabilities":[], "connected_clients":1}),
                        Some("catalog.list") => json!({
                            "op":"catalog.list", "generation":1, "catalog_complete":true,
                            "modules":[{"module_id":"test-router", "state":"running", "ready":true,
                                "nonce_verified":true, "roles":[], "control_ops":[],
                                "capabilities":{"provides":["routing/v1"]}}], "subc_ops":[],
                        }),
                        Some("route.open") => {
                            binds.push(body);
                            json!({"op":"route.open", "route_channel":binds.len(), "route_epoch":1})
                        }
                        _ => panic!("unexpected control request: {body}"),
                    }
                } else {
                    let response = match body["method"].as_str() {
                        Some("role.describe") => {
                            let mut description = json!({"capabilities":["select_harness"], "majors":[], "implementation_version":"test"});
                            if self.release_reply.is_some() {
                                description["capabilities"] = json!(["session_retention"]);
                                description["session_retention"] = json!({"max_days":7,"max_unreleased_hold_ms":24_000,"required":false});
                            }
                            json!({"result":description})
                        }
                        Some("session.release") => self.release_reply.clone().expect("an undeclared operation was sent"),
                        Some("route.select") => {
                            use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer};
                            let route = RouteRef::new("provider", "model");
                            let runner = RunnerRef::new("test-runner", route.clone());
                            json!({"result": SelectAnswer::new("test-decision", route, runner, 100_000, 10_000, u64::MAX, "test")})
                        }
                        _ => json!({}),
                    };
                    calls.push(body);
                    response
                };
                let flags = Flags::new(false, Priority::Interactive, false).with_daemon_origin();
                let reply = Frame::build(FrameType::Response, flags, request.header.channel,
                    request.header.epoch, request.header.corr, serde_json::to_vec(&response).unwrap()).unwrap();
                write_frame(&mut stream, &reply).await.unwrap();
            }
        }).await.expect("the consumer and loopback daemon should finish")
    }
}

#[tokio::test]
async fn side_chat_release_obeys_the_runner_capability_and_terminal_states() {
    use crate::module::side_chat_releases::ReleaseClient;

    let session = SessionRef::new("test-runner", "test-harness", "mc-dream:test:0.0");
    let wire = RouteWire::start().await;
    let client = wire.client();
    let (result, _, calls) = wire.observe(client.release_side_chat(&session)).await;
    result.unwrap();
    assert_eq!(calls, [json!({"method":"role.describe","params":{}})]);
    for (reply, accepted) in [
        (json!({"result":{"state":"pending"}}), true),
        (json!({"result":{"state":"deleted"}}), true),
        (json!({"result":{"state":"absent"}}), true),
        (
            json!({"error":{"code":"method_not_found","message":"unknown operation"}}),
            false,
        ),
        (
            json!({"error":{"code":"not_authorized","message":"refused"}}),
            false,
        ),
    ] {
        let mut wire = RouteWire::start().await;
        wire.release_reply = Some(reply);
        let client = wire.client();
        let (result, _, calls) = wire.observe(client.release_side_chat(&session)).await;
        assert_eq!(result.is_ok(), accepted, "{result:?}");
        assert_eq!(
            calls,
            [
                json!({"method":"role.describe","params":{}}),
                json!({"method":"session.release","params":{}})
            ]
        );
    }
}

#[tokio::test]
async fn restricted_routing_is_refused_locally_if_the_router_does_not_declare_it() {
    let wire = RouteWire::start().await;
    let client = wire.client();
    let request = crate::routing::summary_select("test-runner", "test-harness", &[]);
    let ((unrestricted, restricted), _, calls) = wire
        .observe(async {
            let ordinary = client.select(request.clone()).await;
            let restricted = client
                .select(request.with_cost(crate::routing::NOTHING_EXTRA))
                .await;
            (ordinary, restricted)
        })
        .await;
    assert_eq!(unrestricted.unwrap().decision_id, "test-decision");
    assert_eq!(
        calls
            .iter()
            .map(|call| call["method"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["role.describe", "route.select"]
    );
    let error = restricted.unwrap_err();
    assert_eq!(error.code, "routing_unavailable");
    assert!(error.message.contains("cost_nothing_extra"));
}

#[tokio::test]
async fn only_the_llm_runner_route_advertises_spend_keys_exhausted() {
    let wire = RouteWire::start().await;
    let client = wire.client();
    let session = SessionRef::new("test-runner", "test-harness", "test-session");
    let roles = [
        (LLM_RUNNER_ROLE, ops::SESSION_SEND),
        (COMPACTION_RUNNER_ROLE, ops::SESSION_ENTRIES),
        (
            (cortexkit_role_tool_provider::ROLE, "v1"),
            cortexkit_role_tool_provider::ops::TOOL_CATALOG,
        ),
    ];
    let ((), binds, calls) = wire
        .observe(async {
            for (role, method) in roles {
                client
                    .call_raw(&session, role, method, &json!({}), None)
                    .await
                    .unwrap();
            }
        })
        .await;
    assert_eq!(calls.len(), roles.len());
    assert_eq!(binds.len(), roles.len());
    for (bind, ((role, version), _)) in binds.iter().zip(roles) {
        assert_eq!(bind["role_versions"], json!({(role): version}));
        let names = bind["consumer_capabilities"].as_array();
        let advertised =
            names.is_some_and(|names| names.contains(&json!("spend-keys-exhausted/v1")));
        assert_eq!(advertised, role == "llm-runner", "{role}: {bind}");
    }
}

pub(crate) fn sidekick_catalog_refusal_from_wire(body: &[u8]) -> ClientError {
    let refusal = serde_json::from_slice(body).expect("a typed module error body");
    default_root_catalog_error(
        cortexkit_role_tool_provider::ops::TOOL_CATALOG,
        &subc_client_rs::CallError::Module(refusal),
    )
}

#[test]
fn catalog_reader_accepts_capability_guide_vectors() {
    let vectors: Value = serde_json::from_str(CAPABILITY_GUIDES_JSON).unwrap();
    for case in vectors["answers"].as_array().unwrap() {
        let name = &case["name"];
        let bytes = serde_json::to_vec(&case["answer"]).unwrap();
        let answer = decode_tool_catalog(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
        check_capability_guides(&answer).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(
            serde_json::to_value(&answer.capability_guides).unwrap(),
            case["answer"]["capability_guides"],
            "{name}"
        );
    }
}

#[tokio::test]
async fn paired_lab_catalog_leaves_plain_catalog_request_bytes_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let scopes = Arc::new(ChildScopes::new("test-catalog"));
    scopes.set_publisher(Arc::new(crate::child_scopes::tests::Recorder::default()));
    let mut client = SubcRunnerClient::new(dir.path().join("connection.json"), scopes);
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    client.captured_catalogs = Some(requests.clone());
    let child = Child {
        session: SessionRef::new("test-runner", "test", "lab"),
        payer: crate::client::Payer::Unnamed,
        project_root: Some(dir.path().to_str().unwrap().to_owned()),
    };

    client
        .tool_catalog(
            &child,
            "aft",
            &CatalogRequest::default().with_preset("reader"),
        )
        .await
        .unwrap();
    client
        .lab_tool_catalog(
            &child,
            "aft",
            &CatalogRequest::default()
                .with_preset("reader")
                .with_system_text(SystemTextItem::default().with_preset("reader")),
        )
        .await
        .unwrap();
    client
        .tool_catalog(&child, "prefrontal", &CatalogRequest::default())
        .await
        .unwrap();
    let mut confined = CatalogRequest::default().with_preset("reader");
    confined.params.insert("confine".into(), json!("root"));
    client.tool_catalog(&child, "aft", &confined).await.unwrap();
    // The recorder answers every request with a catalog. Read as a
    // description, that is a failure and not a provider without capabilities.
    client.provider_describe(&child, "aft").await.unwrap_err();

    let requests = requests.lock().unwrap();
    assert_eq!(
        requests[0],
        br#"{"arguments":{"params":{},"preset":"reader"},"name":"tool.catalog"}"#
    );
    assert_eq!(requests[1], br#"{"arguments":{"params":{},"preset":"reader","system_text":{"params":{},"preset":"reader"}},"name":"tool.catalog"}"#);
    assert_eq!(
        requests[2],
        br#"{"arguments":{"params":{}},"name":"tool.catalog"}"#
    );
    assert_eq!(
        requests[3],
        br#"{"arguments":{"params":{"confine":"root"},"preset":"reader"},"name":"tool.catalog"}"#
    );
    assert_eq!(requests[4], br#"{"arguments":{},"name":"role.describe"}"#);
}

#[test]
fn outcome_a_lost_answer_says_the_request_may_have_arrived() {
    let error = call_error(
        "session.apply_view",
        &subc_client_rs::CallError::OutcomeUnknown(
            "request on channel 16 timed out at its deadline".into(),
        ),
    );
    assert!(error.outcome_unknown, "{error:?}");
    assert_eq!(error.code, None);
    assert!(error.message.starts_with("session.apply_view: "), "{error}");
    // A `NotSent` that can't prove the request stayed unsent. subc-client-rs
    // builds such an error only inside its own crate, so the fact it reports
    // (`never_forwarded() == Some(false)`) is passed to the classifier here.
    assert!(may_have_arrived(false, Some(false)));
}

#[test]
fn outcome_a_call_that_never_left_or_was_answered_is_known() {
    // The runner's own error answer.
    let answered = call_error(
        "session.apply_view",
        &subc_client_rs::CallError::Module(subc_protocol::ErrorBody::new(
            "compaction_not_permitted",
            "another provider",
        )),
    );
    assert!(!answered.outcome_unknown, "{answered:?}");
    // A `NotSent` the client proved never reached the runner.
    assert!(!may_have_arrived(false, Some(true)));
    // Errors other than `NotSent` report nothing about forwarding.
    assert!(!may_have_arrived(false, None));
}

#[test]
fn established_route_death_keeps_the_runner_refusal_and_known_outcome() {
    use subc_client_rs::CallError;
    let body = subc_protocol::ErrorBody::new("stale_route_epoch", "route changed")
        .with_detail(serde_json::json!({"retry_after_ms": 250}));
    let module = call_error(ops::SESSION_SEND, &CallError::Module(body.clone()));
    let dead = call_error(ops::SESSION_SEND, &CallError::RouteDead(Box::new(body)));
    assert_eq!(dead.code.as_deref(), Some("stale_route_epoch"));
    assert_eq!(
        dead.detail,
        Some(serde_json::json!({"retry_after_ms": 250}))
    );
    assert!(!dead.outcome_unknown);
    assert_eq!(dead.message, module.message);
}

#[test]
fn established_route_death_keeps_the_lease_refusal() {
    use subc_client_rs::CallError;
    let body = subc_protocol::ErrorBody::new("stale_route_epoch", "route changed");
    let module = lease_error(&CallError::Module(body.clone()));
    let dead = lease_error(&CallError::RouteDead(Box::new(body)));
    assert_eq!(dead.code, "stale_route_epoch");
    assert_eq!(dead.message, module.message);
    assert_eq!(dead.to_string(), module.to_string());
}

#[tokio::test]
async fn terminal_route_open_returns_the_same_core_unavailable_answer_without_retry() {
    // The test freezes Tokio time during socket I/O. Use wall time to report
    // a stuck exchange even if the virtual clock cannot reach a timeout.
    let (done, completion) = std::sync::mpsc::channel::<()>();
    let (expired, watchdog) = tokio::sync::oneshot::channel();
    let thread = std::thread::spawn(move || {
        if matches!(
            completion.recv_timeout(OUTCOME_IO_WATCHDOG),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            let _ = expired.send(());
        }
    });
    let phase = std::cell::Cell::new("bind loopback listener");
    let stalled = tokio::select! {
        () = check_route_open_outcomes(&phase) => false,
        _ = watchdog => true,
    };
    drop(done);
    thread.join().unwrap();
    assert!(!stalled, "route-open watchdog expired: {}", phase.get());
}

const OUTCOME_IO_WATCHDOG: Duration = Duration::from_secs(120);

async fn check_route_open_outcomes(phase: &std::cell::Cell<&str>) {
    use serde_json::json;
    use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
    use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
    use tokio::net::TcpListener;

    const RETRY_DEADLINE: Duration = Duration::from_secs(2);
    let scratch = tempfile::tempdir().unwrap();
    // With a group-writable umask the writer of the connection file would
    // refuse this folder.
    crate::private_permissions::tighten_tree(scratch.path());
    let path = scratch.path().join("connection.json");
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let info = ConnectionInfo {
        schema: 1,
        wire_version: Some(PROTOCOL_VERSION),
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: vec![42; 32],
        daemon_id: [43; 16],
        pid: std::process::id(),
        daemon_ver: "0.54.0".into(),
    };
    subc_transport::connection_file::write_atomic(&path, &info).unwrap();
    phase.set("connect and authenticate loopback socket");
    let (consumer, wire) = tokio::join!(
        SubcConsumer::connect(&path, ConsumerOptions::default()),
        async {
            let (mut wire, _) = listener.accept().await.unwrap();
            authenticate_server(
                &mut wire,
                &info.key,
                &info.daemon_id,
                &info.daemon_ver,
                OUTCOME_IO_WATCHDOG,
            )
            .await
            .unwrap();
            wire
        }
    );
    let consumer = consumer.unwrap();
    let mut wire = wire;
    // Connection and authentication above are real socket work. Only the
    // route retry/deadline timers below use the paused clock.
    tokio::time::pause();
    for expected_back in [Some(false), None] {
        let mut opens = 0;
        let start = tokio::time::Instant::now();
        let call = consumer.call(
            RouteTarget::ManagementSurface {
                module_id: "prefrontal".into(),
            },
            BindIdentity::new("test", "core"),
            br#"{"method":"persona.workspace_document"}"#.to_vec(),
            CallOptions {
                route_retry_deadline: RETRY_DEADLINE,
                ..CallOptions::default()
            },
        );
        tokio::pin!(call);
        let result = 'exchange: loop {
            // Freeze time before polling the call again: it may enqueue an
            // open whose reply depends on the OS delivering socket bytes.
            let hold_clock = hold_outcome_clock();
            phase.set("read daemon request or finish client call");
            let request = tokio::select! {
                biased;
                result = &mut call => break result,
                frame = read_frame(&mut wire) => frame.unwrap().unwrap(),
            };
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let mut terminal_open = false;
            let mut transient_open = false;
            let (ty, reply) = match body["op"].as_str() {
                Some("server.describe") => (
                    FrameType::Response,
                    json!({"op":"server.describe", "protocol_ver":PROTOCOL_VERSION, "subc_ops":[], "capabilities":[], "connected_clients":1}),
                ),
                Some("route.open") => {
                    opens += 1;
                    terminal_open = expected_back.is_some();
                    transient_open = expected_back.is_none();
                    let mut refusal =
                        json!({"code":"target_unavailable", "message":"core is disabled"});
                    if let Some(expected) = expected_back {
                        refusal["detail"] = json!({"expected_back":expected});
                    }
                    (FrameType::Error, refusal)
                }
                _ => panic!("unexpected request: {body}"),
            };
            let flags = Flags::new(false, Priority::Interactive, false).with_daemon_origin();
            let reply = Frame::build(
                ty,
                flags,
                0,
                0,
                request.header.corr,
                serde_json::to_vec(&reply).unwrap(),
            )
            .unwrap();
            let response_wake = Arc::new(OutcomeWake::default());
            if let std::task::Poll::Ready(result) = poll_outcome_call(call.as_mut(), &response_wake)
            {
                break result;
            }
            phase.set("write daemon reply");
            write_frame(&mut wire, &reply).await.unwrap();
            phase.set("deliver daemon reply to client");
            response_wake.0.notified().await;
            if let std::task::Poll::Ready(result) = poll_outcome_call(call.as_mut(), &response_wake)
            {
                break result;
            }
            assert!(
                !terminal_open,
                "terminal route-open remained pending after its refusal"
            );
            if transient_open {
                // The reply was consumed and the call is now sleeping. Let
                // Tokio reach the registered retry tick, which can be later
                // than the nominal deadline because timers round up. The next
                // loop freezes time again before polling the call.
                let refused_at = tokio::time::Instant::now();
                drop(hold_clock);
                phase.set("wake client from route-open retry backoff");
                loop {
                    response_wake.0.notified().await;
                    if tokio::time::Instant::now() > refused_at {
                        break;
                    }
                    // A wake that isn't the timer's: poll, so that the call
                    // asks for the timer's wake again.
                    if let std::task::Poll::Ready(result) =
                        poll_outcome_call(call.as_mut(), &response_wake)
                    {
                        break 'exchange result;
                    }
                }
            }
        };
        let error = result.unwrap_err();
        assert_eq!(
            error.never_forwarded(),
            Some(true),
            "{error:?}; opens={opens}"
        );
        assert_eq!(
            error.route_open_refusal().unwrap().code,
            "target_unavailable"
        );
        match core_attempt("persona.workspace_document", Err(error)) {
            crate::prefrontal::Attempt::Settled(Err(refusal)) => {
                assert_eq!(refusal.code, "unavailable")
            }
            other => panic!("{other:?}"),
        }
        if expected_back.is_some() {
            assert_eq!(opens, 1);
            assert_eq!(start.elapsed(), Duration::ZERO);
        } else {
            assert!(opens > 1);
            // The paused clock can observe the one-millisecond timer tick that
            // follows the deadline; no physical elapsed time is involved.
            assert!(
                (RETRY_DEADLINE..=RETRY_DEADLINE + Duration::from_millis(1))
                    .contains(&start.elapsed()),
                "retry deadline took {:?}",
                start.elapsed()
            );
        }
    }
}

#[derive(Default)]
struct OutcomeWake(tokio::sync::Notify);

impl std::task::Wake for OutcomeWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

fn poll_outcome_call<F: std::future::Future>(
    call: std::pin::Pin<&mut F>,
    wake: &Arc<OutcomeWake>,
) -> std::task::Poll<F::Output> {
    let waker = std::task::Waker::from(wake.clone());
    let mut context = std::task::Context::from_waker(&waker);
    // A cooperative yield would notify the test's waker without delivering
    // the reply. The test only polls here to observe reply and timer wakes.
    let call = tokio::task::unconstrained(call);
    tokio::pin!(call);
    std::future::Future::poll(call.as_mut(), &mut context)
}

fn hold_outcome_clock() -> tokio::sync::oneshot::Sender<()> {
    let (release, hold) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = hold.blocking_recv();
    });
    release
}
