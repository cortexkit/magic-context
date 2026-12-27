use super::*;
use futures_util::FutureExt;
use sha2::{Digest, Sha256};
use subc_protocol::{peer::RouteBindPeer, session::ModuleControlRequest};

const UNSTAMPED: &str =
    include_str!("../testdata/operator-app-v1/module_control_request_route_bind.json");
const STAMPED: &str = include_str!(
    "../testdata/operator-app-v1/module_control_request_route_bind_with_operator_app.json"
);

fn sampled_bind(sample: &str) -> RouteBindRequest {
    let ModuleControlRequest::RouteBind {
        route_channel,
        epoch,
        identity,
        principal,
        consumer_capabilities,
        admission_facts,
        ..
    } = serde_json::from_str(sample).unwrap()
    else {
        panic!("expected a recorded route.bind");
    };
    // The SDK decodes the peer keys from the same bind body, separately
    // from the control request. Retarget only the provider in the recording.
    let mut request = RouteBindRequest::new(
        subc_client_rs::RouteHandle::detached(route_channel, epoch),
        RouteTarget::InternalService {
            module_id: crate::MODULE_ID.into(),
            service_id: crate::app_read::ROLE.0.into(),
        },
        identity,
    )
    .with_peer(serde_json::from_str::<RouteBindPeer>(sample).unwrap());
    request.principal = principal;
    request.consumer_capabilities = consumer_capabilities;
    request.admission_facts = admission_facts;
    request
}

pub(super) fn with_desktop_stamp(request: RouteBindRequest) -> RouteBindRequest {
    request.with_peer(serde_json::from_str(STAMPED).unwrap())
}

const REFUSAL_CODE: &str = "operator_carrier_required";
const REFUSAL_MESSAGE: &str =
    "Magic Context serves a local app only when the CortexKit service confirms that it is the Alfonso app. On macOS, trust a development build with `ck app trust`.";

fn targets() -> [RouteTarget; 2] {
    [
        sampled_bind(STAMPED).target,
        RouteTarget::ManagementSurface {
            module_id: crate::MODULE_ID.into(),
        },
    ]
}

fn handler(context: Option<crate::context_db::ContextDb>) -> Handler {
    Handler::new(Module::new(
        SubcRunnerClient::new(
            PathBuf::from("unused-operator-app-connection"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        context,
        None,
    ))
}

#[test]
fn operator_app_samples_match_published_hashes() {
    let sums = format!(
        "{:x}  module_control_request_route_bind.json\n{:x}  module_control_request_route_bind_with_operator_app.json\n",
        Sha256::digest(UNSTAMPED),
        Sha256::digest(STAMPED),
    );
    assert_eq!(sums, include_str!("../testdata/operator-app-v1/SHA256SUMS"));
}

#[test]
fn manifest_requests_operator_app_stamp_in_both_modes() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for(crate::MODULE_ID, agent_data)).unwrap();
        let claims = manifest["capabilities"]["provides"].as_array().unwrap();
        assert_eq!(
            claims
                .iter()
                .filter(|claim| **claim == "operator-app/v1")
                .count(),
            1,
            "agent_data={agent_data}"
        );
    }
}

