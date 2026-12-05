use super::*;

const CHANNEL: u16 = 37;
const PREVIEW: &str = "memory.pack_change_preview";
const PREVIEW_BODY: &[u8] = br#"{"method":"memory.pack_change_preview","params":{}}"#;

fn handler(temp: &tempfile::TempDir, moves: bool) -> Handler {
    let context =
        crate::context_db::ContextDb::create_for_tests(&temp.path().join("context.db")).unwrap();
    Handler::new(Module::with_journal(
        SubcRunnerClient::new(
            temp.path().join("unused-preview-connection"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        Some(context),
        None,
        Arc::new(crate::agent_data::Journal::in_memory()),
        moves,
    ))
}

fn management() -> RouteTarget {
    RouteTarget::ManagementSurface {
        module_id: crate::MODULE_ID.into(),
    }
}

fn app() -> RouteTarget {
    RouteTarget::InternalService {
        module_id: crate::MODULE_ID.into(),
        service_id: crate::app_read::ROLE.0.into(),
    }
}

fn session() -> RouteTarget {
    RouteTarget::ToolProvider {
        module_id: crate::MODULE_ID.into(),
    }
}

fn reserved(module_id: &str) -> Principal {
    Principal::Reserved {
        module_id: module_id.into(),
    }
}

fn bind(target: RouteTarget, principal: Option<Principal>, harness: &str) -> RouteBindRequest {
    let mut request = RouteBindRequest::new(
        subc_client_rs::RouteHandle::detached(CHANNEL, 1),
        target,
        BindIdentity::new(harness, "test-session"),
    );
    request.principal = principal;
    request
}

async fn accept(handler: &Handler, route: &RouteBindRequest) {
    let decision = handler.on_bind(route).await;
    assert!(format!("{decision:?}").contains("Accept"), "{decision:?}");
}

fn runner_route() -> RouteBindRequest {
    let mut request = bind(session(), Some(reserved("broca")), "worker");
    request.role_versions = Some([(COMPACTION_ROLE.0.into(), COMPACTION_ROLE.1.into())].into());
    request
}

#[tokio::test]
async fn the_runner_route_bypasses_preview_for_malformed_and_large_setup_bodies() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, false);
    accept(&handler, &runner_route()).await;

    let malformed = b"not JSON";
    let setup = serde_json::to_vec(&json!({
        "method": ops::COMPACTION_SETUP,
        "params": {
            "model": {"provider": "probe", "model": "probe"},
            "context_window": 32768,
            "default_root": "x".repeat(2 * 1024 * 1024),
        },
    }))
    .unwrap();
    assert!(setup.len() >= 2 * 1024 * 1024);
    // The guard returns None before the preview decoder can inspect either
    // body, leaving the bytes to the runner's existing dispatch.
    for body in [malformed.as_slice(), setup.as_slice()] {
        assert!(handler.pack_preview_dispatch(CHANNEL, body).await.is_none());
    }
    let original = wire::decode(malformed).unwrap_err();
    let refusal = handler.dispatch(CHANNEL, malformed).await.unwrap_err();
    assert_eq!(refusal.code, "invalid_params");
    assert_eq!(refusal.code, original.code);
    assert_eq!(refusal.message, original.message);
    assert_eq!(refusal.detail, original.detail);
}

#[tokio::test]
async fn entorhinal_binds_preview_and_agent_data_as_separate_routes() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, true);
    let management = bind(management(), Some(reserved("entorhinal")), "consumer");
    let agent_data = bind(
        RouteTarget::InternalService {
            module_id: crate::MODULE_ID.into(),
            service_id: cortexkit_role_agent_data::SERVICE_ID.into(),
        },
        Some(reserved("entorhinal")),
        "agent-data",
    );
    accept(&handler, &management).await;
    assert!(handler
        .pack_preview_bound
        .lock()
        .unwrap()
        .contains(&CHANNEL));
    assert!(handler.agent_data_bound.lock().unwrap().is_empty());

    accept(&handler, &agent_data).await;
    assert_eq!(
        handler.agent_data_bound.lock().unwrap()[&CHANNEL],
        "reserved:entorhinal"
    );
    assert!(handler
        .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
        .await
        .is_none());
    let refusal = handler
        .agent_data(CHANNEL, PREVIEW_BODY)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refusal.code.as_str(), "invalid_request");
}

