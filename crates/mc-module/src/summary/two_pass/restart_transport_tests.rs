use super::*;
use crate::child_scopes::{ChildScopes, ScopeError, ScopePublisher};
use crate::transport::SubcRunnerClient;
use cortexkit_role_llm_runner::{errors, send::SendRequest, send_status::SendStatusRequest};
use mc_mock_runner::child::{scripted_summarizer, Runs};
use subc_control::ClientControlResponse;
use subc_protocol::{scope::ScopeRecord, ErrorBody, Flags, Frame, FrameType, Priority};
use subc_transport::{
    authenticate_server, generate_daemon_id, generate_key, read_frame, write_atomic, write_frame,
    ConnectionInfo, Endpoint, SCHEMA_VERSION,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;

// The daemon's scope acknowledgement is not what these tests exercise. The
// SDK still opens routes and sends requests over a real authenticated socket.
struct ScopeAck;

#[subc_client_rs::async_trait]
impl ScopePublisher for ScopeAck {
    async fn sync(&self, _: u64, scopes: Vec<ScopeRecord>) -> Result<(), ScopeError> {
        assert_eq!(scopes.len(), 1);
        Ok(())
    }
}

#[derive(Default)]
struct Wire {
    hold_open: bool,
    hold_busy: bool,
    opened: Notify,
    release: Notify,
    requests: Mutex<Vec<String>>,
}

async fn serve(listener: TcpListener, info: ConnectionInfo, wire: Arc<Wire>, child: String) {
    let (mut socket, _) = listener.accept().await.unwrap();
    authenticate_server(
        &mut socket,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let mut runs = Runs::default();
    let mut busy = wire.hold_busy;
    let model = scripted_summarizer();
    while let Some(frame) = read_frame(&mut socket).await.unwrap() {
        let header = frame.header;
        let mut flags = Flags::new(false, Priority::Interactive, false);
        let (kind, body) = if header.ty == FrameType::Ping {
            (FrameType::Pong, Vec::new())
        } else if header.ty != FrameType::Request {
            continue;
        } else if header.channel == 0 {
            let request: Value = serde_json::from_slice(&frame.body).unwrap();
            let body = match request["op"].as_str().unwrap() {
                "server.describe" => {
                    json!({"op":"server.describe", "protocol_ver":1, "subc_ops":[], "capabilities":[], "connected_clients":1})
                }
                "route.open" => {
                    assert!(
                        request["scope"].is_object(),
                        "child route must be scoped: {request}"
                    );
                    if wire.hold_open {
                        wire.opened.notify_one();
                        wire.release.notified().await;
                    }
                    serde_json::to_value(ClientControlResponse::RouteOpen {
                        route_channel: 41,
                        route_epoch: 1,
                        request_window: wire.hold_busy.then_some(1),
                        watch_window: None,
                    })
                    .unwrap()
                }
                op => panic!("unexpected control request {op}"),
            };
            (FrameType::Response, serde_json::to_vec(&body).unwrap())
        } else {
            assert_eq!(header.channel, 41);
            let (method, params) = cortexkit_role_compaction::wire::decode(&frame.body).unwrap();
            wire.requests.lock().unwrap().push(method.clone());
            match method.as_str() {
                cortexkit_role_llm_runner::ops::SESSION_SEND if busy => {
                    busy = false;
                    wire.opened.notify_one();
                    wire.release.notified().await;
                    flags = flags.with_daemon_origin();
                    (
                        FrameType::Error,
                        serde_json::to_vec(&ErrorBody::new("route_busy", "not forwarded")).unwrap(),
                    )
                }
                cortexkit_role_llm_runner::ops::SESSION_SEND => {
                    let request = serde_json::from_value(params).unwrap();
                    let run_id = runs.start(&child, request, &model).unwrap();
                    (
                        FrameType::Response,
                        serde_json::to_vec(
                            &json!({"result":{"state": "active", "run_id": run_id}}),
                        )
                        .unwrap(),
                    )
                }
                cortexkit_role_llm_runner::ops::SESSION_SEND_STATUS => {
                    let request: SendStatusRequest = serde_json::from_value(params).unwrap();
                    match runs.send_status(&child, &request.send_id) {
                        Some(status) => (
                            FrameType::Response,
                            serde_json::to_vec(&json!({"result":status})).unwrap(),
                        ),
                        None => (
                            FrameType::Error,
                            serde_json::to_vec(&ErrorBody::new(errors::UNKNOWN_SEND, "no record"))
                                .unwrap(),
                        ),
                    }
                }
                _ => panic!("unexpected runner request {method}"),
            }
        };
        let response = Frame::build_with_version(
            header.ver,
            kind,
            flags,
            header.channel,
            header.epoch,
            header.corr,
            body,
        )
        .unwrap();
        write_frame(&mut socket, &response).await.unwrap();
    }
}

async fn client(
    dir: &std::path::Path,
    child: &Child,
    wire: Arc<Wire>,
) -> (SubcRunnerClient, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let connection = ConnectionInfo {
        schema: SCHEMA_VERSION,
        wire_version: None,
        endpoints: vec![Endpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
        }],
        key: generate_key().unwrap(),
        daemon_id: generate_daemon_id().unwrap(),
        pid: std::process::id(),
        daemon_ver: "0.39.0".into(),
    };
    let file = dir.join("connection.json");
    write_atomic(&file, &connection).unwrap();
    let scope = Arc::new(ChildScopes::new("magic-context"));
    scope.set_publisher(Arc::new(ScopeAck));
    let daemon = tokio::spawn(serve(
        listener,
        connection,
        wire,
        child.session.session.clone(),
    ));
    (
        SubcRunnerClient::new(file, scope).on_current_runtime(),
        daemon,
    )
}

fn model_send(prompt: &str, send_id: &str) -> SendRequest {
    SendRequest::new(prompt, send_id).with_runner_params(
        json!({
            "model": {"provider": "test", "model": "model"},
            "system": "test system",
            "generation": {"max_output_tokens": 100},
            "stop_when": {"max_steps": 1},
        })
        .as_object()
        .unwrap()
        .clone(),
    )
}

#[tokio::test]
async fn stale_delivery_uses_the_real_scoped_transport_and_child_ledger() {
    let (dir, db, mut job) = store_with_candidates();
    job.project_root = Some(dir.path().to_str().unwrap().to_owned());
    let saved = interrupted(&db, &job, Some("received")).await;
    let carrier = Carrier::of(&job);
    let child = carrier.child(&carrier.child);
    let wire = Arc::new(Wire::default());
    let (client, daemon) = client(dir.path(), &child, wire.clone()).await;
    let started = client
        .send_child(&child, model_send("first prompt", "received"))
        .await
        .unwrap();
    let state = stale_delivery(
        &client,
        &db,
        &saved.stage,
        &row(&db, &saved.stage),
        &carrier,
    )
    .await
    .unwrap();
    assert!(
        matches!(state, StaleDelivery::Delivered(id) if Some(id.as_str()) == started.run_id.as_deref())
    );
    update(&db, &saved.stage, |request| {
        request
            .as_object_mut()
            .unwrap()
            .remove("visibilityDeliveredRun");
        request["transportSendId"] = json!("never received");
    });
    recover_one(&client, &db, &job, &saved.stage).await.unwrap();
    assert!(is_ready(&row(&db, &saved.stage)));
    assert_eq!(
        *wire.requests.lock().unwrap(),
        ["session.send", "session.send_status", "session.send_status"]
    );
    daemon.abort();
}

#[tokio::test]
async fn hold_then_change_stamp(hold_busy: bool) {
    let dir = tempfile::tempdir().unwrap();
    let child = Child {
        session: SessionRef::new("mock-runner", "mock", "head:child"),
        project_root: Some(dir.path().to_str().unwrap().into()),
    };
    let live = Live::default();
    let expected = Expected::from_prompts(&crate::summary::prompts::SummaryPrompts::bundled());
    let check = LIVE_PACK
        .scope(live.clone(), async {
            dispatch_check(expected, None, visibility::generation())
        })
        .await;
    assert!(check());
    let wire = Arc::new(Wire {
        hold_open: !hold_busy,
        hold_busy,
        ..Wire::default()
    });
    let (client, daemon) = client(dir.path(), &child, wire.clone()).await;
    let send = client.send_child_guarded(&child, model_send("held prepared text", "stale"), check);
    tokio::pin!(send);
    tokio::select! {
        result = &mut send => panic!("send finished before scoped route open: {result:?}"),
        opened = tokio::time::timeout(Duration::from_secs(5), wire.opened.notified()) => opened.unwrap(),
    }
    let mut context = super::super::tests::coding_choice();
    context.profile.state = "unavailable".into();
    live.update(&context, None);
    wire.release.notify_one();
    let error = send.await.unwrap_err();
    assert_eq!(
        error.code.as_deref(),
        Some(crate::client::INPUT_NOT_ADMITTED)
    );
    let confirmed = client
        .child_send_status(&child, SendStatusRequest::new("stale"))
        .await
        .unwrap_err();
    assert_eq!(confirmed.code.as_deref(), Some(errors::UNKNOWN_SEND));
    let expected = if hold_busy {
        vec!["session.send", "session.send_status"]
    } else {
        vec!["session.send_status"]
    };
    assert_eq!(*wire.requests.lock().unwrap(), expected);
    daemon.abort();
}

#[tokio::test]
async fn a_stamp_change_during_scoped_route_open_refuses_before_dispatch() {
    hold_then_change_stamp(false).await;
}

#[tokio::test]
async fn a_stamp_change_during_route_busy_refusal_blocks_the_retry() {
    hold_then_change_stamp(true).await;
}