/// The service that serves the reads refuses at the bind. The management
/// surface also counts what is here before a restore, for any local program,
/// so there every other request gets the same refusal. Only a program that
/// calls itself the Alfonso app is refused at the bind there, too.
#[tokio::test]
async fn an_unstamped_direct_bind_is_refused_on_both_surfaces() {
    let handler = handler(None);
    let [service, management] = targets();
    let mut request = sampled_bind(UNSTAMPED);
    assert!(request.peer.operator_app.is_none());
    request.target = service;
    assert_eq!(
        format!("{:?}", handler.on_bind(&request).await),
        format!("{:?}", BindDecision::reject(REFUSAL_CODE, REFUSAL_MESSAGE)),
    );

    request.target = management;
    request.identity.harness = "alfonso-desktop".into();
    assert_eq!(
        format!("{:?}", handler.on_bind(&request).await),
        format!("{:?}", BindDecision::reject(REFUSAL_CODE, REFUSAL_MESSAGE)),
    );

    request.identity.harness = "some-program".into();
    handler.on_bind(&request).await;
    assert!(handler.app_bound.lock().unwrap().is_empty());
    for method in [
        "memories.stats",
        "context.watch",
        "commands.run",
        "commands.list",
        "import.scan",
        "lab.run",
        "nothing.known",
    ] {
        let body = serde_json::to_vec(&json!({"method": method, "params": {}})).unwrap();
        let answer = handler
            .routed(
                request.handle.channel,
                &body,
                crate::user_commands::delete_approval::Check::NoRoute,
            )
            .await;
        let Some(HandlerOutcome::Error { code, message, .. }) = answer else {
            panic!("{method} was not refused: {answer:?}");
        };
        assert_eq!(
            (code.as_str(), message.as_str()),
            (REFUSAL_CODE, REFUSAL_MESSAGE),
            "{method}"
        );
    }
}

#[test]
fn app_caller_records_the_app_from_the_bind_peer() {
    let request = sampled_bind(STAMPED);
    let caller = app_admission(&request).unwrap();
    assert_eq!(caller.operator_app.as_deref(), Some("alfonso-desktop"));
}

#[tokio::test]
async fn a_desktop_stamped_direct_bind_is_admitted_on_both_surfaces() {
    let handler = handler(None);
    for target in targets() {
        let mut request = sampled_bind(STAMPED);
        request.target = target;
        let decision = handler.on_bind(&request).await;
        assert_eq!(
            format!("{decision:?}"),
            format!("{:?}", BindDecision::accept())
        );
        let routes = handler.app_bound.lock().unwrap();
        let caller = &routes[&request.handle.channel];
        assert_eq!(caller.operator_app.as_deref(), Some("alfonso-desktop"));
        assert!(caller.allows_method("context.watch"));
    }
}

#[test]
fn a_stamp_for_another_app_is_refused() {
    let mut request = sampled_bind(STAMPED);
    request.peer.operator_app.as_mut().unwrap().app = "another-app".into();
    let refusal = app_admission(&request).unwrap_err();
    assert_eq!(refusal.code, REFUSAL_CODE);
    assert_eq!(refusal.message, REFUSAL_MESSAGE);
}

#[tokio::test]
async fn a_watch_without_admission_gets_the_same_refusal_as_a_read() {
    let handler = handler(None);
    let mut caller = app_admission(&sampled_bind(STAMPED)).unwrap();
    caller.operator_app = None;
    for (method, params) in [
        (
            "context.watch",
            json!({"sessions": [crate::app_read::fixture_tests::head()]}),
        ),
        ("memories.stats", json!({"level": "global"})),
    ] {
        let body = serde_json::to_vec(&json!({"method":method, "params":params})).unwrap();
        let Err(refusal) = handler.app_dispatch(&body, &caller).await else {
            panic!("{method} was dispatched without admission");
        };
        assert_eq!(refusal.code, REFUSAL_CODE, "{method}");
        assert_eq!(refusal.message, REFUSAL_MESSAGE);
    }
}

#[tokio::test]
async fn a_refused_app_read_does_not_wait_for_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let handler = handler(Some(db));
    // A read that reaches the replica stays pending until it can use the store.
    let _resume = handler.module.app_read().gate_thread().await;
    let mut caller = app_admission(&sampled_bind(STAMPED)).unwrap();
    caller.operator_app = None;
    let body = br#"{"method":"memories.stats","params":{"level":"global"}}"#;
    let Some(Err(refusal)) = handler.app_dispatch(body, &caller).now_or_never() else {
        panic!("expected refusal before dispatch to the store");
    };
    assert_eq!(refusal.code, REFUSAL_CODE);

    // The same read from an admitted caller does reach the paused replica.
    let admitted = app_admission(&sampled_bind(STAMPED)).unwrap();
    assert!(handler
        .app_dispatch(body, &admitted)
        .now_or_never()
        .is_none());
}