#[tokio::test]
async fn an_agent_data_role_does_not_displace_an_admitted_management_target() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, true);
    let mut route = bind(management(), Some(reserved("occipital")), "commands");
    route.role_versions = Some([(cortexkit_role_agent_data::ROLE.into(), "v1".into())].into());

    accept(&handler, &route).await;
    assert!(handler
        .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
        .await
        .is_none());
    let answer = handler
        .command(CHANNEL, br#"{"method":"commands.describe","params":{}}"#)
        .await
        .expect("Occipital retains its management route")
        .unwrap();
    assert_eq!(
        answer,
        serde_json::to_value(crate::user_commands::describe()).unwrap()
    );

    route.principal = Some(reserved("entorhinal"));
    accept(&handler, &route).await;
    assert!(handler
        .pack_preview_bound
        .lock()
        .unwrap()
        .contains(&CHANNEL));
    assert!(handler.command_bound.lock().unwrap().is_empty());
    assert!(handler.agent_data_bound.lock().unwrap().is_empty());
}

async fn op(handler: &Handler, method: &str, params: Value) -> Result<Value, Refusal> {
    let body = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
    handler
        .pack_preview_dispatch(CHANNEL, &body)
        .await
        .expect("the preview route or method should be handled")
}

#[tokio::test]
async fn attested_entorhinal_can_read_the_preview_without_a_session() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, false);
    let request = bind(management(), Some(reserved("entorhinal")), "test-consumer");
    accept(&handler, &request).await;
    let sample: Value =
        serde_json::from_str(include_str!("../testdata/memory-pack-preview-v1/zero.json")).unwrap();
    let mut result = op(&handler, PREVIEW, sample["request"].clone())
        .await
        .unwrap();
    assert!(result["as_of_ms"].as_u64().unwrap() > 0);
    result["as_of_ms"] = sample["response"]["result"]["as_of_ms"].clone();
    assert_eq!(result, sample["response"]["result"]);
}

#[tokio::test]
async fn attested_entorhinal_can_preview_a_clear_using_the_session_pack_registry() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, false);
    accept(
        &handler,
        &bind(management(), Some(reserved("entorhinal")), "test"),
    )
    .await;
    let desk = crate::memory_profile::desk_tests::desk();
    let result = op(
        &handler,
        PREVIEW,
        json!({
            "schema": 1,
            "project_id": "pj-sample",
            "clear": {"domain": crate::memory_profile::desk_tests::DOMAIN},
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        result["default"],
        json!({"state": "chosen", "name": desk.name, "version": desk.version, "selected_by": "domain_default"})
    );
    assert_eq!(
        result["unmaintained"],
        json!({"memories": 0, "by_category": []})
    );
}

#[tokio::test]
async fn the_preview_route_serves_no_other_management_operation() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, false);
    handler
        .on_bind(&bind(management(), Some(reserved("entorhinal")), "test"))
        .await;
    for (method, params) in [
        ("commands.describe", json!({})),
        ("commands.run", json!({"id":"dreamer_lab_run","args":{}})),
        ("role.describe", json!({})),
        ("transform.declare", json!({})),
        ("attribution.read", json!({})),
        ("context.head", json!({})),
        (
            "memories.stats",
            json!({"level":"project","owner":"pj-sample"}),
        ),
        ("anything.else", json!({})),
    ] {
        let refusal = op(&handler, method, params).await.unwrap_err();
        assert_eq!(refusal.code, "unknown_method", "{method}");
    }
}

