use super::*;
use subc_client_rs::{CallMode, RouteHandle};
use subc_protocol::scope::{ParentState, ScopeAttributes, ScopeKind, ScopeParent, ScopeStamp};

const HEAD: u16 = 21;
const RUN: u16 = 22;
const AGENT: &str = "agent-one";
const PROJECT: &str = "project-one";
const HEAD_CHAT: &str = "session-one";
const HISTORY: &str = "The head chat discussed a foxglove migration.";
const NOTE: &str = "The head chat wants to review staging.";
const MEMORY: &str = "The head project's quokka build uses the release profile.";

#[derive(Clone, Debug)]
enum TestEntorhinalAnswer {
    Reply(Value),
    Delayed(std::time::Duration, Value),
    Refusal(&'static str),
    Pending,
}

#[derive(Debug, Default)]
pub(super) struct TestEntorhinal {
    answers: Mutex<HashMap<String, TestEntorhinalAnswer>>,
    exact_answers: Mutex<Vec<(String, Value, TestEntorhinalAnswer)>>,
    calls: Mutex<Vec<Value>>,
}

impl TestEntorhinal {
    pub(super) async fn call(
        &self,
        body: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        let request: Value = serde_json::from_slice(&body).expect("test Entorhinal request");
        let method = request["method"].as_str().expect("test method").to_owned();
        let params = request["params"].clone();
        self.calls.lock().unwrap().push(request);
        let exact = self
            .exact_answers
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(name, expected, _)| name == &method && expected == &params)
            .map(|(_, _, answer)| answer.clone());
        let answer = exact.or_else(|| self.answers.lock().unwrap().get(&method).cloned());
        match answer {
            Some(TestEntorhinalAnswer::Reply(reply)) => {
                Some(Ok(serde_json::to_vec(&reply).unwrap()))
            }
            Some(TestEntorhinalAnswer::Delayed(delay, reply)) => {
                tokio::time::sleep(delay).await;
                Some(Ok(serde_json::to_vec(&reply).unwrap()))
            }
            Some(TestEntorhinalAnswer::Refusal(code)) => {
                Some(Err(crate::client::EntorhinalRefusal {
                    code: code.into(),
                    message: "test Entorhinal refusal".into(),
                    detail: None,
                }))
            }
            Some(TestEntorhinalAnswer::Pending) => std::future::pending().await,
            None => None,
        }
    }

    pub(super) fn answer(&self, method: &str, reply: Value) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.into(), TestEntorhinalAnswer::Reply(reply));
    }

    pub(super) fn answer_for(&self, method: &str, params: Value, reply: Value) {
        self.exact_answers.lock().unwrap().push((
            method.into(),
            params,
            TestEntorhinalAnswer::Reply(reply),
        ));
    }

    pub(super) fn answer_after(&self, method: &str, delay: std::time::Duration, reply: Value) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.into(), TestEntorhinalAnswer::Delayed(delay, reply));
    }

    pub(super) fn refuse(&self, method: &str) {
        self.refuse_as(method, "unavailable");
    }

    pub(super) fn refuse_as(&self, method: &str, code: &'static str) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.into(), TestEntorhinalAnswer::Refusal(code));
    }

    pub(super) fn no_answer(&self, method: &str) {
        self.answers.lock().unwrap().remove(method);
    }

    pub(super) fn pending(&self, method: &str) {
        self.answers
            .lock()
            .unwrap()
            .insert(method.into(), TestEntorhinalAnswer::Pending);
    }

    pub(super) fn calls(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call["method"] == method)
            .cloned()
            .collect()
    }
}

fn sessions_reply(sessions: Value) -> Value {
    json!({"result": {
        "incarnation": "codemode-test",
        "next_cursor": null,
        "sessions": sessions,
    }})
}

fn residence_row(session: &str, runner: Option<&str>, liveness: &str, registered: i64) -> Value {
    json!({
        "runner": runner,
        "session": session,
        "harness": "harness-one",
        "ref_kind": "broca-session",
        "ref": format!("ref-{session}"),
        "project_root": "/fixture/head",
        "registered_at_ms": registered,
        "ended_at_ms": null,
        "liveness": liveness,
        "network": "unknown",
    })
}

fn project_reply(project_id: Option<&str>) -> Value {
    use cortexkit_agent_identity::{ContextProjectReply, ContextStamp, Success, Via};
    serde_json::to_value(Success::new(ContextProjectReply::new(
        project_id.map(str::to_owned),
        None,
        None,
        Via::new("root"),
        None,
        ContextStamp::new("codemode-test".into(), 1, 0),
    )))
    .unwrap()
}

fn reserved(module: &str) -> Principal {
    Principal::Reserved {
        module_id: module.into(),
    }
}

fn tool_bind(channel: u16, caller: &str, harness: &str, session: &str) -> RouteBindRequest {
    RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::ToolProvider {
            module_id: crate::MODULE_ID.into(),
        },
        BindIdentity::new(harness, session),
    )
    .with_principal(reserved(caller))
    .with_role_versions([(TOOL_ROLE.0.into(), TOOL_ROLE.1.into())].into())
}

