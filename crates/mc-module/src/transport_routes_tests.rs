use super::super::{SharedConsumer, SubcRunnerClient, LLM_RUNNER_ROLE};
use super::*;
use crate::client::RunnerClient;
use cortexkit_role_llm_runner::{
    ops,
    run::{states, RunResult},
    send::{SendReply, SendRequest},
};
use serde_json::json;
use std::future::{poll_fn, Future};
use std::task::Poll;
use subc_protocol::{Flags, Frame, FrameType, Principal, Priority, PROTOCOL_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

enum Event {
    Goodbye(u16),
    Held(oneshot::Sender<()>),
    Watch(u16),
}

async fn script(listener: TcpListener, info: ConnectionInfo, events: mpsc::UnboundedSender<Event>) {
    let mut next_channel = 16;
    let mut runs = mc_mock_runner::child::Runs::default();
    let summarizer = mc_mock_runner::child::scripted_summarizer();
    loop {
        let (mut wire, _) = listener.accept().await.unwrap();
        authenticate_server(
            &mut wire,
            &info.key,
            &info.daemon_id,
            &info.daemon_ver,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let mut sessions = HashMap::new();
        while let Ok(Some(frame)) = read_frame(&mut wire).await {
            let header = frame.header;
            match header.ty {
                FrameType::Goodbye => {
                    if header.channel != 0 {
                        sessions.remove(&header.channel);
                        events.send(Event::Goodbye(header.channel)).unwrap();
                    }
                    continue;
                }
                FrameType::Cancel => continue,
                FrameType::Request => {}
                other => panic!("unexpected frame: {other:?}"),
            }
            let body = if header.channel == 0 {
                let request: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
                let reply = match request["op"].as_str() {
                    Some("server.describe") => {
                        serde_json::json!({"op":"server.describe", "protocol_ver":PROTOCOL_VERSION, "subc_ops":[], "capabilities":[], "connected_clients":1})
                    }
                    Some("route.open") => {
                        next_channel += 1;
                        sessions.insert(
                            next_channel,
                            request["identity"]["session"].as_str().unwrap().to_owned(),
                        );
                        serde_json::json!({"op":"route.open", "route_channel":next_channel, "route_epoch":1})
                    }
                    other => panic!("unexpected control request: {other:?}"),
                };
                serde_json::to_vec(&reply).unwrap()
            } else if frame.body == b"hold" {
                let (release, held) = oneshot::channel();
                events.send(Event::Held(release)).unwrap();
                held.await.unwrap();
                header.channel.to_le_bytes().to_vec()
            } else if let Ok(request) = serde_json::from_slice::<serde_json::Value>(&frame.body) {
                if request["method"] == crate::dreamer::lease::LEASE_OP {
                    events.send(Event::Watch(header.channel)).unwrap();
                    continue;
                }
                let result = match request["method"].as_str() {
                    Some(crate::dreamer::lease::ACK_OP) => json!({"acknowledged": true}),
                    Some("test.read") => json!({"channel": header.channel}),
                    Some(ops::SESSION_SEND) => {
                        let send = serde_json::from_value(request["params"].clone()).unwrap();
                        let run_id = runs
                            .start(&sessions[&header.channel], send, &summarizer)
                            .unwrap();
                        let mut reply = SendReply::new(states::ACTIVE);
                        reply.run_id = Some(run_id);
                        json!(reply)
                    }
                    Some(ops::RUN_RESULT) => json!(runs
                        .result(request["params"]["run_id"].as_str().unwrap())
                        .unwrap()),
                    other => panic!("unexpected call: {other:?}"),
                };
                serde_json::to_vec(&json!({"result": result})).unwrap()
            } else {
                header.channel.to_le_bytes().to_vec()
            };
            let flags = Flags::new(false, Priority::Interactive, false).with_daemon_origin();
            let reply = Frame::build(
                FrameType::Response,
                flags,
                header.channel,
                header.epoch,
                header.corr,
                body,
            )
            .unwrap();
            if write_frame(&mut wire, &reply).await.is_err() {
                break;
            }
        }
    }
}

struct Fixture {
    client: SubcRunnerClient,
    shared: SharedConsumer,
    consumer: Arc<SubcConsumer>,
    events: mpsc::UnboundedReceiver<Event>,
    service: tokio::task::JoinHandle<()>,
    _scratch: tempfile::TempDir,
    _clock: std::sync::mpsc::Sender<()>,
}

impl Fixture {
    async fn start(automatic: bool) -> Self {
        let scratch = tempfile::tempdir().unwrap();
        crate::private_permissions::tighten_tree(scratch.path());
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
        let connection = scratch.path().join("connection.json");
        subc_transport::connection_file::write_atomic(&connection, &info).unwrap();
        let (tx, events) = mpsc::unbounded_channel();
        let service = tokio::spawn(script(listener, info, tx));
        let client = SubcRunnerClient::new(
            connection,
            Arc::new(crate::child_scopes::ChildScopes::new("test-consumer")),
        )
        .on_current_runtime();
        let shared = client.shared_consumer();
        let consumer = shared.get().await.unwrap().clone();
        if !automatic {
            shared.chat_routes.state().sweeping = true;
        }
        tokio::time::pause();
        // Only explicit advances should age routes; the normal Tokio idle
        // auto-advance would otherwise race delivery of socket frames.
        let (_clock, hold) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || {
            let _ = hold.recv_timeout(Duration::from_secs(30));
        });
        Self {
            client,
            shared,
            consumer,
            events,
            service,
            _scratch: scratch,
            _clock,
        }
    }

    fn ledger(&self) -> &Arc<Ledger> {
        &self.shared.chat_routes
    }

    fn counts(&self) -> (usize, u64) {
        self.ledger().counts(&self.consumer)
    }

    async fn sweep(&self) {
        self.ledger().sweep(&self.consumer).await;
    }

    async fn event(&mut self) -> Event {
        tokio::select! {
            event = self.events.recv() => event.expect("scripted service stopped"),
            service = &mut self.service => panic!("scripted service stopped: {service:?}"),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("scripted service did not send the expected event"),
        }
    }

    async fn goodbye(&mut self, channel: u16) {
        assert!(matches!(self.event().await, Event::Goodbye(seen) if seen == channel));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.abort();
    }
}

fn target() -> RouteTarget {
    RouteTarget::ManagementSurface {
        module_id: "test-runner".into(),
    }
}

fn identity(session: &str) -> BindIdentity {
    BindIdentity::new("test-harness", session)
}

async fn call(shared: &SharedConsumer, session: &str, body: &[u8], options: CallOptions) -> u16 {
    let wire = super::super::RunnerConsumer {
        consumer: shared.get().await.unwrap(),
        runtime: &shared.runtime,
    };
    let bytes = tokio::time::timeout(
        options.timeout + Duration::from_secs(2),
        wire.call_chat(shared, target(), identity(session), body.to_vec(), options),
    )
    .await
    .expect("chat call did not leave the ledger gate")
    .unwrap();
    u16::from_le_bytes(bytes.try_into().unwrap())
}

async fn echo(shared: &SharedConsumer, session: &str, options: CallOptions) -> u16 {
    call(shared, session, b"echo", options).await
}

#[tokio::test]
async fn transport_idle_sweeps_at_ten_minutes_and_reopens() {
    let mut f = Fixture::start(true).await;
    let start = Instant::now();
    let first = echo(&f.shared, "first", CallOptions::default()).await;
    assert_eq!(f.counts(), (1, 0));
    tokio::time::advance(Duration::from_secs(599)).await;
    f.sweep().await;
    assert_eq!(f.counts(), (1, 0));
    tokio::time::advance(Duration::from_secs(1)).await;
    f.goodbye(first).await;
    assert_eq!(Instant::now(), start + Duration::from_secs(600));
    assert_eq!(f.counts(), (0, 1));
    let second = echo(&f.shared, "first", CallOptions::default()).await;
    assert_ne!(first, second);
    assert_eq!(f.counts(), (1, 1));
}

#[tokio::test]
async fn transport_idle_restarts_the_sweep_after_its_ledger_empties() {
    let mut f = Fixture::start(true).await;
    let first = echo(&f.shared, "first", CallOptions::default()).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    f.goodbye(first).await;
    assert_eq!(f.counts(), (0, 1));
    assert!(!f.ledger().state().sweeping);

    tokio::time::advance(Duration::from_secs(3600)).await;
    let second = echo(&f.shared, "second", CallOptions::default()).await;
    assert_ne!(first, second);
    tokio::time::advance(Duration::from_secs(600)).await;
    f.goodbye(second).await;
    assert_eq!(f.counts(), (0, 2));
}

fn scope(epoch: u64) -> ScopeSelector {
    ScopeSelector::new(
        Principal::Reserved {
            module_id: "test-owner".into(),
        },
        "test-chat",
        Some(epoch),
    )
}

#[tokio::test]
async fn transport_idle_closes_only_the_exact_cached_key() {
    let scope_epoch = |epoch| CallOptions {
        scope: Some(scope(epoch)),
        ..CallOptions::default()
    };
    let version = |version: &str| CallOptions {
        role_versions: Some(BTreeMap::from([("chat-role".into(), version.into())])),
        ..CallOptions::default()
    };
    let capability = |name| {
        CallOptions::default()
            .with_consumer_capability(name)
            .unwrap()
    };
    let mut f = Fixture::start(false).await;
    for (first, second) in [
        (scope_epoch(1), scope_epoch(2)),
        (version("v1"), version("v2")),
        (
            capability("first-capability/v1"),
            capability("second-capability/v1"),
        ),
    ] {
        let first = echo(&f.shared, "same", first).await;
        tokio::time::advance(Duration::from_secs(60)).await;
        let second_channel = echo(&f.shared, "same", second.clone()).await;
        assert_ne!(first, second_channel);
        tokio::time::advance(Duration::from_secs(540)).await;
        f.sweep().await;
        f.goodbye(first).await;
        assert_eq!(echo(&f.shared, "same", second).await, second_channel);
        tokio::time::advance(Duration::from_secs(600)).await;
        f.sweep().await;
        f.goodbye(second_channel).await;
    }
    assert_eq!(f.counts(), (0, 6));
}

#[tokio::test]
async fn transport_idle_scope_presence_hint_does_not_split_the_gate() {
    let f = Fixture::start(false).await;
    let options = |hold_presence| CallOptions {
        scope: Some(scope(1).with_hold_presence(hold_presence)),
        ..CallOptions::default()
    };
    let first = echo(&f.shared, "presence", options(false)).await;
    assert_eq!(echo(&f.shared, "presence", options(true)).await, first);
    assert_eq!(f.counts(), (1, 0));
}

#[tokio::test]
async fn transport_idle_starts_at_call_end_even_after_a_long_call() {
    let mut f = Fixture::start(false).await;
    let shared = f.shared.clone();
    let options = CallOptions {
        timeout: Duration::from_secs(1200),
        ..CallOptions::default()
    };
    let request = tokio::spawn(async move { call(&shared, "long", b"hold", options).await });
    let Event::Held(release) = f.event().await else {
        panic!("expected a held call")
    };
    tokio::time::advance(Duration::from_secs(660)).await;
    f.sweep().await;
    assert_eq!(f.counts(), (1, 0));
    release.send(()).unwrap();
    let channel = request.await.unwrap();
    tokio::time::advance(Duration::from_secs(599)).await;
    f.sweep().await;
    assert_eq!(f.counts(), (1, 0));
    tokio::time::advance(Duration::from_secs(1)).await;
    f.sweep().await;
    f.goodbye(channel).await;
    assert_eq!(f.counts(), (0, 1));
}

#[tokio::test]
async fn transport_idle_dropped_call_releases_its_route() {
    let mut f = Fixture::start(false).await;
    let channel = echo(&f.shared, "dropped", CallOptions::default()).await;
    let shared = f.shared.clone();
    let request =
        tokio::spawn(
            async move { call(&shared, "dropped", b"hold", CallOptions::default()).await },
        );
    let Event::Held(release) = f.event().await else {
        panic!("expected a held call")
    };
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    assert_eq!(f.counts(), (0, 1));
    f.goodbye(channel).await;
}

#[tokio::test]
async fn transport_idle_leaves_the_fixed_lease_subscription_open() {
    let mut f = Fixture::start(false).await;
    let watch = f
        .client
        .role_leases()
        .watch("dreamer.global")
        .await
        .unwrap();
    let Event::Watch(lease_channel) = f.event().await else {
        panic!("expected a lease watch")
    };
    let channel = echo(&f.shared, "chat", CallOptions::default()).await;
    assert_ne!(channel, lease_channel);
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    f.goodbye(channel).await;
    assert_eq!(f.counts(), (0, 1));
    watch.route.ack(1).await.unwrap();
    assert!(f.events.try_recv().is_err());
}

#[tokio::test]
async fn transport_idle_reconnect_forgets_the_old_cache() {
    let mut f = Fixture::start(false).await;
    let first = echo(&f.shared, "reconnect", CallOptions::default()).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    // Let socket authentication proceed on real time. Only the ledger's
    // idle deadline needed a virtual jump, before replacing the socket.
    tokio::time::resume();
    let old = f.consumer.current_epoch();
    f.consumer.reconnect().await.unwrap();
    assert_ne!(f.consumer.current_epoch(), old);
    f.sweep().await;
    assert_eq!(f.counts(), (0, 0));
    assert_ne!(
        first,
        echo(&f.shared, "reconnect", CallOptions::default()).await
    );
    assert!(f.events.try_recv().is_err());
}

#[tokio::test]
async fn transport_idle_reconnect_keeps_old_admissions_with_new_calls() {
    let mut f = Fixture::start(false).await;
    let session = "across-reconnect";
    let old_channel = echo(&f.shared, session, CallOptions::default()).await;
    // The SDK can carry an admitted call across a reconnect. Keep two such
    // admissions without depending on where an SDK retry happens to pause.
    let first = f
        .ledger()
        .take(f.consumer.clone(), chat_route(session))
        .await;
    let second = f
        .ledger()
        .take(f.consumer.clone(), chat_route(session))
        .await;

    tokio::time::resume();
    let old_epoch = f.consumer.current_epoch();
    f.consumer.reconnect().await.unwrap();
    assert_ne!(f.consumer.current_epoch(), old_epoch);
    tokio::time::pause();

    let shared = f.shared.clone();
    let options = CallOptions {
        timeout: Duration::from_secs(1200),
        ..CallOptions::default()
    };
    let new_call = tokio::spawn(async move { call(&shared, session, b"hold", options).await });
    let Event::Held(release) = f.event().await else {
        panic!("expected a held call on the new connection")
    };

    drop(first);
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    assert_eq!(
        f.counts(),
        (1, 0),
        "ending an old call must not release the new call"
    );
    release.send(()).unwrap();
    let new_channel = new_call.await.unwrap();
    assert_ne!(old_channel, new_channel);

    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    assert_eq!(
        f.counts(),
        (1, 0),
        "the other old call still holds admission"
    );
    drop(second);
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    f.goodbye(new_channel).await;
    assert_eq!(f.counts(), (0, 1));
}

#[tokio::test]
async fn transport_idle_tracks_session_reads_but_not_fixed_module_reads() {
    let mut f = Fixture::start(false).await;
    let session = super::super::SessionRef::new("test-runner", "test-harness", "chat");
    let entorhinal = |session| {
        f.client
            .entorhinal_call(session, br#"{"method":"test.read"}"#.to_vec())
    };
    let lookup = crate::agent_data::resolve::lookup_identity();
    let fixed = entorhinal(&lookup).await.unwrap().unwrap();
    let chat = entorhinal(&session).await.unwrap().unwrap();
    let synapse = f
        .client
        .synapse_call(&session, "synapse", "test.read", json!({}))
        .await
        .unwrap();
    let chat: serde_json::Value = serde_json::from_slice(&chat).unwrap();
    let mut expected = [
        chat["result"]["channel"].as_u64().unwrap(),
        synapse["result"]["channel"].as_u64().unwrap(),
    ];
    expected.sort_unstable();
    assert_eq!(f.counts(), (2, 0));
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    assert_eq!(f.counts(), (0, 2));
    let fixed_again = f
        .client
        .entorhinal_call(&lookup, br#"{"method":"test.read"}"#.to_vec())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixed_again, fixed);
    let mut closed = [0; 2];
    for channel in &mut closed {
        let Event::Goodbye(seen) = f.event().await else {
            panic!("expected a chat route close")
        };
        *channel = u64::from(seen);
    }
    closed.sort_unstable();
    assert_eq!(closed, expected);
}

fn chat_route(session: &str) -> ChatRoute {
    ChatRoute::new(
        target(),
        identity(session),
        None,
        &CallOptions::default(),
        None,
    )
}

fn begin_close(f: &Fixture, session: &str) -> (ChatRoute, u64) {
    let epoch = f.consumer.current_epoch();
    let route = chat_route(session);
    let closing = f
        .ledger()
        .begin_close(&f.consumer, &route.key, epoch)
        .unwrap();
    (closing, epoch)
}

fn pick_due(f: &Fixture, session: &str) -> (Arc<Key>, u64) {
    let key = chat_route(session).key;
    let state = f.ledger().state();
    // Model the sweep stopping after it picked this key, before claiming it.
    assert!(state.routes[&key].usage.is_due(Instant::now()));
    (key, state.epoch)
}

#[tokio::test]
async fn transport_idle_rechecks_a_candidate_with_a_call_now_in_flight() {
    let mut f = Fixture::start(false).await;
    let session = "racing";
    let channel = echo(&f.shared, session, CallOptions::default()).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    let (key, epoch) = pick_due(&f, session);

    let shared = f.shared.clone();
    let request =
        tokio::spawn(async move { call(&shared, session, b"hold", CallOptions::default()).await });
    let Event::Held(release) = f.event().await else {
        panic!("expected a call in flight before the sweep claimed its key")
    };
    assert!(f.ledger().begin_close(&f.consumer, &key, epoch).is_none());
    release.send(()).unwrap();
    assert_eq!(request.await.unwrap(), channel);
}

#[tokio::test]
async fn transport_idle_rechecks_a_candidate_after_a_call_just_ended() {
    let mut f = Fixture::start(false).await;
    let session = "racing";
    let channel = echo(&f.shared, session, CallOptions::default()).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    let (key, epoch) = pick_due(&f, session);

    assert_eq!(
        echo(&f.shared, session, CallOptions::default()).await,
        channel
    );
    assert!(f.ledger().begin_close(&f.consumer, &key, epoch).is_none());
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    f.goodbye(channel).await;
}

#[tokio::test]
async fn transport_idle_racing_call_waits_for_its_close_and_gets_a_reply() {
    let mut f = Fixture::start(false).await;
    let first = echo(&f.shared, "racing", CallOptions::default()).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    let (closing, epoch) = begin_close(&f, "racing");
    let shared = f.shared.clone();
    let mut waiting = Box::pin(echo(&shared, "racing", CallOptions::default()));
    assert!(poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx)))
        .await
        .is_pending());
    // Nothing prevents an unrelated call from completing while the sweep is
    // paused exactly between claiming the racing key and closing its route.
    let unrelated = echo(&shared, "unrelated", CallOptions::default()).await;
    assert_ne!(unrelated, first);
    let key = closing.key.clone();
    f.ledger()
        .finish_close(&f.consumer, &key, epoch, closing.close(&f.consumer))
        .await;
    f.goodbye(first).await;
    assert_ne!(waiting.await, first);
    assert_eq!(f.counts(), (2, 1));
}

