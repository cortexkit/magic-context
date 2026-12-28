use super::*;
use futures_util::FutureExt;
use std::future::Future;
use subc_client_rs::config::{
    ConfigError, ConfigGetReply, ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView,
};
use subc_protocol::{ErrorBody, Frame, FrameType, ModuleHelloAckBody, PROTOCOL_VERSION};
use subc_transport::{authenticate_server, read_frame, write_frame, ConnectionInfo, Endpoint};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::{self, timeout, Instant as TestInstant};

const PROJECT: &str = "pj-catalog";
// Socket handshakes finish before a test pauses the catalog's policy clock.
// This is failure-only protection for a hung exchange. The filtered 13-test
// file took 0.07 s on Linux; charging this one limit to that entire run and
// counting Windows Arm as 25 times Linux gives 1.75 s, whose 50-fold headroom
// is still below this watchdog.
const CATALOG_IO: Duration = Duration::from_secs(120);

fn head_catalog() -> Vec<u8> {
    body(json!({"preset":"head","params":{"compacting":true}}))
}

fn assert_memory_tool(answer: Result<Vec<u8>, Refusal>, expected: bool) {
    let answer: Value = serde_json::from_slice(&answer.unwrap()).unwrap();
    assert_eq!(
        answer["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "ctx_memory"),
        expected,
        "catalog: {answer}"
    );
}

fn assert_elapsed(start: TestInstant, seconds: u64) {
    let expected = Duration::from_secs(seconds);
    let elapsed = start.elapsed();
    assert!(
        (expected..=expected + Duration::from_millis(1)).contains(&elapsed),
        "catalog took {elapsed:?}, expected {expected:?}"
    );
}

fn assert_catalog_waits(call: impl Future<Output = Result<Vec<u8>, Refusal>>) {
    if let Some(answer) = call.now_or_never() {
        panic!(
            "catalog finished with settings unread: {:?}",
            answer.map(|_| ())
        );
    }
}

async fn next(wire: &mut TcpStream) -> Frame {
    read_frame(wire).await.unwrap().unwrap()
}

async fn next_with_watchdog(wire: &mut TcpStream) -> Frame {
    timeout(CATALOG_IO, next(wire))
        .await
        .expect("module frame watchdog")
}

fn hold_catalog_clock() -> oneshot::Sender<()> {
    time::pause();
    // Paused Tokio time can still jump to the catalog deadline while the
    // socket waits for the OS. A blocking task prevents auto-advance until
    // the test drops the sender; the fake daemon decides when settings arrive.
    let (release, hold) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = hold.blocking_recv();
    });
    release
}