fn head(channel: u16, epoch: u64, session: &str, agent: Option<&str>) -> RouteBindRequest {
    tool_bind(channel, "runner-one", "harness-one", session).with_scope(
        ScopeStamp::new(reserved("prefrontal"), "head", epoch, ScopeKind::Head)
            .with_project_id(Some(PROJECT.into()))
            .with_workdir(Some("/fixture/head".into()))
            .with_owner_authorized(true)
            .with_attributes(ScopeAttributes::new().with_agent_id(agent.map(str::to_owned))),
    )
}

fn run(epoch: u64, state: ParentState, agent: Option<&str>) -> RouteBindRequest {
    tool_bind(RUN, "basal", "harness-decoy", "session-decoy")
        .with_call_mode(CallMode::Codemode)
        .with_scope(
            ScopeStamp::new(reserved("prefrontal"), "program", 4, ScopeKind::Ephemeral)
                .with_parent(Some(ScopeParent::new(
                    reserved("prefrontal"),
                    "head",
                    epoch,
                )))
                .with_parent_state(Some(state))
                .with_attributes(
                    ScopeAttributes::new()
                        .with_agent_id(agent.map(str::to_owned))
                        .with_run_id(Some("run-one".into())),
                ),
        )
}

struct Fixture {
    _dir: tempfile::TempDir,
    handler: Handler,
    entorhinal: Arc<TestEntorhinal>,
}

impl Fixture {
    fn new() -> Self {
        Self::open(false)
    }

    fn open(with_chat: bool) -> Self {
        Self::open_as(with_chat, "head")
    }

    /// A fixture whose head chat, when `with_chat`, was saved with `preset`.
    fn open_as(with_chat: bool, preset: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db =
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let mut client = SubcRunnerClient::new(
            dir.path().join("no-daemon"),
            Arc::new(ChildScopes::new("codemode-test")),
        );
        let store = with_chat.then(|| {
            use cortexkit_role_compaction::part::{Part, PartBody};
            use cortexkit_role_compaction::read::{Head, Role};
            let key = SessionRef::new("runner-one", "harness-one", HEAD_CHAT);
            let mut part = Part::new("p1", PartBody::Text { text: HISTORY.into() });
            part.tag = Some(1);
            let entry = Entry::new(1, "m1", Role::User, 1, vec![part]);
            client.test_runner_entries = Some((key.clone(), ReadPage::new(vec![entry], Head::new())));
            let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
            store.save(&key, &crate::store::Durable {
                preset: Some(preset.into()),
                ..Default::default()
            }).unwrap();
            db.add_session_note(&crate::context_db::NoteScope {
                session: HEAD_CHAT.into(),
                harness: "harness-one".into(),
                project: Some(PROJECT.into()),
            }, NOTE, Some(1), 1).unwrap();
            db.with_connection(|conn| conn.execute(
                "INSERT INTO memories (id, level, owner_id, category, origin_category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (1, 'project', ?1, 'swe:architecture', 'ARCHITECTURE', ?2, 'memory-fixture', 1, 1, 1, 1)",
                [PROJECT, MEMORY],
            )).unwrap();
            store
        });
        let entorhinal = Arc::new(TestEntorhinal::default());
        client.test_entorhinal = Some(Arc::clone(&entorhinal));
        let handler = Handler::new(Module::new(
            client,
            crate::pass::Settings::default(),
            Some(db),
            store,
        ));
        Self {
            _dir: dir,
            handler,
            entorhinal,
        }
    }

    async fn bind(&self, request: &RouteBindRequest) {
        let decision = self.handler.on_bind(request).await;
        assert_eq!(
            format!("{decision:?}"),
            format!("{:?}", BindDecision::accept())
        );
        self.handler.on_bound(&request.handle).await;
    }

    async fn call(&self, channel: u16, tool: &str, arguments: Value) -> Result<Value, Refusal> {
        let body = serde_json::to_vec(&json!({"name": tool, "arguments": arguments})).unwrap();
        self.handler
            .dispatch(channel, &body)
            .await
            .map(|body| serde_json::from_slice(&body).unwrap())
    }

    fn store_changes(&self) -> u64 {
        self.handler
            .module
            .store_db()
            .unwrap()
            .with_connection(|conn| conn.total_changes())
    }

    async fn refusal(&self, name: &str, tool: &str, code: &str, detail: Value) {
        // A body field cannot stand in for the agent the daemon stamped.
        let arguments = json!({"query": "fixture", "agent_id": AGENT});
        let result = self.call(RUN, tool, arguments.clone()).await;
        let error = result.unwrap_err();
        assert_eq!(error.code, code, "{}", error.message);
        assert_eq!(error.detail, Some(detail));
        sample(
            name,
            json!({"name": tool, "arguments": arguments}),
            json!({
                "code": error.code, "message": error.message, "detail": error.detail,
            }),
        );
    }
}

