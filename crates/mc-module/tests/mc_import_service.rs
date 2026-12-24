use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

use cortexkit_role_compaction::wire::Refusal;
use mc_module::context_db::open_connection;
use mc_module::{
    child_scopes::ChildScopes,
    context_db::ContextDb,
    import::{service::*, wire::*, SERVICE_ID},
    module::Module,
    pass::Settings,
    transport::{manifest_for, Handler, SubcRunnerClient},
    MODULE_ID,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use subc_client_rs::{
    test_support::ModuleHarness, BindDecision, ModuleHandler, RouteBindRequest, RouteHandle,
};
use subc_protocol::{
    scope::{ScopeKind, ScopeStamp},
    BindIdentity, Principal, RouteTarget,
};
use tokio::sync::Semaphore;

const SCAN: &[u8] = include_bytes!("../testdata/mc-import-v1/scan.request.json");
const PROJECTS: &[u8] = include_bytes!("../testdata/mc-import-projects-v2/projects.request.json");
const CHECK: &[u8] = include_bytes!("../testdata/mc-import-v1/check.request.json");
const PROJECT: &[u8] = include_bytes!("../testdata/mc-import-v1/project.request.json");
const RUN: &[u8] = include_bytes!("../testdata/mc-import-v1/run.request.json");

#[test]
fn manifest_declares_import_as_a_non_agent_bulk_service() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for(MODULE_ID, agent_data)).unwrap();
        let service: Vec<_> = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|role| role["service_id"] == "mc-import/v1")
            .collect();
        assert_eq!(
            service,
            [&json!({
                "role": "internal_service",
                "service_id": "mc-import/v1",
                "agent_facing": false,
                "transport": "bulk",
                "operations": ["import.scan", "import.projects", "import.check", "import.project", "import.run"]
            })]
        );
    }
}

fn transport_handler(db: Option<ContextDb>) -> Handler {
    Handler::new(Module::new(
        SubcRunnerClient::new(
            "unused-import-connection".into(),
            Arc::new(ChildScopes::new(MODULE_ID)),
        ),
        Settings::default(),
        db,
        None,
    ))
}

fn reserved(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

fn bind(principal: Option<Principal>, harness: &str) -> RouteBindRequest {
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(5, 1),
        RouteTarget::InternalService {
            module_id: MODULE_ID.into(),
            service_id: SERVICE_ID.into(),
        },
        BindIdentity::new(harness, "import"),
    );
    request.principal = principal;
    request
}

fn desktop() -> RouteBindRequest {
    bind(Some(Principal::Direct), "desktop").with_peer(
        serde_json::from_str(include_str!(
            "../testdata/operator-app-v1/module_control_request_route_bind_with_operator_app.json"
        ))
        .unwrap(),
    )
}

#[tokio::test]
async fn import_bind_admits_only_prefrontal_and_stamped_desktop_outside_flows() {
    let handler = transport_handler(None);
    for request in [bind(Some(reserved("prefrontal")), "prefrontal"), desktop()] {
        assert_eq!(
            format!("{:?}", handler.on_bind(&request).await),
            format!("{:?}", BindDecision::accept()),
        );
    }
    let mut another_app = desktop();
    another_app.peer.operator_app.as_mut().unwrap().app = "another-app".into();
    let mut wrong_module = bind(Some(reserved("prefrontal")), "prefrontal");
    wrong_module.target = RouteTarget::InternalService {
        module_id: "broca".into(),
        service_id: SERVICE_ID.into(),
    };
    let mut flow = ScopeStamp::new(reserved("basal"), "flow/test/1", 1, ScopeKind::Worker);
    flow.attributes.flow_id = Some("flow-test".into());
    let mut scoped_prefrontal = bind(Some(reserved("prefrontal")), "flow");
    scoped_prefrontal.scope = Some(flow.clone());
    let mut scoped_desktop = desktop();
    scoped_desktop.scope = Some(flow);
    for request in [
        bind(None, "desktop"),
        bind(Some(Principal::Unverified), "prefrontal"),
        bind(Some(Principal::Direct), "desktop"),
        bind(Some(reserved("callosum")), "fed-phone:paired"),
        bind(Some(reserved("callosum")), "fed-app:remote"),
        bind(Some(reserved("entorhinal")), "prefrontal"),
        another_app,
        wrong_module,
        scoped_prefrontal,
        scoped_desktop,
    ] {
        let refusal = handler.on_bind(&request).await;
        assert!(
            format!("{refusal:?}").contains("caller_forbidden"),
            "{refusal:?}"
        );
    }
}