async fn reply(wire: &mut TcpStream, frame: &Frame, ty: FrameType, body: impl serde::Serialize) {
    write_frame(
        wire,
        &Frame::build(
            ty,
            frame.header.flags,
            0,
            0,
            frame.header.corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
    )
    .await
    .unwrap();
}

struct CatalogFixture {
    dir: tempfile::TempDir,
    handler: Handler,
    handle: subc_client_rs::ModuleHandle,
    wire: TcpStream,
    hello: Frame,
    serve: tokio::task::JoinHandle<()>,
}

impl Drop for CatalogFixture {
    fn drop(&mut self) {
        self.serve.abort();
    }
}

async fn catalog_fixture(advertise_projects: bool) -> CatalogFixture {
    catalog_fixture_with_user_settings(advertise_projects, json!({})).await
}

async fn catalog_fixture_with_user_settings(
    advertise_projects: bool,
    user_settings: Value,
) -> CatalogFixture {
    settings_fixture(advertise_projects, user_settings, false).await
}

async fn settings_fixture(
    advertise_projects: bool,
    user_settings: Value,
    known_fit_project: bool,
) -> CatalogFixture {
    let dir = tempfile::tempdir().unwrap();
    // With a group-writable umask the writer of the connection file would
    // refuse this folder.
    crate::private_permissions::tighten_tree(dir.path());
    let connection = dir.path().join("connection.json");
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
        daemon_ver: "test".into(),
    };
    subc_transport::connection_file::write_atomic(&connection, &info).unwrap();
    let store = known_fit_project.then(|| {
        let path = dir.path().join("sessions.db");
        let store = crate::store::Store::open(&path).unwrap();
        store.save(&SessionRef::new("old-runner", "old-harness", "old-session"), &crate::store::Durable::default()).unwrap();
        // A prior process knew the project, without a Setup in this process.
        rusqlite::Connection::open(path).unwrap().execute(
            "INSERT INTO memory_contexts (runner, harness, session, context) VALUES ('old-runner', 'old-harness', 'old-session', ?1)",
            [json!({"project_id":PROJECT}).to_string()],
        ).unwrap();
        store
    });
    let module = Module::new(
        SubcRunnerClient::new(
            connection.clone(),
            Arc::new(ChildScopes::new("test-catalog")),
        ),
        crate::config::Config::Files(
            crate::config::Loader::with_user_path(dir.path().join("user.jsonc"))
                .managed(dir.path()),
        ),
        None,
        store,
    );
    let served = Handler::new(module.clone());
    let register = tokio::spawn(async move {
        let (handle, serve) =
            subc_client_rs::serve_with_handle(&connection, manifest(crate::MODULE_ID), served)
                .await
                .unwrap();
        (handle, tokio::spawn(async { serve.await.unwrap() }))
    });
    let (mut wire, _) = listener.accept().await.unwrap();
    authenticate_server(
        &mut wire,
        &info.key,
        &info.daemon_id,
        &info.daemon_ver,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let hello = next_with_watchdog(&mut wire).await;
    assert_eq!(hello.header.ty, FrameType::Hello);
    let mut capabilities = vec!["config.gate".into()];
    if advertise_projects {
        capabilities.push("config.settings.projects/v1".into());
    }
    reply(
        &mut wire,
        &hello,
        FrameType::HelloAck,
        ModuleHelloAckBody {
            negotiated_ver: PROTOCOL_VERSION,
            subc_ops: vec![],
            subc_capabilities: capabilities,
            storage: None,
            machine_id: None,
            resume_token: None,
        },
    )
    .await;
    let (handle, serve) = register.await.unwrap();
    let declare = next_with_watchdog(&mut wire).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&declare.body).unwrap()["op"],
        "config.declare"
    );
    reply(
        &mut wire,
        &declare,
        FrameType::Response,
        json!({"op":"config.declare"}),
    )
    .await;
    let user = next_with_watchdog(&mut wire).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&user.body).unwrap(),
        json!({"op":"config.get"})
    );
    let view = ConfigView::new(
        1,
        user_settings,
        Default::default(),
        vec![],
        ConfigStatus::Active,
    );
    let handler = Handler::new(module);
    if known_fit_project {
        handler
            .module
            .config()
            .loader()
            .unwrap()
            .link_fit_project_settings(handle.clone());
    }
    handler.config_apply(view.clone()).await.unwrap();
    reply(
        &mut wire,
        &user,
        FrameType::Response,
        ConfigGetReply::new(Some(view), None),
    )
    .await;
    let fixture = CatalogFixture {
        dir,
        handler,
        handle,
        wire,
        hello,
        serve,
    };
    fixture.bind(1, RouteRole::Tools, PROJECT);
    fixture.bind(2, RouteRole::Discovery, PROJECT);
    fixture
}

impl CatalogFixture {
    fn bind(&self, channel: u16, role: RouteRole, project: &str) {
        self.handler.bound.lock().unwrap().insert(
            channel,
            Bound {
                route: Route {
                    session: SessionRef::new("runner", MODULE_LEVEL_HARNESS, "catalog"),
                    project: Some(crate::route::Project {
                        id: project.into(),
                        root: self.dir.path().display().to_string(),
                    }),
                    workdir: None,
                    paying_agent: None,
                    chat_scope: None,
                    agent_id: None,
                },
                role,
                lab_scope: false,
            },
        );
    }