#[tokio::test]
async fn program_route_without_role_versions_can_read() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    let mut program = run(1, ParentState::Linked, Some(AGENT));
    program.role_versions = None;
    program.consumer_capabilities = Some(
        ["tool-result/v1", "held-reply/v1", "held-update/v1"]
            .map(str::to_owned)
            .into(),
    );
    f.bind(&program).await;
    let reply = f
        .call(
            RUN,
            "ctx_search",
            json!({"query": "quokka build", "sources": ["memory"]}),
        )
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    assert!(reply["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(MEMORY));
}

#[tokio::test]
async fn non_delegating_program_reads_from_the_parent_chat_not_the_bind_identity() {
    let f = Fixture::open(true);
    // The run can bind first; the chat's current classic route is required
    // when the call arrives, not when Basal opens the program's route.
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    for (tool, arguments, text) in [
        ("ctx_expand", json!({"tag": 1}), HISTORY),
        (
            "ctx_search",
            json!({"query": "quokka build", "sources": ["memory"], "agent_id": "decoy"}),
            MEMORY,
        ),
        ("ctx_note", json!({"action": "read"}), NOTE),
        ("ctx_memory", json!({"action": "get", "ids": [1]}), MEMORY),
    ] {
        let reply = f.call(RUN, tool, arguments.clone()).await.unwrap();
        assert_ne!(reply["isError"], true, "{tool}: {reply}");
        assert!(
            reply["content"][0]["text"].as_str().unwrap().contains(text),
            "{tool}: {reply}"
        );
        sample(tool, json!({"name": tool, "arguments": arguments}), reply);
    }
}

async fn assert_head_discovery(declare_tool_role: bool) {
    use cortexkit_role_tool_provider::ops::{ROLE_DESCRIBE, TOOL_CATALOG};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("head");
    std::fs::create_dir_all(root.join(".cortexkit")).unwrap();
    std::fs::write(dir.path().join("user.jsonc"), "{}").unwrap();
    std::fs::write(
        root.join(".cortexkit/magic-context.jsonc"),
        r#"{"prompt_surface":{"default":"light"}}"#,
    )
    .unwrap();
    let entorhinal = Arc::new(TestEntorhinal::default());
    let mut client = SubcRunnerClient::new(
        dir.path().join("no-daemon"),
        Arc::new(ChildScopes::new("codemode-discovery")),
    );
    client.test_entorhinal = Some(Arc::clone(&entorhinal));
    let config = crate::config::Config::Files(crate::config::Loader::with_user_path(
        dir.path().join("user.jsonc"),
    ));
    let f = Fixture {
        _dir: dir,
        handler: Handler::new(Module::new(client, config, None, None)),
        entorhinal,
    };

    let mut chat = head(HEAD, 1, HEAD_CHAT, Some(AGENT));
    chat.scope.as_mut().unwrap().workdir = Some(root.to_string_lossy().into_owned());
    f.bind(&chat).await;
    let mut program = run(1, ParentState::Linked, Some(AGENT));
    if !declare_tool_role {
        program.role_versions = None;
    }
    f.bind(&program).await;

    let catalog = json!({"preset":"head","params":{"compacting":false}});
    for (name, arguments) in [(ROLE_DESCRIBE, json!({})), (TOOL_CATALOG, catalog.clone())] {
        let body = serde_json::to_vec(&ToolCallRequest::new(name, arguments)).unwrap();
        let classic = f.handler.dispatch(HEAD, &body).await.unwrap();
        if name == TOOL_CATALOG {
            let defaults = f.handler.module.catalog(None, &catalog).unwrap();
            assert_ne!(
                classic, defaults,
                "fixture must distinguish the head's catalog from the defaults"
            );
        }
        let program = f
            .handler
            .dispatch(RUN, &body)
            .await
            .unwrap_or_else(|error| panic!("{name}: {}", error.code));
        assert_eq!(
            program, classic,
            "{name} must return the classic head's bytes"
        );
    }
    f.handler.on_route_gone(&chat.handle).await;
    f.entorhinal
        .answer("agent.sessions", sessions_reply(json!([])));
    let error = f.call(RUN, TOOL_CATALOG, catalog).await.unwrap_err();
    assert_eq!(error.code, "codemode_chat_unavailable");
    assert_eq!(error.detail, Some(json!({"reason":"no_head_residence"})));
}

#[tokio::test]
async fn codemode_discovery_on_undeclared_route_serves_the_head_catalog() {
    assert_head_discovery(false).await;
}

#[tokio::test]
async fn codemode_discovery_on_tool_route_serves_the_head_catalog() {
    assert_head_discovery(true).await;
}

impl Fixture {
    async fn raw(&self, channel: u16, name: &str, arguments: Value) -> Vec<u8> {
        let body = serde_json::to_vec(&ToolCallRequest::new(name, arguments)).unwrap();
        self.handler
            .dispatch(channel, &body)
            .await
            .unwrap_or_else(|error| panic!("{name} on {channel}: {}", error.code))
    }
}

/// Each catalog tool's name with whether it is offered to code programs.
fn catalog_modes(bytes: &[u8]) -> Vec<(String, bool)> {
    let answer: Value = serde_json::from_slice(bytes).unwrap();
    answer["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            let codemode = tool["modes"]
                .as_array()
                .is_some_and(|modes| modes.contains(&json!("codemode")));
            (tool["name"].as_str().unwrap().to_owned(), codemode)
        })
        .collect()
}

