use super::*;
use crate::client::{Child, ClientError, EntorhinalRefusal, RunnerClient};
use crate::context_db::ContextDb;
use crate::module::Module;
use crate::route::{ChatScope, Project, Route, PERSONAL_OWNER};
use crate::routing::{RouteError, Router};
use cortexkit_role_compaction::{
    read::{Head, ReadPage, ReadRequest},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::{ModelRef, SetupRequest},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{
    atomic::{AtomicU8, AtomicUsize, Ordering},
    Arc,
};
use subc_protocol::{
    scope::{ScopeAttributes, ScopeKind, ScopeStamp},
    Principal,
};

const PROJECT: &str = "pj-lakeside";

pub(crate) fn owner() -> Principal {
    Principal::Reserved {
        module_id: PERSONAL_OWNER.into(),
    }
}

pub(crate) fn stamp(kind: ScopeKind, personal: Option<bool>) -> ScopeStamp {
    let mut attributes = ScopeAttributes::new();
    attributes.personal = personal;
    ScopeStamp::new(owner(), "fixture-epoch", 1, kind)
        .with_project_id(Some(PROJECT.into()))
        .with_attributes(attributes)
}

pub(crate) fn route(root: &Path, chat: &str, personal: bool, kind: ScopeKind) -> Route {
    let root = root.to_str().unwrap().to_owned();
    Route {
        session: SessionRef::new(PERSONAL_OWNER, "opencode2", chat),
        project: Some(Project {
            id: PROJECT.into(),
            root: root.clone(),
        }),
        workdir: Some(root),
        paying_agent: None,
        agent_id: None,
        chat_scope: Some(Arc::new(ChatScope::from_stamp(&stamp(
            kind,
            personal.then_some(true),
        )))),
    }
}

pub(crate) fn head_setup() -> SetupRequest {
    setup("head")
}

pub(crate) fn setup(preset: &str) -> SetupRequest {
    SetupRequest::new(
        preset.to_owned(),
        ModelRef::new("fixture", "model"),
        100_000,
        1_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        Vec::new(),
        0,
    )
}

#[derive(Default)]
pub(crate) struct Runner {
    views: Arc<Mutex<Vec<Value>>>,
    pub(crate) sends: Mutex<Vec<SendRequest>>,
    chat_scopes: Mutex<Vec<String>>,
    registry: AtomicU8,
    registry_calls: Arc<AtomicUsize>,
}

#[cfg(feature = "memory-replica")]
impl Runner {
    pub(crate) fn managing_projects() -> Self {
        Self {
            registry: AtomicU8::new(2),
            ..Self::default()
        }
    }
}

impl RunnerClient for Runner {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        Ok(ReadPage::new(Vec::new(), Head::new()))
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        Ok(AppliedViewAnswer::new())
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.views.lock().unwrap().push(json!(request.view));
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn send(&self, _: &SessionRef, request: SendRequest) -> Result<SendReply, ClientError> {
        self.sends.lock().unwrap().push(request);
        Err(ClientError::refused("fixture", "captured the send"))
    }

    async fn note_chat_scope(&self, session: &SessionRef, _: &ChatScope) {
        self.chat_scopes
            .lock()
            .unwrap()
            .push(session.session.clone());
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        panic!("a personal chat must not send to a child")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        panic!("a personal chat must not open a child result route")
    }

    async fn catalog_call(&self, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>> {
        let body: Value = serde_json::from_slice(&body).unwrap();
        if body["method"] != "project.unmanaged_root" {
            return None;
        }
        self.registry_calls.fetch_add(1, Ordering::Relaxed);
        let project_id = &body["params"]["project_id"];
        // A folder without a drive isn't absolute on Windows.
        let root = if cfg!(windows) {
            "C:\\lakeside"
        } else {
            "/lakeside"
        };
        let result = match self.registry.load(Ordering::Relaxed) {
            1 => json!({"project_id":project_id,"unmanaged":true,"root":root}),
            2 => json!({"project_id":project_id,"unmanaged":false}),
            3 => return std::future::pending().await,
            _ => return None,
        };
        Some(Ok(json!({"result":result}).to_string().into_bytes()))
    }
}

impl Router for Runner {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, RouteError> {
        panic!("a personal chat must not ask for a background model")
    }

    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        panic!("a personal chat must not report a background model's use")
    }
}

fn database(root: &Path) -> ContextDb {
    ContextDb::create_for_tests(&root.join("mc.db")).unwrap()
}

#[test]
fn personal_stamp_decodes_only_true_and_rejects_malformed_binds() {
    let stamp = stamp(ScopeKind::Head, None);
    for (wire, personal) in [
        (None, false),
        (Some(json!(false)), false),
        (Some(json!(true)), true),
    ] {
        let mut bytes = json!(stamp);
        if let Some(value) = wire {
            bytes["attributes"] = json!({"personal":value});
        }
        let decoded: ScopeStamp = serde_json::from_value(bytes).unwrap();
        let saved = ChatScope::from_stamp(&decoded);
        assert_eq!(saved.personal, personal);
        assert_eq!(
            json!(saved).get("personal"),
            personal.then_some(&Value::Bool(true))
        );
    }
    for bad in [Value::Null, json!("true"), json!(1), json!([]), json!({})] {
        let mut wire = json!(stamp);
        wire["attributes"] = json!({"personal":bad});
        assert!(serde_json::from_value::<ScopeStamp>(wire).is_err());
        let mut saved = json!(ChatScope::from_stamp(&stamp));
        saved["personal"] = bad;
        assert!(serde_json::from_value::<ChatScope>(saved).is_err());
    }
}

#[tokio::test]
async fn personal_chat_reports_project_threshold_and_reloads_it_on_the_next_notice() {
    use cortexkit_role_compaction::notice::{Conditions, NoticeAnswer, NoticeRequest};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join(".cortexkit")).unwrap();
    let project_path = root.join(".cortexkit/magic-context.jsonc");
    std::fs::write(&project_path, r#"{"execute_threshold_percentage":75}"#).unwrap();
    let loader = crate::config::Loader::with_user_path(root.join("user.jsonc"));
    #[cfg(feature = "managed-settings")]
    let loader = {
        use subc_client_rs::config::{
            ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView, Layer,
        };
        let loader = loader.managed_offline(root);
        let user = json!({"execute_threshold_percentage":{"default":85}});
        loader
            .config_apply(&ConfigView::new(
                1,
                user.clone(),
                [("/execute_threshold_percentage/default".into(), Layer::User)].into(),
                vec![],
                ConfigStatus::Active,
            ))
            .unwrap();
        let mut view = ConfigView::new(
            0,
            user,
            Default::default(),
            vec![ConfigLayerSnapshot::file(
                crate::MODULE_ID,
                ConfigLayer::Project,
                project_path.to_string_lossy(),
                Some(br#"{"execute_threshold_percentage":{"default":90}}"#.to_vec()),
            )],
            ConfigStatus::Unstamped,
        );
        view.project_id = Some(PROJECT.into());
        loader.config_apply(&view).unwrap();
        loader
    };
    let store = crate::store::Store::open(&root.join("sessions.db")).unwrap();
    let config = crate::config::Config::Files(loader);
    #[cfg(feature = "managed-settings")]
    assert_eq!(
        config
            .resolve_for_project(root.to_str(), Some(PROJECT), "fixture/model", 99_000)
            .execute_threshold_percentage,
        90.0,
        "the daemon view must disagree with the file"
    );
    let module = Module::new(Runner::default(), config, None, Some(store));
    let mut route = route(root, "project-threshold", true, ScopeKind::Head);
    let workdir = root.join("nested");
    std::fs::create_dir(&workdir).unwrap();
    route.workdir = Some(workdir.to_str().unwrap().into());
    let chat = route.session.clone();
    let setup = head_setup();
    let conditions = Conditions::new(
        setup.model.clone(),
        setup.context_window,
        setup.output_reserve,
        setup.rules.clone(),
    );
    module.setup(route, setup).unwrap();

    let assert_threshold = async |seq, expected| {
        // The first look is before any notice: Setup alone reads the file.
        if seq > 0 {
            assert_eq!(
                module.notice(&chat, NoticeRequest::new(seq, conditions.clone())),
                Ok(NoticeAnswer::Received)
            );
        }
        module.idle(&chat).await.unwrap();
        let meta = module
            .app_read()
            .read(
                "session_data.read",
                json!({"session":chat,"section":"meta"}),
            )
            .await
            .unwrap();
        let threshold = &meta["row"]["execute_threshold"];
        assert_eq!(threshold["percentage"].as_f64(), Some(expected), "{meta}");
        assert_eq!(threshold["source"], "project_percentage", "{meta}");
    };
    assert_threshold(0, 75.0).await;
    assert_threshold(1, 75.0).await;
    crate::config::test_support::rewrite_config(
        &project_path,
        r#"{"execute_threshold_percentage":{"default":80}}"#,
        1,
    );
    assert_threshold(2, 80.0).await;
}

#[tokio::test]
async fn only_personal_setup_resumes_the_disconnected_app() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    Background::default().test_pause(&db, "opencode2");
    let module = Module::new(
        Runner::default(),
        crate::pass::Settings::default(),
        Some(db),
        None,
    );
    let pause = module.personal_background();
    let managed = route(dir.path(), "managed", false, ScopeKind::Head);
    module.setup(managed, setup("head")).unwrap();
    assert_eq!(
        pause.way(true, "opencode2", Work::Summary),
        Way::Unavailable
    );
    let mut pi = route(dir.path(), "pi-chat", true, ScopeKind::Head);
    pi.session.harness = "pi".into();
    module.setup(pi, setup("head")).unwrap();
    assert!(pause.paused("opencode2"));
    let personal = route(dir.path(), "personal", true, ScopeKind::Head);
    module.setup(personal, setup("head")).unwrap();
    assert_eq!(pause.way(true, "opencode2", Work::Summary), Way::OwnApp);
}

#[tokio::test]
async fn personal_setup_mark_survives_restart_but_the_next_stamp_wins() {
    let dir = tempfile::tempdir().unwrap();
    let personal = route(dir.path(), "head", true, ScopeKind::Head);
    let path = dir.path().join("sessions.db");
    let store = crate::store::Store::open(&path).unwrap();
    let module = Module::new(
        Runner::default(),
        crate::pass::Settings::default(),
        None,
        Some(store),
    );
    module.setup(personal.clone(), setup("head")).unwrap();
    module.idle_foreground(&personal.session).await.unwrap();
    let saved = crate::store::Store::open(&path)
        .unwrap()
        .read_state(&personal.session)
        .unwrap()
        .unwrap();
    assert!(saved.chat_scope.as_ref().unwrap().personal);
    let request = setup("head");
    let features = crate::preset::features("head").unwrap();
    let mut restarted = crate::session::Session::new(&personal, &request, features, None);
    restarted.restore(saved);
    assert!(restarted.personal());
    let managed = route(dir.path(), "head", false, ScopeKind::Head);
    restarted
        .setup(
            &Runner::default(),
            &crate::pass::Settings::default(),
            &managed,
            &request,
            features,
        )
        .await;
    assert!(!restarted.personal());
    assert_eq!(
        json!(restarted.durable())["chat_scope"].get("personal"),
        None
    );
}

#[tokio::test]
async fn personal_setup_never_enters_child_scope_bookkeeping() {
    let dir = tempfile::tempdir().unwrap();
    let personal = route(dir.path(), "personal", true, ScopeKind::Head);
    let managed = route(dir.path(), "managed", false, ScopeKind::Head);
    let client = Runner::default();
    let features = crate::preset::features("head").unwrap();
    let setup = setup("head");
    let settings = crate::pass::Settings::default();
    for route in [personal, managed] {
        let mut session = crate::session::Session::new(&route, &setup, features, None);
        session
            .setup(&client, &settings, &route, &setup, features)
            .await;
        if route.personal() {
            assert!(session.summary_due(&settings).is_none());
            assert!(session.wrapup_retry_deadline().is_none());
            assert_eq!(
                session.wrapup_preview(&settings, 0).reason.as_deref(),
                Some("nothing_to_summarize")
            );
        }
    }
    assert_eq!(client.chat_scopes.lock().unwrap().as_slice(), ["managed"]);
}

#[test]
fn personal_background_work_never_uses_agents() {
    for (work, personal) in [
        (Work::Summary, Way::OwnApp),
        (Work::Nightly, Way::OwnApp),
        (Work::Stretch, Way::OwnApp),
        (Work::SummaryLab, Way::Unavailable),
        (Work::ManagedPayerFollow, Way::Unavailable),
    ] {
        assert_eq!(way(true, work), personal);
        assert_eq!(way(false, work), Way::Agents);
    }
}

fn notes_fixture(db: &ContextDb) {
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO notes(type,status,content,harness,session_id,project_path,created_at,updated_at) VALUES
        ('session','active','lakeside own note','opencode2','personal','pj-lakeside',1,1),
        ('session','active','lakeside agent-only note','opencode2','agent','pj-lakeside',1,1),
        ('smart','pending','lakeside shared reminder','',NULL,'pj-lakeside',1,1)"
    )).unwrap();
}