#[tokio::test]
async fn import_bind_refuses_desktop_with_a_non_flow_scope() {
    let handler = transport_handler(None);
    let mut request = desktop();
    request.scope = Some(ScopeStamp::new(
        reserved("basal"),
        "import-test",
        1,
        ScopeKind::Worker,
    ));
    let refusal = handler.on_bind(&request).await;
    assert!(
        format!("{refusal:?}").contains("caller_forbidden"),
        "{refusal:?}"
    );
}

#[tokio::test]
async fn production_requests_fail_closed_without_an_open_module_store() {
    let mut harness = ModuleHarness::start(|_| transport_handler(None), []).await;
    let route = harness
        .bind_route(bind(Some(reserved("prefrontal")), "prefrontal"))
        .await;
    for body in [
        br#"{"method":"import.scan","params":{}}"#.as_slice(),
        PROJECTS,
        CHECK,
        PROJECT,
        RUN,
    ] {
        let corr = harness.send_request(route, body.to_vec()).await;
        let reply = harness.read_reply(route, corr).await;
        let body: Value = parse(&reply.body);
        assert_eq!(body["code"], "store_unavailable", "{body}");
        assert_eq!(
            body["message"],
            "Import storage is unavailable: mc.db is not open."
        );
        assert_eq!(body["detail"], json!({"cause": "unreadable"}));
    }
    harness.shutdown().await;
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> T {
    serde_json::from_slice(body)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(body)))
}

fn change(body: &[u8], field: &str, value: Value) -> Vec<u8> {
    let mut body: Value = parse(body);
    body["params"][field] = value;
    serde_json::to_vec(&body).unwrap()
}

fn data_version(observer: &Connection) -> i64 {
    observer
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .unwrap()
}

struct WorkGate {
    started: Semaphore,
    resume: Semaphore,
    refused: Semaphore,
}

struct Fixture {
    path: PathBuf,
    scans: AtomicU64,
    listed_projects: AtomicU64,
    checks: AtomicU64,
    projects: AtomicU64,
    runs: AtomicU64,
    gate: Option<WorkGate>,
}

impl Fixture {
    fn new(dir: &Path, blocked: bool) -> Arc<Self> {
        let path = dir.join("mc.db");
        drop(ContextDb::create(&path).unwrap());
        Arc::new(Self {
            path,
            scans: AtomicU64::default(),
            listed_projects: AtomicU64::default(),
            checks: AtomicU64::default(),
            projects: AtomicU64::default(),
            runs: AtomicU64::default(),
            gate: blocked.then(|| WorkGate {
                started: Semaphore::new(0),
                resume: Semaphore::new(0),
                refused: Semaphore::new(0),
            }),
        })
    }

    async fn pause(&self) {
        if let Some(gate) = &self.gate {
            gate.started.add_permits(1);
            gate.resume.acquire().await.unwrap().forget();
        }
    }

    fn signal_refusal(&self) {
        if let Some(gate) = &self.gate {
            gate.refused.add_permits(1);
        }
    }