#[tokio::test]
async fn codemode_catalog_without_params_answers_for_the_compacting_head_chat() {
    use cortexkit_role_tool_provider::ops::{ROLE_DESCRIBE, TOOL_CATALOG};

    // A saved row and no Setup in this process: the chat compacts, as a tool
    // call restoring it before its next Setup would find.
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;

    // Automations reads the run's own route with empty arguments for both ops.
    assert_eq!(
        f.raw(RUN, ROLE_DESCRIBE, json!({})).await,
        f.raw(HEAD, ROLE_DESCRIBE, json!({})).await
    );
    let compacting = f
        .raw(
            HEAD,
            TOOL_CATALOG,
            json!({"preset": "head", "params": {"compacting": true}}),
        )
        .await;
    let program = f.raw(RUN, TOOL_CATALOG, json!({})).await;
    assert_eq!(
        String::from_utf8_lossy(&program),
        String::from_utf8_lossy(&compacting),
        "an empty codemode catalog request must answer as the compacting head chat"
    );
    let modes = catalog_modes(&program);
    assert!(
        modes.contains(&("ctx_expand".to_owned(), true)),
        "{modes:?}"
    );
    assert!(
        modes
            .iter()
            .all(|(name, codemode)| name != "ctx_reduce" || !codemode),
        "ctx_reduce must never be offered to programs: {modes:?}"
    );
    // Its fallback form names the run's preset and still carries no params.
    assert_eq!(
        f.raw(RUN, TOOL_CATALOG, json!({"preset": "head"})).await,
        compacting
    );
    // Automations serialises the shared request type, which always writes
    // `params` (empty when it has none); that is still a request with no params.
    let shared_default = serde_json::to_value(
        cortexkit_role_tool_provider::catalog::CatalogRequest::new(Default::default()),
    )
    .unwrap();
    assert_eq!(
        f.raw(RUN, TOOL_CATALOG, shared_default).await,
        compacting,
        "the shared request type's default must answer as the compacting head chat"
    );
    assert_eq!(
        f.raw(RUN, TOOL_CATALOG, Value::Null).await,
        compacting,
        "no arguments at all must answer as the compacting head chat"
    );

    // Explicit params, or a preset other than the chat's, are answered as asked.
    // (An empty `params` object is the shared request type's default, covered above.)
    for arguments in [
        json!({"preset": "head", "params": {"compacting": false}}),
        json!({"params": {"compacting": false}}),
        json!({"preset": "worker"}),
    ] {
        let program = f.raw(RUN, TOOL_CATALOG, arguments.clone()).await;
        assert_eq!(
            program,
            f.raw(HEAD, TOOL_CATALOG, arguments.clone()).await,
            "{arguments}"
        );
        assert_ne!(program, compacting, "{arguments}");
    }

    // The tool the catalog offered works through the same route.
    let reply = f.call(RUN, "ctx_expand", json!({"tag": 1})).await.unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    assert!(
        reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(HISTORY),
        "{reply}"
    );
    let error = f
        .call(RUN, "ctx_reduce", json!({"drop": "1"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, "call_mode_unsupported");
    // A note write from a program runs as the chat's own direct call would.
    let reply = f
        .call(
            RUN,
            "ctx_note",
            json!({"action": "write", "content": "Program note."}),
        )
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
}

#[tokio::test]
async fn codemode_catalog_without_params_answers_for_a_tools_only_head_chat() {
    use cortexkit_role_tool_provider::ops::TOOL_CATALOG;

    // No Setup and no saved row: the chat only uses Magic Context's tools.
    let f = Fixture::new();
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let tools_only = f
        .raw(
            HEAD,
            TOOL_CATALOG,
            json!({"preset": "head", "params": {"compacting": false}}),
        )
        .await;
    for arguments in [json!({}), json!({"preset": "head"})] {
        let program = f.raw(RUN, TOOL_CATALOG, arguments.clone()).await;
        assert_eq!(program, tools_only, "{arguments}");
        assert!(
            catalog_modes(&program)
                .iter()
                .all(|(name, _)| name != "ctx_expand"),
            "{arguments}"
        );
    }
}

#[tokio::test]
async fn codemode_catalog_without_params_follows_the_chats_setup_preset() {
    use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
    use cortexkit_role_tool_provider::ops::TOOL_CATALOG;

    // The Setup in this process names the preset, over the saved row's.
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.handler
        .module
        .setup(
            Route {
                session: SessionRef::new("runner-one", "harness-one", HEAD_CHAT),
                project: None,
                workdir: Some("/fixture/head".into()),
                paying_agent: None,
                chat_scope: None,
                agent_id: Some(AGENT.into()),
            },
            cortexkit_role_compaction::setup::SetupRequest::new(
                "worker",
                cortexkit_role_compaction::setup::ModelRef::new("test", "model"),
                100_000,
                1000,
                ProviderRules::new(SignedParts::None, EditCost::Suffix),
                vec![],
                1,
            ),
        )
        .unwrap();
    let worker = f
        .raw(
            HEAD,
            TOOL_CATALOG,
            json!({"preset": "worker", "params": {"compacting": true}}),
        )
        .await;
    for arguments in [json!({}), json!({"preset": "worker"})] {
        assert_eq!(
            f.raw(RUN, TOOL_CATALOG, arguments.clone()).await,
            worker,
            "{arguments}"
        );
    }
    // The head preset is no longer the chat's own, so it is answered as asked.
    assert_eq!(
        f.raw(RUN, TOOL_CATALOG, json!({"preset": "head"})).await,
        f.raw(HEAD, TOOL_CATALOG, json!({"preset": "head"})).await
    );
}

fn sample(name: &str, request: Value, response: Value) {
    let Some(dir) = std::env::var_os("MC_CODEMODE_SAMPLES_OUT").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    let sample = json!({"request": request, "response": response});
    std::fs::write(
        dir.join(format!("{name}.json")),
        format!("{}\n", serde_json::to_string_pretty(&sample).unwrap()),
    )
    .unwrap();
}

fn decode_sample_pages(bytes: &str) -> Vec<cortexkit_agent_identity::AgentSessionsReply> {
    let records: Vec<Value> = serde_json::from_str(bytes).unwrap();
    records
        .iter()
        .filter(|record| record["request"]["method"] == "agent.sessions")
        .map(|record| {
            let reply = serde_json::to_vec(&record["reply"]).unwrap();
            codemode::decode_agent_sessions(&reply).expect("staged agent.sessions reply decodes")
        })
        .collect()
}

#[test]
fn staged_agent_session_samples_decode_with_the_production_reader() {
    let runners = decode_sample_pages(include_str!(
        "../testdata/agent-sessions-v1.22/sessions-head-runners.json"
    ));
    assert_eq!(runners.len(), 2);
    assert!(runners[0].sessions[0].runner.is_none());
    assert!(runners[0]
        .sessions
        .iter()
        .any(|row| row.runner.as_deref() == Some("thalamus-harness")));

    let roles = decode_sample_pages(include_str!(
        "../testdata/agent-sessions-v1.22/sessions-open-roles.json"
    ));
    assert_eq!(roles.len(), 1);
    let head = codemode::select_head(roles.into_iter().next().unwrap().sessions).unwrap();
    assert_eq!(head.session.as_deref(), Some("roles-head"));

    let open = decode_sample_pages(include_str!(
        "../testdata/agent-sessions-v1.22/sessions-open.json"
    ));
    assert_eq!(open.len(), 2);
    assert!(open[0].next_cursor.is_some());
    assert!(open[1].next_cursor.is_none());
    let head =
        codemode::select_head(open.into_iter().flat_map(|page| page.sessions).collect()).unwrap();
    assert_eq!(head.session.as_deref(), Some("broca-live"));
}

#[test]
fn residence_prefers_the_newest_active_head_then_the_newest_open_head() {
    let records = |rows: Value| {
        codemode::decode_agent_sessions(&serde_json::to_vec(&sessions_reply(rows)).unwrap())
            .unwrap()
            .sessions
    };
    let active = codemode::select_head(records(json!([
        residence_row("older", Some("runner-one"), "active", 10),
        residence_row("newer", Some("runner-one"), "active", 20),
        residence_row("newest-unknown", Some("runner-one"), "unknown", 30),
    ])))
    .unwrap();
    assert_eq!(active.session.as_deref(), Some("newer"));

    let open = codemode::select_head(records(json!([
        residence_row("older", Some("runner-one"), "unknown", 10),
        residence_row("newer", Some("runner-one"), "gone", 20),
    ])))
    .unwrap();
    assert_eq!(open.session.as_deref(), Some("newer"));
}

#[tokio::test]
async fn residence_recovers_a_head_without_a_live_route_and_caches_the_route() {
    let f = Fixture::open(true);
    f.entorhinal.answer(
        "agent.sessions",
        sessions_reply(json!([residence_row(
            HEAD_CHAT,
            Some("runner-one"),
            "active",
            10
        ),])),
    );
    f.entorhinal
        .answer("context.project", project_reply(Some(PROJECT)));
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;

    for _ in 0..2 {
        let reply = f
            .call(
                RUN,
                "ctx_search",
                json!({"query": "quokka build", "sources": ["memory"]}),
            )
            .await
            .unwrap();
        assert_ne!(reply["isError"], true, "{reply}");
        assert!(reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(MEMORY));
    }
    let sessions = f.entorhinal.calls("agent.sessions");
    assert_eq!(sessions.len(), 1, "the second read uses the cached route");
    assert_eq!(
        sessions[0]["params"],
        json!({"agent_id": AGENT, "open": true})
    );
    let projects = f.entorhinal.calls("context.project");
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["params"], json!({"folder": "/fixture/head"}));
    let routes = f.handler.residence_cache.lock().unwrap();
    assert_eq!(routes[AGENT].1.paying_agent.as_deref(), Some(AGENT));
}

#[tokio::test]
async fn residence_head_without_a_runner_is_refused() {
    let f = Fixture::new();
    f.entorhinal.answer(
        "agent.sessions",
        sessions_reply(json!([residence_row(HEAD_CHAT, None, "active", 10),])),
    );
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let error = f
        .call(RUN, "ctx_search", json!({"query": "fixture"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, "codemode_chat_unavailable");
    assert_eq!(error.detail, Some(json!({"reason": "no_runner"})));
    assert!(f.entorhinal.calls("context.project").is_empty());
}

#[tokio::test(start_paused = true)]
async fn residence_refusal_and_timeout_are_unavailable() {
    for pending in [false, true] {
        let f = Fixture::new();
        if pending {
            f.entorhinal.pending("agent.sessions");
        } else {
            f.entorhinal.refuse("agent.sessions");
        }
        f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
        let error = f
            .call(RUN, "ctx_search", json!({"query": "fixture"}))
            .await
            .unwrap_err();
        assert_eq!(error.code, "codemode_chat_unavailable");
        assert_eq!(
            error.detail,
            Some(json!({"reason": "residence_unavailable"}))
        );
    }
}

#[tokio::test]
async fn residence_project_refusal_is_unavailable() {
    let f = Fixture::new();
    f.entorhinal.answer(
        "agent.sessions",
        sessions_reply(json!([residence_row(
            HEAD_CHAT,
            Some("runner-one"),
            "active",
            10
        )])),
    );
    f.entorhinal.refuse("context.project");
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let error = f
        .call(RUN, "ctx_search", json!({"query": "fixture"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, "codemode_chat_unavailable");
    assert_eq!(
        error.detail,
        Some(json!({"reason": "residence_unavailable"}))
    );
}

#[tokio::test]
async fn residence_selects_one_of_the_ambiguous_live_routes() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&head(HEAD + 2, 1, "session-two", Some(AGENT))).await;
    f.entorhinal.answer(
        "agent.sessions",
        sessions_reply(json!([residence_row(
            HEAD_CHAT,
            Some("runner-one"),
            "active",
            10
        ),])),
    );
    f.entorhinal
        .answer("context.project", project_reply(Some(PROJECT)));
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let reply = f
        .call(
            RUN,
            "ctx_search",
            json!({"query": "quokka build", "sources": ["memory"]}),
        )
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    assert!(reply["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains(MEMORY));
}

#[tokio::test]
async fn a_live_head_route_never_reads_residence() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.call(
        RUN,
        "ctx_search",
        json!({"query": "quokka build", "sources": ["memory"]}),
    )
    .await
    .unwrap();
    assert!(f.entorhinal.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refuses_tools_without_codemode() {
    let f = Fixture::new();
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.refusal(
        "reduce-refused",
        "ctx_reduce",
        "call_mode_unsupported",
        json!({"tool": "ctx_reduce", "mode": "codemode"}),
    )
    .await;
}

#[tokio::test]
async fn refuses_run_without_a_matching_live_head_route() {
    let f = Fixture::new();
    f.entorhinal
        .answer("agent.sessions", sessions_reply(json!([])));
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.refusal(
        "no-head-route",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "no_head_residence"}),
    )
    .await;
    f.bind(&head(HEAD, 2, "session-two", Some(AGENT))).await;
    f.refusal(
        "old-parent-epoch",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "no_head_residence"}),
    )
    .await;
    f.bind(&run(2, ParentState::Linked, Some(AGENT))).await;
    let reply = f
        .call(RUN, "ctx_search", json!({"query": "fixture"}))
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
}

#[tokio::test]
async fn refuses_pending_ended_and_unlinked_parents() {
    let f = Fixture::new();
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    for (state, reason) in [
        (Some(ParentState::Pending), "parent_pending"),
        (Some(ParentState::Ended), "parent_ended"),
        (None, "parent_unlinked"),
    ] {
        let mut bind = run(1, ParentState::Linked, Some(AGENT));
        bind.scope.as_mut().unwrap().parent_state = state;
        f.bind(&bind).await;
        f.refusal(
            reason,
            "ctx_search",
            "codemode_chat_unavailable",
            json!({"reason": reason}),
        )
        .await;
    }
}

#[tokio::test]
async fn refuses_missing_or_different_stamped_agents() {
    let f = Fixture::new();
    for (name, head_agent, run_agent) in [
        ("agent-mismatch", Some("another-agent"), Some(AGENT)),
        ("missing-head-agent", None, Some(AGENT)),
        ("missing-run-agent", Some(AGENT), None),
    ] {
        f.bind(&head(HEAD, 1, "session-one", head_agent)).await;
        f.bind(&run(1, ParentState::Linked, run_agent)).await;
        f.refusal(
            name,
            "ctx_search",
            "codemode_chat_unavailable",
            json!({"reason": "agent_mismatch"}),
        )
        .await;
    }
}

#[tokio::test]
async fn refuses_two_sessions_under_one_head_epoch() {
    let f = Fixture::new();
    f.bind(&head(HEAD, 1, "session-one", Some(AGENT))).await;
    f.bind(&head(HEAD + 2, 1, "session-two", Some(AGENT))).await;
    f.entorhinal.answer(
        "agent.sessions",
        sessions_reply(json!([residence_row(
            "session-three",
            Some("runner-one"),
            "active",
            10
        ),])),
    );
    f.entorhinal
        .answer("context.project", project_reply(Some(PROJECT)));
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let (result, logs) = crate::test_log::logged_async(f.call(
        RUN,
        "ctx_search",
        json!({"query": "fixture", "agent_id": AGENT}),
    ))
    .await;
    let error = result.unwrap_err();
    assert_eq!(error.code, "codemode_chat_unavailable");
    assert_eq!(error.detail, Some(json!({"reason": "ambiguous_head"})));
    let warning = logs
        .lines()
        .find(|line| line.contains("ck-mc: codemode call has no usable head chat"))
        .unwrap();
    for field in [
        "head_routes",
        "session-one",
        "session-two",
        "project-one",
        "/fixture/head",
        "agent-one",
    ] {
        assert!(warning.contains(field), "{warning} missing {field}");
    }
}

#[tokio::test]
async fn refuses_new_calls_after_the_head_route_closes() {
    let f = Fixture::new();
    f.entorhinal
        .answer("agent.sessions", sessions_reply(json!([])));
    let head = head(HEAD, 1, "session-one", Some(AGENT));
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let decision = f.handler.on_bind(&head).await;
    assert_eq!(
        format!("{decision:?}"),
        format!("{:?}", BindDecision::accept())
    );
    f.refusal(
        "head-route-before-ack",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "no_head_residence"}),
    )
    .await;
    f.handler.on_bound(&head.handle).await;
    assert!(f
        .call(RUN, "ctx_search", json!({"query": "fixture"}))
        .await
        .is_ok());
    f.handler.on_route_gone(&head.handle).await;
    f.refusal(
        "head-route-closed",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "no_head_residence"}),
    )
    .await;
}