    fn request<'a>(
        &'a self,
        channel: u16,
        body: &'a [u8],
    ) -> impl Future<Output = Result<Vec<u8>, Refusal>> + 'a {
        self.handler
            .dispatch_at(channel, body, Instant::now(), Some(&self.handle))
    }

    fn project_view(&self, overlay: Option<Value>) -> ConfigView {
        let layers = overlay
            .iter()
            .map(|overlay| {
                ConfigLayerSnapshot::file(
                    crate::MODULE_ID,
                    ConfigLayer::Project,
                    self.dir.path().join("project.jsonc").display().to_string(),
                    Some(serde_json::to_vec(overlay).unwrap()),
                )
            })
            .collect();
        let mut view = ConfigView::new(
            2,
            overlay.unwrap_or_else(|| json!({})),
            Default::default(),
            layers,
            ConfigStatus::Active,
        );
        view.project_id = Some(PROJECT.into());
        view
    }
}

fn body(arguments: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"name":"tool.catalog","arguments":arguments})).unwrap()
}

const IGNORED: &str = "the project's settings file is ignored until it is fixed";
const APPLIES: &str = "the project's settings apply again";

fn refused(message: &str) -> ConfigError {
    ConfigError::Refused(ErrorBody::new("value_invalid", message))
}

fn worker_setup() -> Vec<u8> {
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupRequest};

    wire::encode(
        ops::COMPACTION_SETUP,
        &SetupRequest::new(
            "worker",
            ModelRef::new("anthropic", "claude-opus-5-5"),
            200_000,
            1_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            Vec::new(),
            1,
        ),
    )
}

async fn project_get(wire: &mut TcpStream, project: &str) -> Frame {
    let get = next_with_watchdog(wire).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&get.body).unwrap(),
        json!({"op":"config.get","project_id":project})
    );
    get
}

async fn reply_marker(wire: &mut TcpStream) {
    let marker = project_get(wire, "zz-marker").await;
    // The marker is a delivery fence, not a second project refusal to log.
    reply(
        wire,
        &marker,
        FrameType::Response,
        ConfigGetReply::new(None, None),
    )
    .await;
}

enum FirstCatalogAnswer {
    View,
    Gated,
    NoView,
}

async fn assert_catalog_queues_while_first_refresh_is_on_wire(
    setup_first: bool,
    answer: FirstCatalogAnswer,
) {
    let mut fixture = catalog_fixture(true).await;
    fixture.bind(3, RouteRole::Compaction, PROJECT);
    let request = head_catalog();
    let setup = worker_setup();
    let view = fixture.project_view(Some(json!({"memory":{"enabled":false}})));
    let hold = hold_catalog_clock();
    let start = TestInstant::now();
    let CatalogFixture {
        handler,
        handle,
        wire,
        ..
    } = &mut fixture;
    let call = |channel, body| handler.dispatch_at(channel, body, Instant::now(), Some(handle));
    let mut first = if setup_first {
        call(3, &setup).await.unwrap();
        None
    } else {
        Some(Box::pin(call(1, &request)))
    };
    let get = match first.as_mut() {
        Some(first) => tokio::select! {
            biased;
            _ = first => panic!("catalog answered before the project refresh"),
            get = project_get(wire, PROJECT) => get,
        },
        None => project_get(wire, PROJECT).await,
    };
    let mut second = Box::pin(call(2, &request));
    assert!(second.as_mut().now_or_never().is_none());
    assert!(handle.refresh_project_config("zz-marker"));
    match answer {
        FirstCatalogAnswer::View => {
            reply(
                wire,
                &get,
                FrameType::Response,
                ConfigGetReply::new(Some(view.clone()), None),
            )
            .await
        }
        FirstCatalogAnswer::Gated => {
            reply(
                wire,
                &get,
                FrameType::Error,
                ErrorBody::new("config_gated", "gated for now"),
            )
            .await
        }
        FirstCatalogAnswer::NoView => {
            reply(
                wire,
                &get,
                FrameType::Response,
                ConfigGetReply::new(None, None),
            )
            .await
        }
    }
    let second_get = project_get(wire, PROJECT).await;
    reply(
        wire,
        &second_get,
        FrameType::Response,
        ConfigGetReply::new(Some(view), None),
    )
    .await;
    reply_marker(wire).await;
    assert_memory_tool(second.await, false);
    if let Some(first) = first {
        assert_memory_tool(first.await, false);
    }
    assert_eq!(TestInstant::now(), start);
    drop(hold);
}