async fn personal_note_results(mark: Option<&str>) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    notes_fixture(&db);
    if let Some(mark) = mark {
        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO context_store_meta(key,value) VALUES (?1,?2)",
                rusqlite::params![format!("{}{PROJECT}", projects::PREFIX), mark],
            )
        })
        .unwrap();
    }
    let module = Module::new(
        Runner::default(),
        crate::pass::Settings {
            embedding: None,
            rerank: crate::config::rerank::Reranker::Off,
            ..Default::default()
        },
        Some(db),
        None,
    );
    let route = route(dir.path(), "personal", true, ScopeKind::Head);
    let notes = module
        .tool(&route, "ctx_note", json!({"action":"read"}))
        .await
        .unwrap();
    let search = module
        .tool(
            &route,
            "ctx_search",
            json!({"query":"lakeside", "sources":["note"]}),
        )
        .await
        .unwrap();
    (notes, search)
}

#[tokio::test]
async fn personal_project_notes_stay_hidden_without_a_definite_unmanaged_answer() {
    for mark in [None, Some("unchecked")] {
        let (notes, search) = personal_note_results(mark).await;
        for answer in [notes, search] {
            assert!(answer.contains("lakeside own note"), "{answer}");
            assert!(!answer.contains("lakeside shared reminder"), "{answer}");
            assert!(!answer.contains("lakeside agent-only note"), "{answer}");
        }
    }
}