#[tokio::test]
async fn refuses_unknown_mode_at_bind() {
    let f = Fixture::new();
    let req = head(HEAD, 1, "session-one", Some(AGENT))
        .with_call_mode(CallMode::Unknown("future-mode".into()));
    let decision = format!("{:?}", f.handler.on_bind(&req).await);
    assert!(decision.contains("unknown_call_mode"), "{decision}");
    sample(
        "unknown-mode",
        json!({"op":"route.bind", "call_mode":req.call_mode}),
        json!({"bind_decision":decision}),
    );
}

/// A list is a read, so a program may page through the chat's memories.
#[tokio::test]
async fn a_program_may_list_memories() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let list = json!({"action": "list", "content": "", "category": "", "ids": []});
    let reply = f.call(RUN, "ctx_memory", list).await.unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Memories at "), "{reply}");
    assert!(text.contains(MEMORY), "{reply}");
}

#[tokio::test]
async fn program_write_actions_reach_the_tool_without_delegation_facts() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    for (owner_authorized, delegates) in [(false, false), (false, true), (true, false)] {
        let mut bind = run(1, ParentState::Linked, Some(AGENT));
        let scope = bind.scope.as_mut().unwrap();
        scope.owner_authorized = owner_authorized;
        scope.attributes.delegates = delegates;
        f.bind(&bind).await;
        for (tool, action, arguments) in [
            (
                "ctx_memory",
                "write",
                json!({"action":"write","category":"swe:architecture","content":"Unprivileged addition."}),
            ),
            (
                "ctx_memory",
                "update",
                json!({"action":"update","ids":[1],"content":"Unprivileged update."}),
            ),
            (
                "ctx_memory",
                "archive",
                json!({"action":"archive","ids":[1]}),
            ),
            (
                "ctx_memory",
                "merge",
                json!({"action":"merge","ids":[1,2],"content":"Unprivileged merge."}),
            ),
            (
                "ctx_memory",
                "restore",
                json!({"action":"restore","ids":[1]}),
            ),
            (
                "ctx_memory",
                "accept",
                json!({"action":"accept","ids":[1,2],"content":"Unprivileged acceptance."}),
            ),
            ("ctx_memory", "keep", json!({"action":"keep","ids":[1]})),
            (
                "ctx_note",
                "write",
                json!({"action":"write","content":"Unprivileged note."}),
            ),
            (
                "ctx_note",
                "write",
                json!({"content":"Unprivileged implicit note."}),
            ),
            (
                "ctx_note",
                "update",
                json!({"action":"update","note_ids":[1],"content":"Unprivileged update."}),
            ),
            (
                "ctx_note",
                "dismiss",
                json!({"action":"dismiss","note_ids":[1]}),
            ),
        ] {
            let reply = f
                .call(RUN, tool, arguments)
                .await
                .unwrap_or_else(|error| panic!("{tool}.{action} was refused: {error:?}"));
            // The tool itself answered: a refusal from the tool, such as an
            // id the chat cannot see, comes back as a tool result.
            assert!(
                reply["content"][0]["text"].as_str().is_some(),
                "{tool}.{action}: {reply}"
            );
        }
    }
}