    fn db(&self) -> Connection {
        open_connection(&self.path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap()
    }

    fn reply_count(&self) -> i64 {
        self.db()
            .query_row("SELECT count(*) FROM mc_import_replies", [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

#[async_trait::async_trait]
impl Backend for Fixture {
    async fn scan(&self, _: ScanParams) -> Result<ScanReply, Refusal> {
        let mut reply =
            parse::<Reply<ScanReply>>(include_bytes!("../testdata/mc-import-v1/scan.reply.json"))
                .result;
        reply.opencode1_chats = Some(1 + self.scans.fetch_add(1, SeqCst));
        Ok(reply)
    }

    async fn projects(&self) -> Result<ProjectsReply, Refusal> {
        let mut reply = parse::<Reply<ProjectsReply>>(include_bytes!(
            "../testdata/mc-import-projects-v2/projects.reply.json"
        ))
        .result;
        reply.without_folder.memories = 1 + self.listed_projects.fetch_add(1, SeqCst);
        Ok(reply)
    }

    async fn check(&self, _: CheckParams) -> Result<CheckReply, Refusal> {
        Ok(CheckReply {
            ok: true,
            floor: 1 + self.checks.fetch_add(1, SeqCst),
            summaries: 0,
        })
    }

    async fn load_reply(
        &self,
        _: &WriteRequest,
        key: &ReplyKey,
    ) -> Result<Option<StoredReply>, Refusal> {
        Ok(self
            .db()
            .query_row(
                "SELECT request_digest, reply FROM mc_import_replies
             WHERE op=?1 AND import_id=?2 AND key_scope=?3 AND key_session=?4",
                params![key.op, key.import_id, key.scope, key.session],
                |row| {
                    Ok(StoredReply {
                        digest: row.get(0)?,
                        bytes: row.get(1)?,
                    })
                },
            )
            .optional()
            .unwrap())
    }

    async fn project(&self, params: &ProjectParams) -> Result<ProjectDone, Refusal> {
        self.projects.fetch_add(1, SeqCst);
        self.pause().await;
        if params.folders.iter().any(|folder| folder == "/missing") {
            self.signal_refusal();
            return Err(Refusal::new(
                "folder_key_unavailable",
                "Folder missing.",
                Some(json!({"folder": "/missing", "reason": "missing"})),
            ));
        }
        let reply: Reply<ProjectReply> = parse(include_bytes!(
            "../testdata/mc-import-v1/project.done.reply.json"
        ));
        let WorkReply::Done { done } = reply.result else {
            panic!("expected a finished project")
        };
        Ok(done)
    }

    async fn run(&self, params: &RunParams, digest: &str) -> Result<Vec<u8>, Refusal> {
        self.runs.fetch_add(1, SeqCst);
        self.pause().await;
        if params.floor == 0 {
            self.signal_refusal();
            return Err(Refusal::new(
                "numbers_mismatch",
                "The floor rose.",
                Some(json!({"floor": 33})),
            ));
        }
        let bytes = include_bytes!("../testdata/mc-import-v1/run.done.reply.json").to_vec();
        self.db().execute(
            "INSERT INTO mc_import_replies (op, import_id, key_scope, key_session, destination_session, request_digest, reply)
             VALUES ('import.run', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![params.import_id, params.source.harness, params.source.session, params.destination.session, digest, bytes],
        ).unwrap();
        Ok(bytes)
    }

    async fn store_project_reply(
        &self,
        key: &ReplyKey,
        reply: &StoredReply,
    ) -> Result<(), Refusal> {
        self.db().execute(
            "INSERT INTO mc_import_replies (op, import_id, key_scope, key_session, destination_session, request_digest, reply)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)",
            params![key.op, key.import_id, key.scope, key.session, reply.digest, reply.bytes],
        ).unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn strict_decode_refuses_before_calling_any_backend_operation() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());
    let mut invalid: Vec<_> = [SCAN, PROJECTS, CHECK, PROJECT, RUN]
        .into_iter()
        .map(|body| change(body, "surprise", json!(true)))
        .collect();
    invalid.extend([
        change(SCAN, "limit", json!(0)),
        change(SCAN, "limit", json!(501)),
        change(SCAN, "cursor", json!("mci1.broken")),
        br#"{"method":"import.scan","params":{"limit":1,"limit":2}}"#.to_vec(),
        br#"{"method":"import.scan","params":{},"extra":true}"#.to_vec(),
        change(PROJECTS, "limit", json!(5)),
        br#"{"method":"import.projects"}"#.to_vec(),
        br#"{"method":"import.projects","params":{},"extra":true}"#.to_vec(),
        br#"{"method":"import.projects","params":{},"params":{}}"#.to_vec(),
        br#"{"method":"import.projects","method":"import.projects","params":{}}"#.to_vec(),
    ]);
    for body in invalid {
        let refusal = service.handle(Caller::Prefrontal, &body).await.unwrap_err();
        assert_eq!(
            refusal.code,
            "invalid_params",
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(refusal.detail.unwrap()["field"], "params");
    }
    for calls in [
        &fixture.scans,
        &fixture.listed_projects,
        &fixture.checks,
        &fixture.projects,
        &fixture.runs,
    ] {
        assert_eq!(calls.load(SeqCst), 0);
    }
    assert_eq!(fixture.reply_count(), 0);
}

#[tokio::test]
async fn scan_projects_and_check_are_fresh_and_never_stored() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());
    let observer = fixture.db();
    let version = data_version(&observer);
    for body in [CHECK, PROJECT, RUN] {
        let refusal = service.handle(Caller::Desktop, body).await.unwrap_err();
        assert_eq!(refusal.code, "not_permitted");
    }
    let scan = service.handle(Caller::Desktop, SCAN).await.unwrap();
    assert_eq!(parse::<Value>(&scan)["result"]["opencode1_chats"], 1);
    assert_eq!(fixture.reply_count(), 0, "scan was stored");
    for expected in [2, 3] {
        let scan = service.handle(Caller::Prefrontal, SCAN).await.unwrap();
        assert_eq!(parse::<Value>(&scan)["result"]["opencode1_chats"], expected);
    }
    for (caller, expected) in [(Caller::Desktop, 1), (Caller::Prefrontal, 2)] {
        let projects = service.handle(caller, PROJECTS).await.unwrap();
        let reply: Value = parse(&projects);
        assert_eq!(reply["result"]["without_folder"]["memories"], expected);
    }
    for expected in [1, 2] {
        let check = service.handle(Caller::Prefrontal, CHECK).await.unwrap();
        assert_eq!(parse::<Value>(&check)["result"]["floor"], expected);
    }
    assert_eq!(
        fixture.reply_count(),
        0,
        "scan, projects or check was stored"
    );
    assert_eq!(data_version(&observer), version);
}

#[tokio::test]
async fn project_and_run_replay_stored_bytes_by_key_and_digest_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());
    let observer = fixture.db();
    for (body, op, scope, session, destination, change_field, different) in [
        (
            PROJECT,
            "import.project",
            "pj-example",
            "",
            None,
            "folders",
            json!(["/another"]),
        ),
        (
            RUN,
            "import.run",
            "opencode2",
            "ses_legacy_example",
            Some("ses_installed_example"),
            "floor",
            json!(34),
        ),
    ] {
        let response = service.handle(Caller::Prefrontal, body).await.unwrap();
        let (stored_dest, digest, stored): (Option<String>, String, Vec<u8>) = observer
            .query_row(
                "SELECT destination_session, request_digest, reply FROM mc_import_replies
             WHERE op=?1 AND import_id='import-example' AND key_scope=?2 AND key_session=?3",
                params![op, scope, session],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored_dest.as_deref(), destination);
        assert_eq!(digest.len(), 64);
        assert!(digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(stored, response);

        // Make a value-equivalent but byte-different receipt to catch any
        // decode and re-encode on the replay path.
        let pretty = serde_json::to_vec_pretty(&parse::<Value>(&response)).unwrap();
        assert_ne!(pretty, response);
        observer
            .execute(
                "UPDATE mc_import_replies SET reply=?1 WHERE op=?2",
                params![pretty, op],
            )
            .unwrap();
        let version = data_version(&observer);

        let restarted = Service::new(fixture.clone());
        let same_params = serde_json::to_vec(&parse::<Value>(body)).unwrap();
        assert_ne!(same_params, body);
        assert_eq!(
            restarted
                .handle(Caller::Prefrontal, &same_params)
                .await
                .unwrap(),
            pretty
        );
        let changed = change(body, change_field, different);
        assert_eq!(
            restarted
                .handle(Caller::Prefrontal, &changed)
                .await
                .unwrap_err()
                .code,
            "request_conflict"
        );
        assert_eq!(
            data_version(&observer),
            version,
            "replay or conflict committed a write"
        );
    }
    assert_eq!(fixture.reply_count(), 2);
    assert_eq!(fixture.projects.load(SeqCst), 1);
    assert_eq!(fixture.runs.load(SeqCst), 1);
}

#[tokio::test]
async fn refused_writes_leave_neither_a_reply_nor_a_digest() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());
    for (bad, expected) in [
        (
            change(PROJECT, "folders", json!(["/missing"])),
            "folder_key_unavailable",
        ),
        (change(RUN, "floor", json!(0)), "numbers_mismatch"),
    ] {
        assert_eq!(
            service
                .handle(Caller::Prefrontal, &bad)
                .await
                .unwrap_err()
                .code,
            expected
        );
    }
    assert_eq!(fixture.reply_count(), 0);
    for body in [PROJECT, RUN] {
        assert!(service.handle(Caller::Prefrontal, body).await.is_ok());
    }
    assert_eq!(fixture.reply_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn run_refusal_between_polls_is_delivered_once_without_restarting_work() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), true);
    let gate = fixture.gate.as_ref().unwrap();
    let service = Service::new(fixture.clone());
    let body = change(RUN, "floor", json!(0));

    let first = service.handle(Caller::Prefrontal, &body).await.unwrap();
    assert_eq!(
        parse::<Value>(&first),
        json!({"result": {"state": "running", "retry_after_ms": 2000}})
    );
    assert_eq!(fixture.runs.load(SeqCst), 1);

    gate.resume.add_permits(1);
    // On the paused current-thread runtime, the worker settles in the same
    // poll that signals the refusal, before this test can resume.
    tokio::time::timeout(WAIT, gate.refused.acquire())
        .await
        .expect("the first worker refused between calls")
        .unwrap()
        .forget();

    let second = service.handle(Caller::Prefrontal, &body).await;
    assert_eq!(
        fixture.runs.load(SeqCst),
        1,
        "the second call restarted work"
    );
    let refusal = second.unwrap_err();
    assert_eq!(refusal.code, "numbers_mismatch");
    assert_eq!(refusal.message, "The floor rose.");
    assert_eq!(refusal.detail, Some(json!({"floor": 33})));

    gate.resume.add_permits(1);
    let third = service.handle(Caller::Prefrontal, &body).await.unwrap_err();
    assert_eq!(third.code, "numbers_mismatch");
    assert_eq!(
        fixture.runs.load(SeqCst),
        2,
        "the third call started fresh work"
    );
}

#[tokio::test(start_paused = true)]
async fn project_refusal_conflicts_until_its_kept_outcome_expires() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), true);
    let gate = fixture.gate.as_ref().unwrap();
    let service = Service::new(fixture.clone());
    let bad = change(PROJECT, "folders", json!(["/missing"]));

    let first = service.handle(Caller::Prefrontal, &bad).await.unwrap();
    assert_eq!(parse::<Value>(&first)["result"]["state"], "running");
    gate.resume.add_permits(1);
    tokio::time::timeout(WAIT, gate.refused.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();

    tokio::time::advance(Duration::from_secs(599)).await;
    let conflict = service
        .handle(Caller::Prefrontal, PROJECT)
        .await
        .unwrap_err();
    assert_eq!(conflict.code, "request_conflict");
    assert_eq!(fixture.projects.load(SeqCst), 1);

    tokio::time::advance(Duration::from_secs(1)).await;
    gate.resume.add_permits(1);
    let retry = service.handle(Caller::Prefrontal, PROJECT).await.unwrap();
    assert!(parse::<Value>(&retry)["result"].get("done").is_some());
    assert_eq!(fixture.projects.load(SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn two_operations_run_past_wait_and_repeats_attach_without_taking_a_slot() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), true);
    let gate = fixture.gate.as_ref().unwrap();
    let service = Arc::new(Service::new(fixture.clone()));
    let request = |body: &'static [u8]| {
        let service = Arc::clone(&service);
        tokio::spawn(async move { service.handle(Caller::Prefrontal, body).await.unwrap() })
    };
    let project = request(PROJECT);
    let run = request(RUN);
    tokio::time::timeout(WAIT, gate.started.acquire_many(2))
        .await
        .expect("both operations reached the backend")
        .unwrap()
        .forget();

    let third = change(PROJECT, "import_id", json!("third"));
    let busy = service
        .handle(Caller::Prefrontal, &third)
        .await
        .unwrap_err();
    assert_eq!(busy.code, "busy");
    assert_eq!(busy.detail.unwrap(), json!({"retry_after_ms": 2000}));
    let conflict = change(RUN, "floor", json!(34));
    assert_eq!(
        service
            .handle(Caller::Prefrontal, &conflict)
            .await
            .unwrap_err()
            .code,
        "request_conflict"
    );
    assert_eq!(
        fixture.reply_count(),
        0,
        "running, busy or conflict was stored"
    );

    assert_eq!(WAIT, Duration::from_secs(5));
    tokio::time::advance(WAIT - Duration::from_millis(1)).await;
    assert!(!project.is_finished() && !run.is_finished());
    tokio::time::advance(Duration::from_millis(1)).await;
    for pending in [project, run] {
        assert_eq!(
            parse::<Value>(&pending.await.unwrap()),
            json!({"result": {"state": "running", "retry_after_ms": 2000}})
        );
    }

    let project_poll = request(PROJECT);
    let run_poll = request(RUN);
    tokio::task::yield_now().await;
    gate.resume.add_permits(2);
    for (poll, body) in [(project_poll, PROJECT), (run_poll, RUN)] {
        let bytes = poll.await.unwrap();
        assert!(parse::<Value>(&bytes)["result"].get("done").is_some());
        assert_eq!(
            service.handle(Caller::Prefrontal, body).await.unwrap(),
            bytes
        );
    }
    assert_eq!(fixture.projects.load(SeqCst), 1);
    assert_eq!(fixture.runs.load(SeqCst), 1);
    assert_eq!(fixture.reply_count(), 2);
}

