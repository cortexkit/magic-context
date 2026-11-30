use super::*;

const CHANNEL: u16 = 37;
const PREVIEW: &str = "memory.pack_change_preview";

fn handler(temp: &tempfile::TempDir) -> Handler {
    let context =
        crate::context_db::ContextDb::create_for_tests(&temp.path().join("context.db")).unwrap();
    Handler::new(Module::new(
        SubcRunnerClient::new(
            temp.path().join("unused-preview-connection"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        Some(context),
        None,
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

async fn op(handler: &Handler, method: &str, params: Value) -> Result<Value, Refusal> {
    handler
        .pack_preview_dispatch(CHANNEL, &mut json!({"method": method, "params": params}))
        .await
        .expect("the preview route or method should be handled")
}

#[tokio::test]
async fn attested_entorhinal_can_read_the_preview_without_a_session() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp);
    let request = bind(management(), Some(reserved("entorhinal")), "test-consumer");
    let decision = handler.on_bind(&request).await;
    assert!(format!("{decision:?}").contains("Accept"), "{decision:?}");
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
async fn the_preview_route_serves_no_other_management_operation() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp);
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
async fn the_preview_is_unknown_on_other_routes_even_after_channel_reuse() {
    let temp = tempfile::tempdir().unwrap();
    let handler = handler(&temp);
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
        let refusal = op(&handler, PREVIEW, json!({"schema": 2}))
            .await
            .unwrap_err();
        assert_eq!(refusal.code, "unknown_method", "{harness}");
        assert_eq!(refusal.detail, Refusal::unknown_method(PREVIEW).detail);
    }
}