/// A program archives a memory and writes a note with no delegation facts on
/// its stamp. Both land as the chat's own: the note in the head chat's
/// session and project, not the program route's bind identity, and the
/// archive in the chat's project's memory history, written by `ctx_memory`
/// exactly as a direct call records it.
#[tokio::test]
async fn a_program_archives_a_memory_and_writes_a_note_as_its_chat() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;

    let reply = f
        .call(RUN, "ctx_memory", json!({"action": "archive", "ids": [1]}))
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    let reply = f
        .call(
            RUN,
            "ctx_note",
            json!({"action": "write", "content": "Program note."}),
        )
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");

    let db = f.handler.module.store_db().unwrap();
    let status: String = db
        .with_connection(|conn| {
            conn.query_row("SELECT status FROM memories WHERE id = 1", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(status, "archived");
    let history: i64 = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM memory_history WHERE memory_id = 1",
                [],
                |row| row.get(0),
            )
        })
        .unwrap();
    assert_eq!(history, 1);
    let (project, decision): (String, String) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT project_path, after_json FROM memory_journal",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!(project, PROJECT);
    let decision: Value = serde_json::from_str(&decision).unwrap();
    assert_eq!(decision["writer"], "ctx_memory", "{decision}");
    assert_eq!(decision["operation"], "archive", "{decision}");
    let note: (String, String, Option<String>) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT session_id, harness, project_path FROM notes WHERE content = 'Program note.'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        })
        .unwrap();
    assert_eq!(
        note,
        (
            HEAD_CHAT.to_owned(),
            "harness-one".to_owned(),
            Some(PROJECT.to_owned())
        )
    );
    // The chat's own direct read sees the program's note.
    let reply = f
        .call(HEAD, "ctx_note", json!({"action": "read"}))
        .await
        .unwrap();
    assert!(
        reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Program note."),
        "{reply}"
    );
    // Letting programs change notes and memories still leaves `ctx_reduce`
    // direct-only.
    let error = f
        .call(RUN, "ctx_reduce", json!({"drop": "1"}))
        .await
        .unwrap_err();
    assert_eq!(error.code, "call_mode_unsupported");
}