#[tokio::test]
async fn transport_idle_close_wait_is_bounded_for_the_racing_call() {
    let mut f = Fixture::start(false).await;
    let first = echo(&f.shared, "stalled", CallOptions::default()).await;
    tokio::time::advance(Duration::from_secs(600)).await;
    let (closing, epoch) = begin_close(&f, "stalled");
    let ledger = f.ledger().clone();
    let consumer = f.consumer.clone();
    let finished = tokio::spawn(async move {
        let key = closing.key.clone();
        ledger
            .finish_close(&consumer, &key, epoch, async {
                closing.close(&consumer).await;
                std::future::pending::<()>().await;
            })
            .await;
    });
    f.goodbye(first).await;
    let mut waiting = Box::pin(echo(&f.shared, "stalled", CallOptions::default()));
    assert!(poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx)))
        .await
        .is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_secs(5), finished)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(waiting.await, first);
}

#[tokio::test]
async fn transport_idle_retires_nightly_and_summary_child_routes() {
    let mut f = Fixture::start(false).await;
    let nightly = crate::dreamer::run::child_session("test-nightly", 0, 0);
    let summary = "parent:mc-summary:0";
    for (session, prompt) in [
        (&*nightly, "Nightly maintenance"),
        (summary, "<new_messages>\n1 sample\n</new_messages>"),
    ] {
        let session = super::super::SessionRef::new("test-runner", "test-harness", session);
        let request = SendRequest::new(prompt, "send-1").with_runner_params(
            json!({
                "model": {"provider": "test", "model": "test-model"},
                "system": "system",
                "generation": {"max_output_tokens": 1000},
                "stop_when": {"max_steps": 1},
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let selector = Some(scope(1));
        let send = f
            .client
            .call_raw(
                &session,
                LLM_RUNNER_ROLE,
                ops::SESSION_SEND,
                &request,
                selector.clone(),
            )
            .await
            .unwrap();
        let send: SendReply = cortexkit_role_llm_runner::wire::read_reply(&send).unwrap();
        let params = json!({"run_id":send.run_id.unwrap()});
        let result = f
            .client
            .call_raw(
                &session,
                LLM_RUNNER_ROLE,
                ops::RUN_RESULT,
                &params,
                selector,
            )
            .await
            .unwrap();
        let result: RunResult = cortexkit_role_llm_runner::wire::read_reply(&result).unwrap();
        assert_eq!(result.state, states::COMPLETED);
    }
    assert_eq!(f.counts(), (2, 0));
    tokio::time::advance(Duration::from_secs(600)).await;
    f.sweep().await;
    assert_eq!(f.counts(), (0, 2));
    let Event::Goodbye(first) = f.event().await else {
        panic!("expected a child route close")
    };
    let Event::Goodbye(second) = f.event().await else {
        panic!("expected a child route close")
    };
    assert_ne!(first, second);
}