#[tokio::test]
async fn setup_then_catalog_sends_two_refreshes() {
    assert_catalog_queues_while_first_refresh_is_on_wire(true, FirstCatalogAnswer::View).await;
}

#[tokio::test]
async fn two_catalogs_send_two_refreshes() {
    assert_catalog_queues_while_first_refresh_is_on_wire(false, FirstCatalogAnswer::View).await;
}

#[tokio::test]
async fn catalog_uses_second_refresh_immediately_after_config_gated() {
    assert_catalog_queues_while_first_refresh_is_on_wire(true, FirstCatalogAnswer::Gated).await;
}

#[tokio::test]
async fn catalog_uses_second_refresh_immediately_after_no_view() {
    assert_catalog_queues_while_first_refresh_is_on_wire(true, FirstCatalogAnswer::NoView).await;
}

async fn fit_settings_fixture() -> CatalogFixture {
    let fixture = settings_fixture(
        true,
        json!({"memory":{"enabled":false,"injection_budget_tokens":733}}),
        true,
    )
    .await;
    fixture.bind(3, RouteRole::Compaction, PROJECT);
    fixture
}

async fn fit_limit(handler: &Handler) -> Result<Value, Refusal> {
    handler
        .module
        .app_request("memories.fit", json!({"project":PROJECT}))
        .await
        .map(|response| response["limit"].clone())
}

#[tokio::test]
async fn linked_fit_reads_project_settings_and_receives_gate_refusals() {
    let mut fixture = fit_settings_fixture().await;
    let view = fixture.project_view(Some(
        json!({"memory":{"enabled":false,"injection_budget_tokens":1733}}),
    ));
    let hold = hold_catalog_clock();
    let CatalogFixture {
        handler,
        handle,
        wire,
        ..
    } = &mut fixture;
    assert_eq!(fit_limit(handler).await.unwrap_err().code, "transient");
    let get = project_get(wire, PROJECT).await;
    assert!(handle.refresh_project_config("zz-marker"));
    reply(
        wire,
        &get,
        FrameType::Error,
        ErrorBody::new("config_gated", "gated for now"),
    )
    .await;
    reply_marker(wire).await;
    assert_eq!(
        fit_limit(handler).await.unwrap(),
        json!({"tokens":733,"source":"setting_without_project_folder"})
    );
    // Setup can still request settings during the Simulator's backoff.
    handler
        .dispatch_at(3, &worker_setup(), Instant::now(), Some(handle))
        .await
        .unwrap();
    let get = project_get(wire, PROJECT).await;
    assert!(handle.refresh_project_config("zz-marker"));
    reply(
        wire,
        &get,
        FrameType::Response,
        ConfigGetReply::new(Some(view), None),
    )
    .await;
    reply_marker(wire).await;
    assert_eq!(
        fit_limit(handler).await.unwrap(),
        json!({"tokens":1733,"source":"setting"})
    );
    drop(hold);
}