/// While the chat that started a program is not linked to it, every call is
/// refused. A read keeps the general refusal; a write says why it cannot
/// change anything and what to do. Nothing reaches the store either way.
#[tokio::test]
async fn a_program_write_needs_a_linked_chat() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    for (state, reason, says) in [
        (
            Some(ParentState::Pending),
            "parent_pending",
            "not connected to it yet",
        ),
        (Some(ParentState::Ended), "parent_ended", "has ended"),
        (None, "parent_unlinked", "not started from a chat"),
    ] {
        let mut bind = run(1, ParentState::Linked, Some(AGENT));
        bind.scope.as_mut().unwrap().parent_state = state;
        f.bind(&bind).await;
        let before = f.store_changes();
        for (tool, arguments) in [
            ("ctx_memory", json!({"action": "archive", "ids": [1]})),
            (
                "ctx_note",
                json!({"action": "write", "content": "Late note."}),
            ),
        ] {
            let error = f.call(RUN, tool, arguments).await.unwrap_err();
            assert_eq!(error.code, "codemode_chat_unavailable", "{tool} {reason}");
            assert_eq!(error.detail, Some(json!({"reason": reason})));
            assert!(
                error.message.contains(says)
                    && error.message.contains("cannot change memories or notes"),
                "{tool} {reason}: {}",
                error.message
            );
        }
        for (tool, arguments) in [
            ("ctx_memory", json!({"action": "get", "ids": [1]})),
            ("ctx_note", json!({"action": "read"})),
        ] {
            let error = f.call(RUN, tool, arguments).await.unwrap_err();
            assert_eq!(error.code, "codemode_chat_unavailable", "{tool} {reason}");
            assert_eq!(error.detail, Some(json!({"reason": reason})));
            assert_eq!(
                error.message,
                "The program cannot use the head chat's Magic Context tools."
            );
        }
        assert_eq!(f.store_changes(), before, "{reason} wrote to the store");
    }
}

