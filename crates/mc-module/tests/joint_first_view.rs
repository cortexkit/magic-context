//! Check when a new chat's first memory view reaches the model, with the published
//! daemon and Magic Context binaries and both Model Runner builds.
//! The HTTP model and the credential and scope fixtures only serve this test's scratch chat.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cortexkit_role_compaction::wire;
use serde_json::{json, Value};
use subc_client_rs::{
    async_trait, BindDecision, CallError, CallOptions, ConsumerOptions, HandlerOutcome,
    ModuleHandler, RequestCtx, RouteBindRequest, SubcConsumer,
};
use subc_protocol::manifest::{
    CapabilityDeclarations, Concurrency, ManagementOperation, ManagementOperationKind,
    ModuleManifest, ProviderRole,
};
use subc_protocol::scope::{
    ScopeCarrier, ScopeKind, ScopeRecord, ScopeRecordOutcome, ScopeSelector,
};
use subc_protocol::{BindIdentity, Frame, FrameType, Principal, RouteTarget};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

const RUNNER: &str = "broca";
const MC: &str = "magic-context";
const OWNER: &str = "joint-scope-owner";
const VAULT: &str = "claustrum";
const PROJECTS: &str = "entorhinal";
const AGENT: &str = "joint-head";
const APP: &str = "joint.app_request";
const CHAT: &str = "joint-first-view-chat";
const PROJECT: &str = "pj-joint-first-view";
const MODEL: &str = "claude-opus-4-8";
const MEMORY: &str = "The verification lighthouse is painted ultraviolet.";
const CREDENTIAL: &str = "apikey:anthropic:joint";
const FIRST: &str = "Joint test turn one: say hello.";
const NEXT: &str = "Joint test turn two: say goodbye.";
const OWNER_CONNECTION: &str = "MC_JOINT_OWNER_CONNECTION";
const RUNNER_BINARY: &str = "MC_JOINT_EXEC_RUNNER";
const OBSERVED_CONNECTION: &str = "MC_JOINT_OBSERVED_CONNECTION";
const HELPER: &[&str] = &[
    "first_view_memory_in_first_request",
    "--exact",
    "--ignored",
    "--nocapture",
    "--",
];
const WAIT: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(20);
const SETUP_BUDGET: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    First,
    Empty,
    Control,
    Late,
}

impl Case {
    fn name(self) -> &'static str {
        match self {
            Self::First => "memory-first",
            Self::Empty => "empty",
            Self::Control => "public-control",
            Self::Late => "late",
        }
    }
}

struct Programs {
    daemon: PathBuf,
    mc: PathBuf,
    private: PathBuf,
    public: PathBuf,
}

impl Programs {
    fn read() -> Self {
        fn required(name: &str) -> PathBuf {
            let path = std::env::var_os(name)
                .unwrap_or_else(|| panic!("{name} must name the supplied Linux executable."));
            PathBuf::from(path)
                .canonicalize()
                .unwrap_or_else(|error| panic!("{name} does not name a readable file: {error}"))
        }
        Self {
            daemon: required("MC_JOINT_SUBC_BIN"),
            mc: required("MC_JOINT_MC_BIN"),
            private: required("MC_JOINT_PRIVATE_BROCA_BIN"),
            public: required("MC_JOINT_PUBLIC_BROCA_BIN"),
        }
    }
}

struct Trace {
    start: Instant,
    events: Mutex<Vec<Value>>,
    first_model: tokio::sync::Notify,
}