async fn assert_fit_refusal_keeps_chat_warning(setup_while_pending: bool) {
    let mut fixture = fit_settings_fixture().await;
    let capture = crate::test_log::capture();
    let hold = hold_catalog_clock();
    let CatalogFixture {
        handler,
        handle,
        wire,
        ..
    } = &mut fixture;
    let setup = worker_setup();
    let error = ErrorBody::new("value_invalid", "project settings are malformed");
    assert_eq!(fit_limit(handler).await.unwrap_err().code, "transient");
    let get = project_get(wire, PROJECT).await;
    if setup_while_pending {
        handler
            .dispatch_at(3, &setup, Instant::now(), Some(handle))
            .await
            .unwrap();
    } else {
        assert!(handle.refresh_project_config("zz-marker"));
    }
    reply(wire, &get, FrameType::Error, &error).await;
    if !setup_while_pending {
        reply_marker(wire).await;
        assert_eq!(capture.count(IGNORED), 1, "{}", capture.text());
        handler
            .dispatch_at(3, &setup, Instant::now(), Some(handle))
            .await
            .unwrap();
    }
    let after_setup = project_get(wire, PROJECT).await;
    assert!(handle.refresh_project_config("zz-marker"));
    reply(wire, &after_setup, FrameType::Error, &error).await;
    reply_marker(wire).await;
    let logs = capture.text();
    let warnings: Vec<_> = logs
        .lines()
        .filter(|line| {
            line.contains("WARN") && (line.contains(IGNORED) || line.contains("memory fit"))
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{logs}");
    for expected in [
        IGNORED,
        PROJECT,
        "value_invalid",
        "project settings are malformed",
    ] {
        assert!(warnings[0].contains(expected), "missing {expected}: {logs}");
    }
    assert_eq!(
        fit_limit(handler).await.unwrap(),
        json!({"tokens":733,"source":"setting_without_project_folder"})
    );
    drop(hold);
}

#[tokio::test]
async fn fit_then_setup_before_refusal_keeps_the_base_warning() {
    assert_fit_refusal_keeps_chat_warning(true).await;
}

#[tokio::test]
async fn fit_only_refusal_logs_once_and_later_setup_deduplicates() {
    assert_fit_refusal_keeps_chat_warning(false).await;
}

#[tokio::test]
async fn refused_project_catalog_wakes_and_answers_without_waiting_again() {
    let fixture = catalog_fixture(true).await;
    let request = head_catalog();
    let capture = crate::test_log::capture();
    time::pause();
    let start = TestInstant::now();
    let mut waiting = Box::pin(fixture.request(1, &request));
    assert!(waiting.as_mut().now_or_never().is_none());
    fixture
        .handler
        .on_project_config_error(PROJECT.into(), refused("/transform_mode is not valid here"))
        .await;
    let answer = waiting.await;
    assert_elapsed(start, 0);
    assert_memory_tool(answer, true);

    for channel in [2, 1] {
        let start = TestInstant::now();
        let answer = fixture.request(channel, &request).await;
        assert_elapsed(start, 0);
        assert_memory_tool(answer, true);
        fixture
            .handler
            .on_project_config_error(PROJECT.into(), refused("/transform_mode is not valid here"))
            .await;
    }
    let logs = capture.text();
    assert_eq!(capture.count(IGNORED), 1, "{logs}");
    for expected in [
        "WARN",
        PROJECT,
        "value_invalid",
        "/transform_mode is not valid here",
    ] {
        assert!(logs.contains(expected), "missing {expected}: {logs}");
    }
}

#[tokio::test]
async fn project_refusal_logs_only_state_changes_and_a_valid_view_applies_again() {
    let fixture = catalog_fixture(true).await;
    let request = head_catalog();
    let capture = crate::test_log::capture();
    time::pause();
    for message in [
        "/a is not valid here",
        "/b is not valid here",
        "/a is not valid here",
    ] {
        fixture
            .handler
            .on_project_config_error(PROJECT.into(), refused(message))
            .await;
    }
    let view = fixture.project_view(Some(json!({"memory":{"enabled":false}})));
    for _ in 0..2 {
        fixture.handler.config_apply(view.clone()).await.unwrap();
        let start = TestInstant::now();
        let answer = fixture.request(2, &request).await;
        assert_elapsed(start, 0);
        assert_memory_tool(answer, false);
    }
    fixture
        .handler
        .on_project_config_error(PROJECT.into(), refused("/a is not valid here"))
        .await;
    let start = TestInstant::now();
    let answer = fixture.request(1, &request).await;
    assert_elapsed(start, 0);
    // The last good settings switched memory off, and still do.
    assert_memory_tool(answer, false);

    let logs = capture.text();
    let changes: Vec<_> = logs
        .lines()
        .filter(|line| line.contains(IGNORED) || line.contains(APPLIES))
        .collect();
    assert_eq!(changes.len(), 5, "{logs}");
    for (line, expected) in changes.iter().zip([
        "/a is not valid here",
        "/b is not valid here",
        "/a is not valid here",
        APPLIES,
        "/a is not valid here",
    ]) {
        assert!(line.contains(expected), "{logs}");
    }
    assert!(
        changes[3].contains("INFO") && changes[3].contains(PROJECT),
        "{logs}"
    );
}

#[tokio::test]
async fn transient_project_errors_do_not_end_the_catalog_wait() {
    let fixture = catalog_fixture(true).await;
    let request = head_catalog();
    let capture = crate::test_log::capture();
    time::pause();
    let start = TestInstant::now();
    let mut waiting = Box::pin(fixture.request(1, &request));
    assert!(waiting.as_mut().now_or_never().is_none());
    for error in [
        ConfigError::Protocol("missing project view".into()),
        ConfigError::ConnectionClosed,
    ] {
        fixture
            .handler
            .on_project_config_error(PROJECT.into(), error)
            .await;
        assert!(waiting.as_mut().now_or_never().is_none());
    }
    assert_memory_tool(waiting.await, true);
    assert_elapsed(start, 5);
    assert_eq!(capture.count(IGNORED), 0, "{}", capture.text());
}

#[tokio::test]
async fn setup_still_answers_immediately_after_a_project_refusal() {
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_compaction::setup::{ModelRef, SetupAnswer, SetupRequest};

    let fixture = catalog_fixture(true).await;
    fixture.bind(3, RouteRole::Compaction, PROJECT);
    let body = wire::encode(
        ops::COMPACTION_SETUP,
        &SetupRequest::new(
            "worker",
            ModelRef::new("anthropic", "claude-opus-5-5"),
            200_000,
            1_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            Vec::new(),
            1,
        ),
    );
    fixture
        .handler
        .on_project_config_error(PROJECT.into(), refused("/transform_mode is not valid here"))
        .await;
    time::pause();
    let start = TestInstant::now();
    let reply = fixture.request(3, &body).await.unwrap();
    assert_elapsed(start, 0);
    assert!(matches!(
        serde_json::from_slice(&reply).unwrap(),
        SetupAnswer::Ready
    ));
}

#[tokio::test]
async fn sdk_passes_the_project_refusal_and_later_catalogs_still_queue_a_refresh() {
    let mut fixture = catalog_fixture(true).await;
    let request = head_catalog();
    let _hold_clock = hold_catalog_clock();
    let CatalogFixture {
        handler,
        handle,
        wire,
        ..
    } = &mut fixture;
    let call = |channel| handler.dispatch_at(channel, &request, Instant::now(), Some(handle));
    let mut waiting = Box::pin(call(1));
    let get = tokio::select! {
        biased;
        _ = &mut waiting => panic!("catalog answered before the project refresh"),
        get = next(wire) => get,
    };
    let project_get = json!({"op":"config.get", "project_id":PROJECT});
    assert_eq!(
        serde_json::from_slice::<Value>(&get.body).unwrap(),
        project_get
    );
    assert!(waiting.as_mut().now_or_never().is_none());
    reply(
        wire,
        &get,
        FrameType::Error,
        ErrorBody::new("value_invalid", "/transform_mode is not valid here"),
    )
    .await;
    assert_memory_tool(waiting.await, true);

    let next_catalog = call(2).now_or_never().expect("known refusal must not wait");
    assert_memory_tool(next_catalog, true);
    let retry = next(wire).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&retry.body).unwrap(),
        project_get
    );
}

