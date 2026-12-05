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

/// A `summarizer.watch` on a route ends on `summarizer.unwatch` of its chat
/// there (which answers whether one was ended), and when the channel is
/// bound again; a watch of another chat or on another route stays.
#[tokio::test]
async fn a_summarizer_watch_ends_on_unwatch_and_when_its_route_is_bound_again() {
    let handler = handler();
    let chat = |session: &str| crate::harness_switch::Chat {
        harness: "opencode2".into(),
        session: session.into(),
        runner: "thalamus".into(),
    };
    handler
        .on_bind(&bind(5, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    let mut watched = handler.switch_watch_register(5, &chat("a"));
    let mut other_chat = handler.switch_watch_register(5, &chat("b"));
    let mut other_route = handler.switch_watch_register(6, &chat("a"));
    assert!(handler.switch_unwatch(5, &chat("a")));
    assert_eq!(
        watched.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    assert!(!handler.switch_unwatch(5, &chat("a")));
    assert_eq!(
        other_chat.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    assert_eq!(
        other_route.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    );
    // The unwatch answer as the route sends it.
    let body = wire::encode(
        crate::harness_switch::SUMMARIZER_UNWATCH,
        &json!({"chat": chat("b")}),
    );
    let (watch, named) = crate::harness_switch::watch_params(&body).unwrap();
    assert!(!watch);
    assert!(handler.switch_unwatch(5, &named.unwrap()));
    assert_eq!(
        other_chat.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    // Channel 6 is bound again (as any route): its watch ends.
    handler
        .on_bind(&bind(6, crate::MODULE_ID, reserved("prefrontal")))
        .await;
    assert_eq!(
        other_route.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
}