#[tokio::test]
async fn old_projects_bounds_are_checked_at_decode_before_backend_work() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());

    let valid = vec![
        PROJECT.to_vec(),
        change(PROJECT, "old_projects", json!([])),
        change(
            PROJECT,
            "old_projects",
            json!((0..200)
                .map(|n| format!("dir:{n:012x}"))
                .collect::<Vec<_>>()),
        ),
        change(PROJECT, "old_projects", json!(["a".repeat(512)])),
        change(PROJECT, "old_projects", json!(["é".repeat(256)])),
    ];
    let valid_count = valid.len() as u64;
    for (n, body) in valid.into_iter().enumerate() {
        let body = change(&body, "import_id", json!(format!("valid-{n}")));
        let reply = service
            .handle(Caller::Prefrontal, &body)
            .await
            .unwrap_or_else(|error| panic!("valid case {n} refused: {error:?}"));
        assert!(parse::<Value>(&reply)["result"].get("done").is_some());
    }
    let ran_for_valid = fixture.projects.load(SeqCst);
    assert_eq!(ran_for_valid, valid_count);
    let replies_after_valid = fixture.reply_count();

    let mut invalid = vec![
        change(
            PROJECT,
            "old_projects",
            json!((0..201)
                .map(|n| format!("dir:{n:012x}"))
                .collect::<Vec<_>>()),
        ),
        change(PROJECT, "old_projects", json!([""])),
        change(PROJECT, "old_projects", json!(["ok", ""])),
        change(PROJECT, "old_projects", json!(["a".repeat(513)])),
        change(PROJECT, "old_projects", json!(["é".repeat(257)])),
        change(PROJECT, "old_projects", json!([123])),
        change(PROJECT, "old_projects", Value::Null),
        change(PROJECT, "old_projects", json!({"id": "dir:1"})),
    ];
    let mut no_folders: Value = parse(PROJECT);
    no_folders["params"]
        .as_object_mut()
        .unwrap()
        .remove("folders");
    no_folders["params"]["old_projects"] = json!(["dir:1"]);
    invalid.push(serde_json::to_vec(&no_folders).unwrap());

    for body in invalid {
        let refusal = service
            .handle(Caller::Prefrontal, &body)
            .await
            .expect_err("invalid old_projects accepted");
        assert_eq!(
            refusal.code,
            "invalid_params",
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(refusal.detail.unwrap()["field"], "params");
    }
    assert_eq!(fixture.projects.load(SeqCst), ran_for_valid);
    assert_eq!(fixture.reply_count(), replies_after_valid);
}

