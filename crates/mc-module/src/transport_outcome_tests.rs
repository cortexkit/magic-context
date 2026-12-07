//! Which failed runner calls may still have reached the runner. A caller
//! that hands the runner a view must not undo it when only the answer was
//! lost, so the error has to say so.

use super::*;
use cortexkit_role_tool_provider::{
    catalog::{check_capability_guides, CatalogRequest, SystemTextItem},
    vectors::CAPABILITY_GUIDES_JSON,
};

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
        project_root: Some(dir.path().to_str().unwrap().to_owned()),
    };

    client
        .tool_catalog(&child, "aft", Some("reader"))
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
        .tool_catalog(&child, "prefrontal", None)
        .await
        .unwrap();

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
    use serde_json::json;
    use subc_protocol::{Flags, Frame, FrameType, Priority, PROTOCOL_VERSION};
    use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
    use tokio::net::TcpListener;

    const RETRY_DEADLINE: Duration = Duration::from_secs(2);
    // This only guards the accepted loopback socket's authentication, which
    // does real socket work and takes about 0.01 s on Linux. It is separate
    // from the retry deadline, which runs on paused Tokio time. The limit is
    // generous because it can only end a test that would hang, and the slowest
    // CI machine (emulated Windows Arm) runs about 25 times slower than Linux.
    const AUTH_WATCHDOG: Duration = Duration::from_secs(120);

    let scratch = tempfile::tempdir().unwrap();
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
    let (consumer, wire) = tokio::join!(
        SubcConsumer::connect(&path, ConsumerOptions::default()),
        async {
            let (mut wire, _) = listener.accept().await.unwrap();
            authenticate_server(
                &mut wire,
                &info.key,
                &info.daemon_id,
                &info.daemon_ver,
                AUTH_WATCHDOG,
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
        let route_retry = CallOptions::default().route_retry;
        let result = loop {
            // Hold automatic advancement throughout real socket work. A fresh
            // waker observes each reply's arrival, after which the test alone
            // advances the retry timer that the call has just registered.
            let hold_clock = hold_outcome_clock();
            let request = tokio::select! {
                biased;
                result = &mut call => {
                    drop(hold_clock);
                    break result;
                }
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
                drop(hold_clock);
                break result;
            }
            write_frame(&mut wire, &reply).await.unwrap();
            response_wake.0.notified().await;
            if let std::task::Poll::Ready(result) = poll_outcome_call(call.as_mut(), &response_wake)
            {
                drop(hold_clock);
                break result;
            }
            assert!(
                !terminal_open,
                "terminal route-open remained pending after its refusal"
            );
            if transient_open {
                let advance = if opens == 1 {
                    // Jitter keeps the first retry between half the base and
                    // the base, so this reaches it without waiting on the OS.
                    route_retry.base
                } else {
                    RETRY_DEADLINE.saturating_sub(start.elapsed())
                };
                tokio::time::advance(advance).await;
                response_wake.0.notified().await;
                if let std::task::Poll::Ready(result) =
                    poll_outcome_call(call.as_mut(), &response_wake)
                {
                    drop(hold_clock);
                    break result;
                }
            }
            drop(hold_clock);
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
    call.poll(&mut context)
}

fn hold_outcome_clock() -> tokio::sync::oneshot::Sender<()> {
    let (release, hold) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = hold.blocking_recv();
    });
    release
}