#[tokio::test]
async fn cold_scoped_catalog_waits_for_project_settings_without_setup() {
    let mut fixture = catalog_fixture(true).await;
    let view = fixture.project_view(Some(
        json!({"memory":{"enabled":false},"prompt_surface":{"default":"light"}}),
    ));
    let _hold_clock = hold_catalog_clock();
    let CatalogFixture {
        handler,
        handle,
        wire,
        hello,
        serve,
        ..
    } = &mut fixture;
    let arguments = json!({"preset":"head","params":{"compacting":true},"system_text":{"preset":"head","params":{"compacting":true}}});
    let request = body(arguments.clone());
    let answer = handler.dispatch_at(1, &request, Instant::now(), Some(handle));
    tokio::pin!(answer);
    let project = tokio::select! {
        biased;
        answer = &mut answer => panic!("cold catalog answered before fetching project settings: {:?}", answer.map(|bytes| serde_json::from_slice::<Value>(&bytes).unwrap()["tools"].as_array().unwrap().iter().map(|tool| tool["name"].clone()).collect::<Vec<_>>())),
        project = next(wire) => project,
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&project.body).unwrap(),
        json!({"op":"config.get","project_id":PROJECT})
    );
    assert!((&mut answer).now_or_never().is_none());
    reply(
        wire,
        &project,
        FrameType::Response,
        ConfigGetReply::new(Some(view), None),
    )
    .await;
    let answer: Value = serde_json::from_slice(&answer.await.unwrap()).unwrap();
    let tools = answer["tools"].as_array().unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["ctx_reduce", "ctx_expand", "ctx_note", "ctx_search"]
    );
    let mut explicit_light = arguments.clone();
    explicit_light["system_text"]["params"]["surface"] = json!("light");
    let explicit: Value = serde_json::from_slice(
        &handler
            .dispatch_at(2, &body(explicit_light), Instant::now(), Some(handle))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        answer["system_text"]["text"],
        explicit["system_text"]["text"]
    );
    let mut composed = arguments;
    composed["composition"] = json!({"providers":[{"provider":"magic-context","tools":tools.iter().map(|tool|json!({"name":tool["name"]})).collect::<Vec<_>>()}],"compaction":{"provider":"magic-context"}});
    let composed: Value = serde_json::from_slice(
        &handler
            .dispatch_at(2, &body(composed), Instant::now(), Some(handle))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(composed["tools"], answer["tools"]);
    assert_eq!(
        composed["system_text"]["text"],
        answer["system_text"]["text"]
    );

    write_frame(
        wire,
        &Frame::build(FrameType::Goodbye, hello.header.flags, 0, 0, 0, vec![]).unwrap(),
    )
    .await
    .unwrap();
    serve.await.unwrap();
}

