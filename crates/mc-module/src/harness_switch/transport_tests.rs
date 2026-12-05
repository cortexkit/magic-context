//! The `mc-harness-switch/v1` service on the wire: the manifest, the bind,
//! and the dispatch of its requests. Only prefrontal's module binds.

use super::*;
use subc_client_rs::RouteHandle;

fn handler() -> Handler {
    Handler::new(Module::with_journal(
        SubcRunnerClient::new(
            PathBuf::from("unused-connection-file"),
            Arc::new(ChildScopes::new("ck-mc-test")),
        ),
        crate::pass::Settings::default(),
        None,
        None,
        Arc::new(crate::agent_data::Journal::in_memory()),
        false,
    ))
}

fn bind(channel: u16, module: &str, principal: Option<Principal>) -> RouteBindRequest {
    let mut request = RouteBindRequest::new(
        RouteHandle::detached(channel, 1),
        RouteTarget::InternalService {
            module_id: module.into(),
            service_id: crate::harness_switch::SERVICE_ID.into(),
        },
        BindIdentity::new("prefrontal", "switch"),
    );
    request.principal = principal;
    request
}

fn reserved(module_id: &str) -> Option<Principal> {
    Some(Principal::Reserved {
        module_id: module_id.into(),
    })
}

/// A request every bound route answers without any store: an unknown op.
fn unknown_op() -> Vec<u8> {
    wire::encode("move.abort", &json!({}))
}

#[test]
fn the_manifest_declares_the_harness_switch_service_with_or_without_agent_data() {
    for agent_data in [false, true] {
        let manifest = serde_json::to_value(manifest_for("magic-context", agent_data)).unwrap();
        let roles: Vec<&Value> = manifest["provides"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|role| role["service_id"] == crate::harness_switch::SERVICE_ID)
            .collect();
        assert_eq!(
            roles,
            [&json!({
                "role": "internal_service",
                "service_id": "mc-harness-switch/v1",
                "transport": "bulk",
                "agent_facing": false,
                "operations": ["move.check", "move.run", "wrapup.start", "summarizer.read", "summarizer.watch", "summarizer.unwatch"],
            })]
        );
    }
}

/// Only `reserved:prefrontal` binds, by the principal the daemon stamped;
/// every other caller is refused `caller_forbidden` and its channel reaches
/// nothing. A bound route's requests go to the service before any other
/// handler.
#[tokio::test]
async fn only_prefrontal_binds_the_harness_switch_and_its_requests_go_to_the_service() {
    let handler = handler();
    let accepted = handler
        .on_bind(&bind(5, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    assert!(
        !format!("{accepted:?}").contains("caller_forbidden"),
        "{accepted:?}"
    );
    assert!(handler.switch_bound.lock().unwrap().contains(&5));
    assert!(handler.app_bound.lock().unwrap().is_empty());
    assert!(handler.bound.lock().unwrap().is_empty());
    let answer = handler.harness_switch(5, &unknown_op()).await.unwrap();
    assert_eq!(answer.unwrap_err().code, codes::UNKNOWN_METHOD);

    for principal in [
        None,
        Some(Principal::Direct),
        Some(Principal::Unverified),
        reserved("entorhinal"),
        reserved("callosum"),
        reserved("broca"),
        reserved("thalamus"),
        reserved("prefrontal-core"),
        reserved(crate::MODULE_ID),
    ] {
        let refused = handler
            .on_bind(&bind(6, crate::MODULE_ID, principal.clone()))
            .await;
        assert!(
            format!("{refused:?}").contains("caller_forbidden"),
            "{principal:?}: {refused:?}"
        );
        assert!(handler.harness_switch(6, &unknown_op()).await.is_none());
        assert!(handler.app_bound.lock().unwrap().is_empty());
    }
    // Prefrontal's route to another module's service of that name is not ours.
    let refused = handler
        .on_bind(&bind(6, "broca", reserved("prefrontal")))
        .await;
    assert!(format!("{refused:?}").contains("caller_forbidden"));
    assert!(handler.harness_switch(6, &unknown_op()).await.is_none());
    // A channel bound again for something else is no longer a switch route.
    let mut app = bind(5, crate::MODULE_ID, Some(Principal::Direct));
    app.target = RouteTarget::InternalService {
        module_id: crate::MODULE_ID.into(),
        service_id: crate::app_read::ROLE.0.into(),
    };
    handler
        .on_bind(&operator_app_tests::with_desktop_stamp(app))
        .await;
    assert!(handler.harness_switch(5, &unknown_op()).await.is_none());
}