#[tokio::test]
async fn project_replays_with_old_projects_and_conflicts_when_they_differ() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());

    // `old_projects: []` serializes away, so it repeats a request from before
    // without running work or conflicting.
    let first = service.handle(Caller::Prefrontal, PROJECT).await.unwrap();
    assert_eq!(
        service
            .handle(
                Caller::Prefrontal,
                &change(PROJECT, "old_projects", json!([])),
            )
            .await
            .unwrap(),
        first
    );
    assert_eq!(fixture.projects.load(SeqCst), 1);

    for different in [
        change(PROJECT, "old_projects", json!(["dir:1"])),
        change(PROJECT, "folders", json!([])),
    ] {
        let error = service
            .handle(Caller::Prefrontal, &different)
            .await
            .unwrap_err();
        assert_eq!(error.code, "request_conflict");
    }
    assert_eq!(fixture.projects.load(SeqCst), 1);

    // With ids and empty folders the service still stores and replays.
    let with_ids = change(PROJECT, "import_id", json!("import-with-ids"));
    let with_ids = change(&with_ids, "folders", json!([]));
    let with_ids = change(&with_ids, "old_projects", json!(["dir:a", "dir:b"]));
    let reply = service.handle(Caller::Prefrontal, &with_ids).await.unwrap();
    assert_eq!(fixture.projects.load(SeqCst), 2);
    assert_eq!(
        service.handle(Caller::Prefrontal, &with_ids).await.unwrap(),
        reply
    );
    let swapped = change(&with_ids, "old_projects", json!(["dir:b", "dir:a"]));
    assert_eq!(
        service
            .handle(Caller::Prefrontal, &swapped)
            .await
            .unwrap_err()
            .code,
        "request_conflict"
    );
    assert_eq!(fixture.projects.load(SeqCst), 2);
}

#[tokio::test]
async fn a_project_request_with_empty_folders_and_no_ids_is_still_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::new(dir.path(), false);
    let service = Service::new(fixture.clone());
    let body = change(PROJECT, "folders", json!([]));
    let reply = service.handle(Caller::Prefrontal, &body).await.unwrap();
    assert!(parse::<Value>(&reply)["result"].get("done").is_some());
    assert_eq!(fixture.reply_count(), 1);
    // Repeating the same body replays; adding an id later conflicts.
    assert_eq!(
        service.handle(Caller::Prefrontal, &body).await.unwrap(),
        reply
    );
    let added = change(&body, "old_projects", json!(["dir:a"]));
    assert_eq!(
        service
            .handle(Caller::Prefrontal, &added)
            .await
            .unwrap_err()
            .code,
        "request_conflict"
    );
}