#[tokio::test]
async fn overlapping_catalogs_use_project_settings_when_they_arrive() {
    let fixture = catalog_fixture(true).await;
    let request = head_catalog();
    time::pause();
    let mut first = Box::pin(fixture.request(1, &request));
    assert_catalog_waits(first.as_mut());
    time::advance(Duration::from_secs(2)).await;
    let mut second = Box::pin(fixture.request(2, &request));
    assert_catalog_waits(second.as_mut());
    time::advance(Duration::from_secs(1)).await;
    assert_catalog_waits(first.as_mut());
    assert_catalog_waits(second.as_mut());
    fixture
        .handler
        .config_apply(fixture.project_view(Some(json!({"memory":{"enabled":false}}))))
        .await
        .unwrap();
    assert_memory_tool(
        first.now_or_never().expect("first catalog should wake"),
        false,
    );
    assert_memory_tool(
        second.now_or_never().expect("second catalog should wake"),
        false,
    );
}

#[tokio::test]
async fn catalogs_for_one_project_share_fallback_deadline() {
    const USER_DESCRIPTION: &str = "Description from user settings";
    let fixture = catalog_fixture_with_user_settings(
        true,
        json!({"prompt_surface":{"tool_descriptions":{"ctx_memory":USER_DESCRIPTION}}}),
    )
    .await;
    let request = head_catalog();
    time::pause();
    let start = TestInstant::now();
    let mut calls = Vec::new();
    let mut elapsed = Duration::ZERO;
    for (channel, arrival_ms) in [(1, 0), (2, 500), (1, 3000), (2, 4900)] {
        let arrival = Duration::from_millis(arrival_ms);
        time::advance(arrival - elapsed).await;
        elapsed = arrival;
        let mut call = Box::pin(fixture.request(channel, &request));
        assert_catalog_waits(call.as_mut());
        calls.push(call);
    }

    let assert_user_catalog = |answer: Result<Vec<u8>, Refusal>| {
        let answer: Value = serde_json::from_slice(&answer.unwrap()).unwrap();
        let memory = answer["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "ctx_memory")
            .expect("user settings enable memory");
        assert_eq!(memory["description"], USER_DESCRIPTION);
    };
    let check_fallback = |call| async move {
        let answer = time::timeout_at(start + Duration::from_secs(6), call)
            .await
            .expect("catalog missed the project fallback deadline");
        assert_elapsed(start, 5);
        assert_user_catalog(answer);
    };
    futures_util::future::join_all(calls.into_iter().map(check_fallback)).await;

    let after_fallback = fixture.request(2, &request).now_or_never();
    assert_user_catalog(after_fallback.expect("fallback must not wait again"));

    // A late view supersedes the user-only fallback.
    fixture
        .handler
        .config_apply(fixture.project_view(Some(json!({"memory":{"enabled":false}}))))
        .await
        .unwrap();
    let next = fixture.request(1, &request).now_or_never();
    assert_memory_tool(next.expect("delivered settings must not wait"), false);
}

#[tokio::test]
async fn another_projects_catalog_answers_while_first_waits() {
    const OTHER_PROJECT: &str = "pj-other";
    let fixture = catalog_fixture(true).await;
    fixture.bind(3, RouteRole::Tools, OTHER_PROJECT);
    let request = head_catalog();
    time::pause();
    let mut first = Box::pin(fixture.request(1, &request));
    assert_catalog_waits(first.as_mut());
    let mut other = Box::pin(fixture.request(3, &request));
    assert_catalog_waits(other.as_mut());

    let mut view = fixture.project_view(Some(json!({"memory":{"enabled":false}})));
    view.project_id = Some(OTHER_PROJECT.into());
    fixture.handler.config_apply(view).await.unwrap();
    assert_memory_tool(other.now_or_never().expect("other project is ready"), false);
    assert_catalog_waits(first.as_mut());
    assert_memory_tool(first.await, true);
}

async fn catalog_uses_settings_delivered_after(delay: Duration) {
    let fixture = catalog_fixture(true).await;
    let request = head_catalog();
    time::pause();
    let mut call = Box::pin(fixture.request(1, &request));
    assert_catalog_waits(call.as_mut());
    time::advance(delay).await;
    assert_catalog_waits(call.as_mut());
    fixture
        .handler
        .config_apply(fixture.project_view(Some(json!({"memory":{"enabled":false}}))))
        .await
        .unwrap();
    assert_memory_tool(call.now_or_never().expect("view arrived"), false);
    assert_memory_tool(
        fixture
            .request(2, &request)
            .now_or_never()
            .expect("view is cached"),
        false,
    );
}

#[tokio::test]
async fn catalog_uses_settings_delivered_at_500_ms() {
    catalog_uses_settings_delivered_after(Duration::from_millis(500)).await;
}

#[tokio::test]
async fn catalog_uses_settings_delivered_at_2500_ms() {
    catalog_uses_settings_delivered_after(Duration::from_millis(2500)).await;
}

#[tokio::test]
async fn catalog_uses_settings_delivered_at_4900_ms() {
    catalog_uses_settings_delivered_after(Duration::from_millis(4900)).await;
}

#[tokio::test]
async fn catalog_does_not_wait_for_known_absent_or_unsupported_project_settings() {
    let fixture = catalog_fixture(false).await;
    let request = head_catalog();
    fixture
        .handler
        .config_apply(fixture.project_view(None))
        .await
        .unwrap();
    time::pause();
    let no_overlays = fixture.request(1, &request).now_or_never();
    assert_memory_tool(no_overlays.expect("empty project view is known"), true);

    fixture.bind(3, RouteRole::Tools, "pj-unsupported");
    let mut waiting = Box::pin(fixture.request(3, &request));
    assert!(waiting.as_mut().now_or_never().is_none());
    fixture
        .handler
        .on_config_error(ConfigError::Refused(ErrorBody::new(
            "unknown_control_op",
            "project settings are not supported",
        )))
        .await;
    assert_memory_tool(waiting.now_or_never().expect("support is known"), true);
    let unsupported = fixture.request(3, &request).now_or_never();
    assert_memory_tool(unsupported.expect("unsupported daemon must not wait"), true);
}