impl Trace {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            events: Mutex::default(),
            first_model: tokio::sync::Notify::new(),
        })
    }

    fn push(&self, event: &str, data: Value) -> usize {
        let mut events = self.events.lock().unwrap();
        let seq = events.len() + 1;
        events.push(
            json!({"seq":seq, "ms":self.start.elapsed().as_secs_f64()*1000.0,
            "event":event, "data":data}),
        );
        seq
    }

    fn events(&self, kind: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event["event"] == kind)
            .cloned()
            .collect()
    }

    async fn wait(&self, kind: &str, count: usize) -> Vec<Value> {
        timeout(WAIT, async {
            loop {
                let events = self.events(kind);
                if events.len() >= count {
                    return events;
                }
                sleep(POLL).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {count} {kind} events"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses the supplied daemon, Magic Context and two Model Runner executables"]
async fn first_view_memory_in_first_request() {
    if let Some(binary) = std::env::var_os(RUNNER_BINARY) {
        // The supervisor adds its own --subc argument and Broca refuses two.
        // Exec in place with one argument, preserving the supervised PID and
        // inherited registration descriptors without reading or changing them.
        let connection = PathBuf::from(std::env::var_os(OBSERVED_CONNECTION).unwrap());
        timeout(WAIT, async {
            while !connection.exists() {
                sleep(POLL).await;
            }
        })
        .await
        .expect("wire relay connection file was not published");
        let error = std::process::Command::new(binary)
            .arg("--subc")
            .arg(connection)
            .exec();
        panic!("could not exec the supplied Model Runner: {error}");
    } else if let Some(connection) = std::env::var_os(OWNER_CONNECTION) {
        serve_owner(Path::new(&connection)).await;
    } else {
        exercise(Case::First).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses the supplied daemon, Magic Context and two Model Runner executables"]
async fn first_view_nothing_to_show() {
    exercise(Case::Empty).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses the supplied daemon, Magic Context and two Model Runner executables"]
async fn first_view_public_control() {
    exercise(Case::Control).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses the supplied daemon, Magic Context and two Model Runner executables"]
async fn first_view_arrives_late() {
    exercise(Case::Late).await;
}

fn write_json(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn seed_memory(path: &Path, case: Case) {
    use mc_db::context_db::FRESH_SCHEMA;
    use mc_db::context_migrations::{upgrade_through, PLUGIN_SCHEMA_VERSION};
    use mc_db::memory_writes::{save, Writer};

    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut conn =
        mc_base::sqlite_checkpoint::open_context(path, rusqlite::OpenFlags::default()).unwrap();
    conn.execute_batch(&FRESH_SCHEMA.replace(":applied_at", "0"))
        .unwrap();
    // The supplied alpha6 release opens schema 124. Create it through the real
    // migrations rather than relabelling a database made by a newer build.
    upgrade_through(&mut conn, i64::from(PLUGIN_SCHEMA_VERSION), 124).unwrap();
    if case != Case::Empty {
        let writer = Writer {
            harness: "joint-fixture",
            session: "joint-memory-author",
            project: PROJECT,
            authority: None,
            line: None,
        };
        assert!(save(&mut conn, &writer, "PROJECT_RULES", MEMORY)
            .unwrap()
            .memory_id
            .is_some());
    }
}

fn configure_model(root: &Path, url: &str) {
    let list = json!({"catalog_version": 1, "resolved_at_ms": 1, "source":"models.dev",
    "models":{(format!("anthropic/{MODEL}")):{
        "existence":"present", "limit.context":200000, "limit.output":8192,
        "capability.tool_call":true, "capability.attachment":false,
        "capability.reasoning":false,
        "wire.api":{"from":"curated", "value":format!("{url}/v1")},
        "wire.npm":{"from":"provider", "value":"@ai-sdk/anthropic"}
    }}});
    write_json(&root.join("broca/catalog/fusiform-lkg.json"), &list);
    let trust = fusiform_protocol::catalog_trust_path(&root.join("data/cortexkit"));
    write_json(
        &trust,
        &json!({"format":"cortexkit-catalog-trust/v1", "state":"verified",
        "id":"173606f05a72c4ea3aa76781a68c4c19", "since_ms":0, "key_list_seq":0,
        "reason":""}),
    );
    write_json(
        &root.join("broca.jsonc"),
        &json!({
            "session_storage":{"encryption":"off"},
            "providers":{"anthropic":{"base_url":url}}
        }),
    );
    write_json(
        &root.join("auth-methods.json"),
        &json!({"defaults":{"anthropic":"apikey"}}),
    );
}

fn principal(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

fn management(module_id: &str) -> RouteTarget {
    RouteTarget::ManagementSurface {
        module_id: module_id.into(),
    }
}

fn manifest(id: &str, ops: &[&str]) -> ModuleManifest {
    ModuleManifest::builder(id, "0.0.0")
        .provides(vec![ProviderRole::ManagementSurface {
            operations: ops
                .iter()
                .map(|name| ManagementOperation {
                    name: (*name).into(),
                    kind: ManagementOperationKind::Mutate,
                    description: None,
                })
                .collect(),
            config_schema: json!({}),
            observability: vec![],
            identity_scope: vec![],
            concurrency: Concurrency::ModuleManaged,
        }])
        .build()
}

fn options() -> CallOptions {
    CallOptions {
        timeout: WAIT,
        route_retry_deadline: WAIT,
        ..CallOptions::default()
    }
}

fn reply(result: Value) -> HandlerOutcome {
    HandlerOutcome::Response(serde_json::to_vec(&json!({"result":result})).unwrap())
}

struct Metadata;

#[async_trait]
impl ModuleHandler for Metadata {
    async fn on_bind(&self, _: &RouteBindRequest) -> BindDecision {
        BindDecision::accept()
    }

    async fn handle(&self, _: RequestCtx, bytes: Vec<u8>) -> HandlerOutcome {
        let call: Value = serde_json::from_slice(&bytes).unwrap();
        match call["method"].as_str() {
            Some("credential.list_scoped") => reply(json!({"credentials":[{
                "id":CREDENTIAL, "type":"apikey", "serves":["anthropic"],
                "provider_ids":["anthropic"], "auth_method":"apikey", "state":"active",
                "categories":["llm-provider"], "record_version":1, "operations":["read"]
            }], "view":"joint-vault", "grants":1, "grant_tuples":[]})),
            Some("credential.get_scoped") if call["params"]["credential_id"] == CREDENTIAL => {
                reply(
                    json!({"credential_id":CREDENTIAL, "payload":b"joint-provider-dummy-key",
                    "expires_at_ms":null, "record_version":1, "hosts":["127.0.0.1"]}),
                )
            }
            // Confirm the synthetic project named by the scope, with no
            // workspace and no custom memory profile.
            Some("context.project") => reply(json!({"project_id":PROJECT,"via":"root",
                "domain":null,"document":null,"members_digest":null,"workspace_id":null,
                "stamp":{"generation":1,"incarnation":"0123456789abcdef","logPosition":0}})),
            Some("context.session") => reply(json!({
                "agent":{"agent_id":AGENT,"generation":1,"status":"live","gone":null,"merged_into":null},
                "catalog_generations":[],"pins":[],
                "where":{"known":true,"status":"unclaimed","epoch":0,"stale":false},
                "stamp":{"generation":1,"incarnation":"0123456789abcdef","logPosition":0}})),
            _ => HandlerOutcome::Error {
                code: "not_found".into(),
                message: "No other fixture metadata".into(),
            },
        }
    }
}

struct App {
    consumer: SubcConsumer,
    route: tokio::sync::OnceCell<subc_client_rs::RouteHandle>,
}

#[async_trait]
impl ModuleHandler for App {
    async fn on_bind(&self, _: &RouteBindRequest) -> BindDecision {
        BindDecision::accept()
    }

    async fn handle(&self, _: RequestCtx, bytes: Vec<u8>) -> HandlerOutcome {
        let call: Value = serde_json::from_slice(&bytes).unwrap();
        let scope = ScopeSelector::new(principal(OWNER), CHAT, Some(1));
        let outcome = async {
            let route = self
                .route
                .get_or_try_init(|| {
                    self.consumer.open_route_scoped(
                        management(RUNNER),
                        BindIdentity::new("joint-app", CHAT),
                        scope,
                        options(),
                    )
                })
                .await?;
            self.consumer
                .request(
                    route,
                    serde_json::to_vec(&call["params"]).unwrap(),
                    options(),
                )
                .await
        }
        .await;
        match outcome {
            Ok(bytes) => reply(json!({"broca":serde_json::from_slice::<Value>(&bytes).unwrap()})),
            Err(CallError::Module(refusal)) => reply(json!({"refusal":refusal})),
            Err(error) => reply(json!({"error":format!("{error:?}")})),
        }
    }
}

async fn serve_owner(connection: &Path) {
    let mut manifest = manifest(OWNER, &[APP]);
    manifest.capabilities = Some(CapabilityDeclarations {
        provides: vec![subc_protocol::scope::AGENT_RUN_SCOPES_CAPABILITY.into()],
        requires: vec![],
        must_never_reach: vec![],
    });
    let consumer = SubcConsumer::connect(connection, ConsumerOptions::default())
        .await
        .unwrap();
    let app = App {
        consumer,
        route: tokio::sync::OnceCell::new(),
    };
    let (module, serving) = subc_client_rs::serve_with_handle(connection, manifest, app)
        .await
        .unwrap();
    let running = tokio::spawn(serving);
    let folder = connection
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("project");
    let mut scope = ScopeRecord::new(CHAT, 1, ScopeKind::Head)
        .with_workdir(Some(folder.to_str().unwrap().into()))
        .with_project_id(Some(PROJECT.into()));
    scope.carriers = vec![
        ScopeCarrier::new(principal(RUNNER)),
        ScopeCarrier::new(principal(MC)),
    ];
    scope.attributes.agent_id = Some(AGENT.into());
    let result = timeout(WAIT, module.scope_sync(1, vec![scope]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.results.len(), 1, "{result:?}");
    assert_eq!(
        result.results[0].outcome,
        ScopeRecordOutcome::Created,
        "{result:?}"
    );
    fs::write(connection.with_file_name("scope-ready"), b"ready").unwrap();
    let _ = timeout(Duration::from_secs(90), running).await;
}

async fn model_server(listener: TcpListener, trace: Arc<Trace>) -> io::Result<()> {
    loop {
        let (socket, _) = listener.accept().await?;
        let trace = trace.clone();
        tokio::spawn(async move {
            match timeout(WAIT, model_request(socket, &trace)).await {
                Ok(Ok(())) => {}
                result => {
                    trace.push("model_fixture_error", json!(format!("{result:?}")));
                }
            }
        });
    }
}

async fn model_request(mut socket: TcpStream, trace: &Trace) -> io::Result<()> {
    use tokio::io::AsyncBufReadExt;
    let mut input = tokio::io::BufReader::new(&mut socket);
    let mut line = String::new();
    input.read_line(&mut line).await?;
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut length = 0;
    loop {
        line.clear();
        if input.read_line(&mut line).await? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().map_err(io::Error::other)?;
            }
        }
    }
    if length > 1024 * 1024 {
        return Err(io::Error::other("model request unexpectedly large"));
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).await?;
    let body: Value = serde_json::from_slice(&body).map_err(io::Error::other)?;
    // Keep only the HTTP path and body, never the request's credential header.
    let seq = trace.push("model_request", json!({"path":path,"body":body}));
    trace.first_model.notify_one();
    let events = [
        json!({"type":"message_start","message":{"id":format!("msg_joint_{seq}"),
            "type":"message","role":"assistant","content":[],"model":MODEL,
            "usage":{"input_tokens":20,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Joint model reply."}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ];
    let mut response = String::new();
    for event in events {
        use std::fmt::Write as _;
        write!(
            response,
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap()
        )
        .unwrap();
    }
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len());
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

/// Observe the outbound Setup and apply-view calls and their replies. A
/// supervised module can receive calls on an inherited channel, so tap the
/// initiating program's ordinary daemon connection for each operation.
/// The relay never speaks for either program; the daemon still stamps callers.
async fn relay(
    listener: TcpListener,
    endpoint: subc_transport::Endpoint,
    trace: Arc<Trace>,
    late: bool,
) -> io::Result<()> {
    let hold = Arc::new(AtomicBool::new(late));
    loop {
        let (client, _) = listener.accept().await?;
        let endpoint = endpoint.clone();
        let (trace, hold) = (trace.clone(), hold.clone());
        tokio::spawn(async move {
            if let Err(error) = relay_connection(client, endpoint, &trace, &hold).await {
                trace.push("wire_fixture_error", json!(error.to_string()));
            }
        });
    }
}

async fn relay_connection(
    mut client: TcpStream,
    endpoint: subc_transport::Endpoint,
    trace: &Trace,
    hold: &AtomicBool,
) -> io::Result<()> {
    let mut daemon = timeout(
        WAIT,
        TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
    )
    .await??;
    client.set_nodelay(true)?;
    daemon.set_nodelay(true)?;
    timeout(WAIT, async {
        forward_auth(&mut client, &mut daemon).await?;
        forward_auth(&mut daemon, &mut client).await?;
        forward_auth(&mut client, &mut daemon).await
    })
    .await??;
    let (client_read, client_write) = client.into_split();
    let (daemon_read, daemon_write) = daemon.into_split();
    let calls = Mutex::new(HashMap::new());
    tokio::select! {
        result = relay_frames(client_read, daemon_write, true, trace, &calls, hold) => result,
        result = relay_frames(daemon_read, client_write, false, trace, &calls, hold) => result,
    }
}

async fn forward_auth(from: &mut TcpStream, to: &mut TcpStream) -> io::Result<()> {
    let mut size = [0; 4];
    from.read_exact(&mut size).await?;
    let length = u32::from_le_bytes(size);
    if length > subc_transport::MAX_AUTH_MESSAGE_LEN {
        return Err(io::Error::other("unexpected authentication message size"));
    }
    let mut bytes = vec![0; length as usize];
    from.read_exact(&mut bytes).await?;
    to.write_all(&size).await?;
    to.write_all(&bytes).await
}

type WireCalls = Mutex<HashMap<(bool, u16, u32, u64), (&'static str, usize)>>;

async fn relay_frames(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    from_module: bool,
    trace: &Trace,
    calls: &WireCalls,
    hold: &AtomicBool,
) -> io::Result<()> {
    let mut held = None;
    let mut release_at = None;
    loop {
        // A separate reader future keeps partially read frames intact while a
        // late view waits. All other calls and replies continue normally.
        let reading = subc_transport::read_frame(&mut from);
        tokio::pin!(reading);
        let frame = loop {
            if let Some(deadline) = release_at {
                tokio::select! {
                    result = &mut reading => break result,
                    reason = async {
                        tokio::select! {
                            () = trace.first_model.notified() => "first_model_request",
                            () = tokio::time::sleep_until(deadline) => "fixture_deadline",
                        }
                    } => {
                        let (frame, call_seq) = held.take().unwrap();
                        release_at = None;
                        trace.push("view_released", json!({"call_seq":call_seq,"reason":reason}));
                        forward_frame(&mut to, &frame).await?;
                    }
                }
            } else {
                break reading.await;
            }
        }
        .map_err(io::Error::other)?;
        let Some(frame) = frame else {
            return Ok(());
        };
        let header = &frame.header;
        let key = |direction| (direction, header.channel, header.epoch, header.corr);
        if header.ty == FrameType::Request && header.channel != 0 {
            if let Ok(payload) = serde_json::from_slice::<Value>(&frame.body) {
                let kind = match (from_module, payload["method"].as_str()) {
                    (true, Some("session.setup" | "compaction.setup")) => Some("setup_call"),
                    (true, Some("session.apply_view")) => Some("view_call"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    let delayed = kind == "view_call" && hold.swap(false, Ordering::Relaxed);
                    let seq = trace.push(kind, json!({"payload":payload,"held":delayed}));
                    calls.lock().unwrap().insert(key(from_module), (kind, seq));
                    if delayed {
                        held = Some((frame, seq));
                        release_at = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        continue;
                    }
                }
            }
        } else if matches!(header.ty, FrameType::Response | FrameType::Error) {
            if let Some((kind, seq)) = calls.lock().unwrap().remove(&key(!from_module)) {
                let payload = serde_json::from_slice::<Value>(&frame.body)
                    .unwrap_or_else(|_| json!("non-JSON wire reply"));
                let event = if kind == "setup_call" {
                    "setup_reply"
                } else {
                    "view_reply"
                };
                trace.push(
                    event,
                    json!({"call_seq":seq,"payload":payload,"frame":format!("{:?}",header.ty)}),
                );
            }
        }
        forward_frame(&mut to, &frame).await?;
    }
}

async fn forward_frame(to: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> io::Result<()> {
    timeout(WAIT, subc_transport::write_frame(to, frame))
        .await?
        .map_err(io::Error::other)
}

struct Rig {
    root: tempfile::TempDir,
    daemon: Option<std::process::Child>,
    trace: Arc<Trace>,
    case: Case,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(daemon) = &mut self.daemon {
            use nix::sys::signal::{kill, Signal};
            use nix::unistd::Pid;
            let _ = kill(Pid::from_raw(daemon.id() as i32), Signal::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(3);
            while daemon.try_wait().is_ok_and(|status| status.is_none())
                && Instant::now() < deadline
            {
                std::thread::sleep(POLL);
            }
            if daemon.try_wait().is_ok_and(|status| status.is_none()) {
                let _ = daemon.kill();
            }
        }
        let report = json!({"case":self.case.name(),"events":*self.trace.events.lock().unwrap()});
        if let Some(folder) = std::env::var_os("MC_JOINT_EVIDENCE_DIR") {
            write_json(
                &PathBuf::from(folder).join(format!("{}.json", self.case.name())),
                &report,
            );
        }
        if std::thread::panicking() {
            eprintln!("{report:#}");
            print_logs(self.root.path());
        }
    }
}

fn print_logs(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            print_logs(&path);
        } else if path.extension().is_some_and(|ext| ext == "log") {
            if let Ok(text) = fs::read_to_string(&path) {
                let lines: Vec<_> = text.lines().collect();
                eprintln!(
                    "--- {}\n{}",
                    path.display(),
                    lines[lines.len().saturating_sub(100)..].join("\n")
                );
            }
        }
    }
}

impl Rig {
    async fn start(&mut self, programs: Programs) -> SubcConsumer {
        let root = self.root.path();
        for dir in [
            "runtime",
            "config/cortexkit",
            "home",
            "data",
            "tmp",
            "project",
            "state",
            "cache",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let model = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_url = format!("http://{}", model.local_addr().unwrap());
        tokio::spawn(model_server(model, self.trace.clone()));
        configure_model(root, &model_url);
        let mc_store = root.join("data/cortexkit/magic-context/mc.db");
        seed_memory(&mc_store, self.case);

        let connection = root.join("runtime/subc-connection.json");
        let observed_connection = root.join("runtime/observed-connection.json");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let observed_port = listener.local_addr().unwrap().port();
        let runner = if self.case == Case::Control {
            programs.public
        } else {
            programs.private
        };
        let helper = std::env::current_exe().unwrap();
        write_json(
            &root.join("config/cortexkit/subc.jsonc"),
            &json!({"version":1,
            "scope_authority_owners":[OWNER],
            "storage":{"backend":"sqlite","data_home":root.join("data")},
            "modules":{
                (RUNNER):{"program":helper, "enabled":true,"reserved":true,
                    "args":HELPER,"env":{
                    (RUNNER_BINARY):runner, (OBSERVED_CONNECTION):observed_connection,
                    "BROCA_STATE_ROOT":root.join("broca"), "BROCA_CONFIG_PATH":root.join("broca.jsonc"),
                    "BROCA_AUTH_METHODS_PATH":root.join("auth-methods.json"),
                    "CK_LOG":"info,broca.lifecycle=debug"
                }},
                (MC):{"program":programs.mc, "enabled":true,"reserved":true,
                    "args":["--subc",observed_connection],"env":{
                        "MAGIC_CONTEXT_DB":mc_store,
                        "MAGIC_CONTEXT_STORAGE_DIR":root.join("data/cortexkit/magic-context")
                    }},
                (OWNER):{"program":helper, "enabled":true,"reserved":true,
                    // The supervisor's appended arguments are not libtest options.
                    "args":HELPER,
                    "env":{(OWNER_CONNECTION):connection}}
            }}),
        );
        let stdout = fs::File::create(root.join("daemon.log")).unwrap();
        self.daemon = Some(
            std::process::Command::new(programs.daemon)
                .current_dir(root)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", root.join("home"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_STATE_HOME", root.join("state"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_RUNTIME_DIR", root.join("runtime"))
                .env("TMPDIR", root.join("tmp"))
                .env("SUBC_PORT", "0")
                .env("SUBC_CGROUP_PLACEMENT", "disabled")
                .env("CK_LOG", "info")
                .stdin(Stdio::null())
                .stderr(stdout.try_clone().unwrap())
                .stdout(stdout)
                .spawn()
                .unwrap(),
        );
        timeout(WAIT, async {
            while !connection.exists() {
                sleep(POLL).await;
            }
        })
        .await
        .expect("daemon did not publish its connection file");

        let mut info = subc_transport::read(&connection).unwrap();
        let endpoint = info.endpoints[0].clone();
        info.endpoints = vec![subc_transport::Endpoint {
            host: "127.0.0.1".into(),
            port: observed_port,
        }];
        subc_transport::write_atomic(&observed_connection, &info).unwrap();
        tokio::spawn(relay(
            listener,
            endpoint,
            self.trace.clone(),
            self.case == Case::Late,
        ));

        for (id, ops) in [
            (VAULT, ["credential.list_scoped", "credential.get_scoped"]),
            (PROJECTS, ["context.project", "context.session"]),
        ] {
            let (_, serving) = timeout(
                WAIT,
                subc_client_rs::serve_with_handle(&connection, manifest(id, &ops), Metadata),
            )
            .await
            .unwrap()
            .unwrap();
            tokio::spawn(serving);
        }
        let consumer = timeout(
            WAIT,
            SubcConsumer::connect(&connection, ConsumerOptions::default()),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(WAIT, async {
            loop {
                let catalog = consumer.catalog_list().await.unwrap();
                if connection.with_file_name("scope-ready").exists()
                    && [MC, RUNNER].iter().all(|id| {
                        catalog
                            .modules
                            .iter()
                            .any(|entry| entry.module_id == *id && entry.ready)
                    })
                {
                    break;
                }
                sleep(POLL).await;
            }
        })
        .await
        .expect("runner, compaction provider or fixture scope did not become ready");
        consumer
    }
}

async fn app_request(
    consumer: &SubcConsumer,
    method: &str,
    params: &Value,
) -> Result<Value, Value> {
    let bytes = timeout(
        WAIT + Duration::from_secs(1),
        consumer.call(
            management(OWNER),
            BindIdentity::new("joint-app", CHAT),
            wire::encode(APP, &json!({"method":method,"params":params})),
            options(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let envelope: Value = serde_json::from_slice(&bytes).unwrap();
    let result = &envelope["result"]["broca"]["result"];
    if result.is_object() {
        Ok(result.clone())
    } else {
        Err(envelope)
    }
}

async fn send_and_complete(app: &SubcConsumer, trace: &Trace, prompt: &str, send_id: &str) {
    let composition = json!({"providers":[{"provider":MC,"tools":[]}],"compaction":{"provider":MC},
        "step_transform_items":[]});
    let digest = cortexkit_role_tool_provider::catalog::composition_digest(&composition).unwrap();
    trace.push("app_send", json!({"send_id":send_id,"prompt":prompt}));
    let params = json!({
        "send_id":send_id, "prompt":prompt, "model":{"provider":"anthropic","model":MODEL},
        "context_limit":200000, "auth":{"method":"apikey","account":"joint"},
        "plan":{"tool_items":[],"system_text_items":[],"step_transform_items":[],
            "compaction_item":{"provider":MC,"preset":"head","params":{}},
            "composition":composition,"composition_digest":digest}
    });
    let sent = timeout(WAIT, async {
        loop {
            match app_request(app, "session.send", &params).await {
                Ok(sent) => break sent,
                Err(error)
                    if error["result"]["refusal"]["code"] == "transient"
                        && error["result"]["refusal"]["detail"]["cause"]
                            == "credentials_unavailable" =>
                {
                    // This refusal creates no run. Retry the same app send id
                    // only while Broca is fetching the initial vault listing.
                    sleep(POLL).await;
                }
                Err(error) => panic!("session.send: {error}"),
            }
        }
    })
    .await
    .expect("credential listing did not become available");
    trace.push("app_send_reply", sent.clone());
    let id = sent["run_id"]
        .as_str()
        .expect("send did not return a run id");
    timeout(WAIT, async {
        loop {
            let status = app_request(app, "run.status", &json!({"run_id":id}))
                .await
                .unwrap_or_else(|error| panic!("run.status: {error}"));
            match status["state"].as_str() {
                Some("active" | "queued") => sleep(POLL).await,
                _ => {
                    trace.push("run_terminal", status.clone());
                    assert_eq!(status["state"], "completed", "{status}");
                    break;
                }
            }
        }
    })
    .await
    .expect("run did not complete");
}

fn seq(event: &Value) -> u64 {
    event["seq"].as_u64().unwrap()
}

fn elapsed_ms(from: &Value, to: &Value) -> f64 {
    to["ms"].as_f64().unwrap() - from["ms"].as_f64().unwrap()
}

fn answer(event: &Value) -> &Value {
    let payload = &event["data"]["payload"];
    payload.get("result").unwrap_or(payload)
}

fn has_memory(request: &Value) -> bool {
    request["data"]["body"]["messages"]
        .to_string()
        .contains(MEMORY)
}

async fn exercise(case: Case) {
    let programs = Programs::read();
    let trace = Trace::new();
    let mut rig = Rig {
        root: tempfile::Builder::new()
            .prefix("joint-view-")
            .tempdir()
            .unwrap(),
        daemon: None,
        trace: trace.clone(),
        case,
    };
    let app = rig.start(programs).await;
    send_and_complete(&app, &trace, FIRST, "joint-turn-one").await;
    let follow_up = matches!(case, Case::Control | Case::Late);
    if follow_up {
        // The next turn is intentionally sent only once, after the deferred
        // view has been answered. A model retry cannot contain its new prompt.
        trace.wait("view_reply", 1).await;
        send_and_complete(&app, &trace, NEXT, "joint-turn-two").await;
    }
    let setup = trace.wait("setup_call", 1).await;
    let ready = trace.wait("setup_reply", 1).await;
    let requests = trace.events("model_request");
    let setup = &setup[0];
    let ready = &ready[0];
    let params = &setup["data"]["payload"]["params"];
    assert_eq!(params["preset"], "head");
    if case == Case::Control {
        assert!(params.get("view_in_setup").is_none());
    } else {
        assert_eq!(params["view_in_setup"], true);
    }
    assert_eq!(ready["data"]["call_seq"], seq(setup));
    assert_eq!(answer(ready)["answer"], "ready");
    assert_eq!(
        requests.len(),
        if follow_up { 2 } else { 1 },
        "one model request per turn"
    );
    let first = &requests[0];
    assert!(seq(ready) < seq(first));
    assert!(first["data"]["body"]["messages"]
        .to_string()
        .contains(FIRST));
    assert_eq!(
        has_memory(first),
        case == Case::First,
        "first model request"
    );
    if case == Case::Empty {
        let ms = elapsed_ms(setup, first);
        assert!(
            ms < SETUP_BUDGET.as_millis() as f64,
            "empty Setup to model took {ms:.1} ms"
        );
    } else {
        let views = trace.wait("view_reply", 1).await;
        let view = &views[0];
        assert_eq!(answer(view)["answer"], "accepted");
        let offered = trace.events("view_call");
        assert_eq!(view["data"]["call_seq"], seq(&offered[0]));
        assert!(offered[0]["data"]["payload"].to_string().contains(MEMORY));
        if case == Case::First {
            assert!(
                seq(view) < seq(ready),
                "first view was not accepted before Setup ready"
            );
        } else {
            let next = &requests[1];
            let next_messages = next["data"]["body"]["messages"].to_string();
            assert!(seq(ready) < seq(view) && seq(view) < seq(next));
            assert!(next_messages.contains(NEXT) && next_messages.contains(FIRST));
            assert!(!first["data"]["body"]["messages"].to_string().contains(NEXT));
            assert!(
                has_memory(next),
                "the next distinct turn did not contain the memory"
            );
            if case == Case::Late {
                let release = trace.wait("view_released", 1).await;
                assert_eq!(release[0]["data"]["reason"], "first_model_request");
                assert!(seq(first) < seq(&release[0]) && seq(&release[0]) < seq(view));
                assert!(elapsed_ms(setup, ready) >= SETUP_BUDGET.as_millis() as f64);
            }
        }
    }
}
