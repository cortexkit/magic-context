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
}

impl Fixture {
    fn new() -> Self {
        Self::open(false)
    }

    fn open(with_chat: bool) -> Self {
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
                preset: Some("head".into()),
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
        let handler = Handler::new(Module::new(
            client,
            crate::pass::Settings::default(),
            Some(db),
            store,
        ));
        Self { _dir: dir, handler }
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
    let client = SubcRunnerClient::new(
        dir.path().join("no-daemon"),
        Arc::new(ChildScopes::new("codemode-discovery")),
    );
    let config = crate::config::Config::Files(crate::config::Loader::with_user_path(
        dir.path().join("user.jsonc"),
    ));
    let f = Fixture {
        _dir: dir,
        handler: Handler::new(Module::new(client, config, None, None)),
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
    let error = f.call(RUN, TOOL_CATALOG, catalog).await.unwrap_err();
    assert_eq!(error.code, "codemode_chat_unavailable");
    assert_eq!(error.detail, Some(json!({"reason":"no_head_route"})));
}

#[tokio::test]
async fn codemode_discovery_on_undeclared_route_serves_the_head_catalog() {
    assert_head_discovery(false).await;
}

#[tokio::test]
async fn codemode_discovery_on_tool_route_serves_the_head_catalog() {
    assert_head_discovery(true).await;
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
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.refusal(
        "no-head-route",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "no_head_route"}),
    )
    .await;
    f.bind(&head(HEAD, 2, "session-two", Some(AGENT))).await;
    f.refusal(
        "old-parent-epoch",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "no_head_route"}),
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
    f.bind(&run(1, ParentState::Linked, Some(AGENT))).await;
    f.refusal(
        "ambiguous-head",
        "ctx_search",
        "codemode_chat_unavailable",
        json!({"reason": "ambiguous_head"}),
    )
    .await;
}

#[tokio::test]
async fn refuses_new_calls_after_the_head_route_closes() {
    let f = Fixture::new();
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
        json!({"reason": "no_head_route"}),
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
        json!({"reason": "no_head_route"}),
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

#[tokio::test]
async fn program_write_actions_require_both_daemon_delegation_facts() {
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
            let before = f.store_changes();
            let error = f.call(RUN, tool, arguments).await.unwrap_err();
            assert_eq!(error.code, "codemode_read_only", "{tool}.{action}");
            assert_eq!(
                error.message,
                "Programs can only read Magic Context. Call this tool directly to change memories or notes."
            );
            assert_eq!(error.detail, Some(json!({"tool": tool, "action": action})));
            assert_eq!(
                f.store_changes(),
                before,
                "{tool}.{action} wrote to the store"
            );
        }
    }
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