#[tokio::test]
async fn other_routes_bypass_preview_dispatch_even_after_channel_reuse() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, false);
    for (target, principal, harness) in [
        (management(), Some(Principal::Direct), "operator"),
        (management(), Some(Principal::Unverified), "entorhinal"),
        (management(), None, "entorhinal"),
        (management(), Some(reserved("occipital")), "commands"),
        (management(), Some(reserved("callosum")), "fed-app:desktop"),
        (management(), Some(reserved("other")), "entorhinal"),
        (app(), Some(reserved("callosum")), "fed-app:desktop"),
        (app(), Some(reserved("entorhinal")), "test"),
        (session(), Some(reserved("broca")), "worker"),
        (session(), Some(reserved("entorhinal")), "test"),
    ] {
        handler
            .on_bind(&bind(management(), Some(reserved("entorhinal")), "test"))
            .await;
        handler.on_bind(&bind(target, principal, harness)).await;
        assert!(
            handler
                .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
                .await
                .is_none(),
            "{harness} must go directly to its own dispatch"
        );
    }
}

#[tokio::test]
async fn other_surfaces_keep_their_own_refusals_for_the_preview_method() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp, true);
    // A local app is admitted only with the daemon's desktop stamp, on the
    // management surface too, so both direct callers carry it; a caller
    // relayed by Callosum needs none.
    for (target, principal, harness, stamped, expected) in [
        (
            management(),
            Principal::Direct,
            "operator",
            true,
            "unknown_method",
        ),
        (
            app(),
            Principal::Direct,
            "operator",
            true,
            "app_op_unavailable",
        ),
        (
            app(),
            reserved("callosum"),
            "fed-app:desktop",
            false,
            "unknown_method",
        ),
    ] {
        let mut route = bind(target, Some(principal), harness);
        if stamped {
            route = super::operator_app_tests::with_desktop_stamp(route);
        }
        accept(&handler, &route).await;
        assert!(handler
            .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
            .await
            .is_none());
        assert!(handler.attribution_read(CHANNEL, PREVIEW_BODY).is_none());
        assert!(handler.command(CHANNEL, PREVIEW_BODY).await.is_none());
        let caller = handler.app_bound.lock().unwrap()[&CHANNEL].clone();
        let refusal = handler
            .app_dispatch(PREVIEW_BODY, &caller)
            .await
            .err()
            .expect("app dispatch must refuse");
        assert_eq!(refusal.code, expected);
    }

    let context = bind(
        RouteTarget::InternalService {
            module_id: crate::MODULE_ID.into(),
            service_id: crate::context_read::ROLE.0.into(),
        },
        Some(reserved("colliculus")),
        "context-reader",
    );
    accept(&handler, &context).await;
    assert!(handler
        .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
        .await
        .is_none());
    assert!(handler.context_bound.lock().unwrap().contains(&CHANNEL));
    let refusal = handler
        .module
        .context_read()
        .read(PREVIEW_BODY)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "unknown_method");

    accept(&handler, &runner_route()).await;
    assert!(handler
        .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
        .await
        .is_none());
    let refusal = handler.dispatch(CHANNEL, PREVIEW_BODY).await.unwrap_err();
    assert_eq!(refusal.code, "unknown_method");

    let mut flow = bind(management(), Some(reserved("basal")), "flow");
    let mut scope = subc_protocol::scope::ScopeStamp::new(
        reserved("basal"),
        "flow-scope",
        1,
        subc_protocol::scope::ScopeKind::Worker,
    );
    scope.owner_authorized = true;
    scope.attributes.flow_id = Some("preview-flow".into());
    flow.scope = Some(scope);
    accept(&handler, &flow).await;
    assert!(handler
        .pack_preview_dispatch(CHANNEL, PREVIEW_BODY)
        .await
        .is_none());
    match handler.flow_request(CHANNEL, PREVIEW_BODY).await {
        Some(HandlerOutcome::Error { code, .. }) => assert_eq!(code, "flow_route_not_admitted"),
        _ => panic!("flow admission must refuse the preview"),
    }
}