/// A worker chat's plan has no `ctx_memory` or `ctx_note`, so a program it
/// starts is refused them exactly as the chat's own direct call is.
#[tokio::test]
async fn a_program_cannot_use_tools_its_worker_chat_lacks() {
    let f = Fixture::open_as(true, "worker");
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let before = f.store_changes();
    for (tool, arguments) in [
        ("ctx_memory", json!({"action": "archive", "ids": [1]})),
        (
            "ctx_memory",
            json!({"action": "write", "category": "swe:architecture", "content": "Worker addition."}),
        ),
        (
            "ctx_note",
            json!({"action": "write", "content": "Worker note."}),
        ),
    ] {
        let direct = f.call(HEAD, tool, arguments.clone()).await.unwrap_err();
        let program = f.call(RUN, tool, arguments).await.unwrap_err();
        assert_eq!(
            (program.code.as_str(), program.message.as_str()),
            (direct.code.as_str(), direct.message.as_str()),
            "{tool}"
        );
    }
    assert_eq!(f.store_changes(), before);
}

#[tokio::test]
async fn owner_authorized_delegating_program_can_still_write() {
    let f = Fixture::open(true);
    f.bind(&head(HEAD, 1, HEAD_CHAT, Some(AGENT))).await;
    let mut bind = run(1, ParentState::Linked, Some(AGENT));
    let scope = bind.scope.as_mut().unwrap();
    scope.owner_authorized = true;
    scope.attributes.delegates = true;
    f.bind(&bind).await;

    let before = f.store_changes();
    let reply = f
        .call(
            RUN,
            "ctx_note",
            json!({"action":"write","content":"Delegated note."}),
        )
        .await
        .unwrap();
    assert_ne!(reply["isError"], true, "{reply}");
    assert!(f.store_changes() > before);
    let reply = f
        .call(HEAD, "ctx_note", json!({"action":"read"}))
        .await
        .unwrap();
    assert!(
        reply["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Delegated note."),
        "{reply}"
    );
}

#[tokio::test]
async fn audits_codemode_calls_even_when_refused() {
    let f = Fixture::new();
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    let (result, logs) = crate::test_log::logged_async(f.call(RUN, "ctx_reduce", json!({}))).await;
    assert!(result.is_err());
    let line = logs
        .lines()
        .find(|line| line.contains("ck-mc: codemode tool call"))
        .unwrap();
    for field in [
        "ctx_reduce",
        "agent_id=\"agent-one\"",
        "run_id=\"run-one\"",
        "call_mode=\"codemode\"",
    ] {
        assert!(line.contains(field), "{line} missing {field}");
    }
}

#[test]
fn manifest_provides_call_modes_but_not_worker_runs() {
    let manifest = serde_json::to_value(manifest(crate::MODULE_ID)).unwrap();
    let provided = manifest["capabilities"]["provides"].as_array().unwrap();
    assert!(provided.contains(&json!("call-modes/v1")));
    assert!(!provided.contains(&json!("worker-runs/v1")));
}