#[tokio::test]
async fn personal_unmanaged_project_notes_are_visible_without_other_chats_notes() {
    let (notes, search) = personal_note_results(Some("unmanaged")).await;
    for answer in [notes, search] {
        assert!(answer.contains("lakeside own note"), "{answer}");
        assert!(answer.contains("lakeside shared reminder"), "{answer}");
        assert!(!answer.contains("lakeside agent-only note"), "{answer}");
    }
}

#[tokio::test]
async fn personal_first_request_in_a_shared_project_omits_agent_memory() {
    use cortexkit_role_compaction::{
        read::Role,
        view::{Edit, EditOp, InsertAt, InsertedMessage, View},
    };
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path());
    db.with_connection(|conn| {
        for (level, owner, text) in [
            ("project", PROJECT, "Shared project uses the lakeside build."),
            ("agent", "agent-founder", "Agent private lives in a glass submarine."),
        ] {
            conn.execute(
                "INSERT INTO memories(level,owner_id,category,origin_category,content,normalized_hash,
                     first_seen_at,created_at,updated_at,last_seen_at)
                 VALUES (?1,?2,'swe:architecture','ARCHITECTURE',?3,?4,1,1,1,1)",
                rusqlite::params![level, owner, text, crate::memory_writes::normalized_hash(text)],
            ).unwrap();
        }
    });
    let managed = route(dir.path(), "managed", false, ScopeKind::Head);
    let personal = route(dir.path(), "personal", true, ScopeKind::Head);
    let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let view = View::seal(
        2,
        vec![Edit::new(
            1,
            EditOp::Insert {
                at: InsertAt::Start,
                message: InsertedMessage::new(
                    "history",
                    Role::User,
                    vec!["Agent private lives in a glass submarine.".into()],
                ),
            },
        )],
    );
    // Both chats last held a managed view the runner had not confirmed.
    // The managed chat reoffers it, which proves it is otherwise replayable.
    for key in [&managed.session, &personal.session] {
        let pending = serde_json::from_value(json!({
            "view":view, "covered":[], "before":{
                "latest":null, "queued":[], "refused_once":[], "emergency_latched":false,
                "baseline":null, "fold_due":false, "caveman":{"depths":[],"english_word_rules":null},
                "cut":null, "pruned_turns":0
            }
        })).unwrap();
        store
            .save(
                key,
                &crate::store::Durable {
                    version: 2,
                    chat_scope: managed.chat_scope.as_deref().cloned(),
                    unconfirmed: vec![pending],
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let client = Runner::default();
    let views = client.views.clone();
    let module = Module::new(
        client,
        crate::pass::Settings::default(),
        Some(db),
        Some(store),
    );
    module.setup(managed.clone(), setup("head")).unwrap();
    module.idle_foreground(&managed.session).await.unwrap();
    let managed_view = json!(*views.lock().unwrap()).to_string();
    assert!(managed_view.contains("glass submarine"), "{managed_view}");
    views.lock().unwrap().clear();
    module.setup(personal.clone(), setup("head")).unwrap();
    module.idle_foreground(&personal.session).await.unwrap();
    let rendered = json!(*views.lock().unwrap()).to_string();
    assert!(rendered.contains("lakeside build"), "{rendered}");
    assert!(!rendered.contains("glass submarine"), "{rendered}");
}

#[tokio::test]
async fn personal_worker_gets_subagent_tools_and_paid_search_never_asks_budget() {
    use crate::embedding::circuit_tests::Endpoint;
    use crate::ports_joined_tests::spend::{configured_settings, received, record};
    use crate::spend::test_support::{tracker, Answer, EMBED, REFUSE_OVERALL};

    let endpoint = Endpoint::hanging().await;
    let reporter = crate::spend::Reporter::default();
    let mut questions = tracker(&reporter, [Answer::Reply(REFUSE_OVERALL)]);
    let mut reports = record(&reporter);
    let settings = configured_settings(&endpoint, &reporter, true).await;
    let dir = tempfile::tempdir().unwrap();
    let module = Module::new(
        Runner::default(),
        settings,
        Some(database(dir.path())),
        None,
    );
    let worker = route(dir.path(), "personal-worker", true, ScopeKind::Worker);
    module.setup(worker.clone(), setup("head")).unwrap();
    module.idle_foreground(&worker.session).await.unwrap();
    assert_eq!(
        module.chat_tool_selection_on_route(&worker),
        (crate::catalog::Preset::Worker, true)
    );
    let tools: Value = serde_json::from_slice(
        &module
            .catalog_for_route(
                &worker,
                None,
                Some(PROJECT),
                &json!({"preset":"head","params":{"compacting":true}}),
            )
            .await
            .unwrap(),
    )
    .unwrap();
    let rendered = tools.to_string();
    assert!(
        rendered.contains("ctx_reduce") && rendered.contains("ctx_keep"),
        "{rendered}"
    );
    assert!(!rendered.contains("ctx_memory"), "{rendered}");
    endpoint.respond(200, EMBED, false);
    let answer = module
        .tool(
            &worker,
            "ctx_search",
            json!({
                "query":"find the parser", "sources":["message", "note"],
            }),
        )
        .await
        .unwrap();
    assert!(!answer.contains("Spending"), "{answer}");
    assert!(
        questions.try_recv().is_err(),
        "personal search asked for a budget"
    );
    let report = received(&mut reports).await;
    assert!(report["params"]["account_ref"].as_str().is_some());
    assert!(report["params"].get("owner").is_none());
    assert!(report["params"].get("budget_request_id").is_none());
}

#[test]
fn personal_nightly_requires_opt_in_and_explicit_checkout_schedules() {
    use crate::config::{Config, Loader};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let config = |value: Value| {
        std::fs::write(&path, value.to_string()).unwrap();
        Config::Files(Loader::with_user_path(path.clone()))
    };
    let off = config(json!({}));
    assert!(off.personal_dreamer().is_none());
    assert!(off.dreamer().is_some());
    let on = config(
        json!({"dreamer":{"enabled":true,"tasks":{"maintain-docs":{"schedule":"0 2 * * *"}}}}),
    );
    let settings = on.personal_dreamer().unwrap();
    assert_eq!(settings.schedules["maintain-docs"], "0 2 * * *");
    for kind in ["keeper", "curate-workspace", "lift-workspace"] {
        assert_eq!(settings.schedules[kind], "");
    }
}

#[tokio::test(start_paused = true)]
async fn personal_first_catalog_omits_level_for_a_held_or_silent_project() {
    use std::time::Duration;
    for (answer, wants_level) in [(1, false), (2, true), (3, false)] {
        let root = tempfile::tempdir().unwrap();
        let runner = Runner {
            registry: AtomicU8::new(answer),
            ..Runner::default()
        };
        let calls = runner.registry_calls.clone();
        let db = database(root.path());
        let module = Module::new(runner, crate::pass::Settings::default(), Some(db), None);
        let personal = route(root.path(), "head", true, ScopeKind::Head);
        let args = json!({"preset":"head","params":{"compacting":true}});
        let before = tokio::time::Instant::now();
        let bytes = module
            .catalog_for_route(&personal, None, Some(PROJECT), &args)
            .await
            .unwrap();
        assert!(before.elapsed() <= Duration::from_secs(2));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let answer_json: Value = serde_json::from_slice(&bytes).unwrap();
        let memory = answer_json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "ctx_memory")
            .unwrap();
        assert_eq!(
            memory["input_schema"]["properties"].get("level").is_some(),
            wants_level
        );
        if !wants_level {
            let refusal = module
                .tool(
                    &personal,
                    "ctx_memory",
                    json!({"action":"write","level":"workspace"}),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(refusal, crate::module::ModuleError::Tool(message) if message == "This project keeps its memories to itself; leave `level` out.")
            );
        }
        if answer != 3 {
            assert_eq!(
                module
                    .catalog_for_route(&personal, None, Some(PROJECT), &args)
                    .await
                    .unwrap(),
                bytes
            );
        }
        let managed = route(root.path(), "managed", false, ScopeKind::Head);
        let unchanged = module
            .catalog_for_project(None, Some(PROJECT), &args)
            .unwrap();
        assert_eq!(
            module
                .catalog_for_route(&managed, None, Some(PROJECT), &args)
                .await
                .unwrap(),
            unchanged
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }
}

#[tokio::test]
async fn personal_unmanaged_memory_is_never_sent_until_the_registry_says_managed() {
    use crate::replica::hub::InMemoryHub;
    use crate::replica::test_support::{memory, Computer};

    let hub = InMemoryHub::new();
    let home = Computer::new(&hub, 1);
    let other = Computer::new(&hub, 2);
    home.sync().await;
    other.sync().await;
    home.db
        .with_connection(|conn| projects::hold(conn, PROJECT))
        .unwrap();
    memory(
        &home,
        PROJECT,
        "This memory stays in the lakeside notebook.",
    );
    memory(&home, "pj-fleet", "This managed memory travels normally.");
    assert_eq!(
        home.db
            .with_connection(|conn| crate::replica::sharing::backlog(conn))
            .unwrap()
            .0,
        1
    );

    let registry = Runner::default();
    let checks = projects::Checks::default();
    checks.refresh(&home.db, &registry, PROJECT).await;
    assert!(home
        .db
        .with_connection(|conn| projects::held(conn, PROJECT))
        .unwrap());
    home.sync().await;
    other.sync().await;
    assert_eq!(
        other.texts("SELECT owner_id FROM memories ORDER BY owner_id"),
        ["pj-fleet"]
    );

    registry.registry.store(1, Ordering::Relaxed);
    checks.refresh(&home.db, &registry, PROJECT).await;
    assert!(home
        .db
        .with_connection(|conn| projects::unmanaged(conn, PROJECT)));
    assert_eq!(
        home.db
            .with_connection(|conn| crate::replica::sharing::backlog(conn))
            .unwrap()
            .0,
        0
    );
    assert!(home
        .db
        .with_connection(|conn| projects::unmanaged(conn, PROJECT)));
    home.sync().await;
    other.sync().await;
    assert_eq!(
        other.texts("SELECT owner_id FROM memories ORDER BY owner_id"),
        ["pj-fleet"]
    );

    registry.registry.store(2, Ordering::Relaxed);
    let woke = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal = woke.clone();
    home.db
        .wake_on_sharing_registry_changes(move || signal.store(true, Ordering::SeqCst));
    projects::recheck_on_managed_setup(&home.db, PROJECT).unwrap();
    assert!(
        woke.load(Ordering::SeqCst),
        "managed setup must wake sharing before another registry refresh"
    );
    checks.refresh(&home.db, &registry, PROJECT).await;
    home.sync().await;
    other.sync().await;
    assert_eq!(
        other.texts("SELECT owner_id FROM memories ORDER BY owner_id"),
        ["pj-fleet", PROJECT]
    );
}
