use super::*;
use subc_protocol::scope::{ScopeKind, ScopeStamp};

#[tokio::test]
async fn import_refuses_federated_and_flow_scoped_routes_at_bind() {
    let dir = tempfile::tempdir().unwrap();
    let handler = Handler::new(Module::new(
        SubcRunnerClient::new(
            dir.path().join("unused"),
            Arc::new(ChildScopes::new(crate::MODULE_ID)),
        ),
        crate::pass::Settings::default(),
        None,
        None,
    ));
    let bind = |channel, principal, identity| {
        let mut request = RouteBindRequest::new(
            subc_client_rs::RouteHandle::detached(channel, 1),
            RouteTarget::InternalService {
                module_id: crate::MODULE_ID.into(),
                service_id: crate::import::SERVICE_ID.into(),
            },
            BindIdentity::new(identity, "legacy-import"),
        );
        request.principal = Some(Principal::Reserved {
            module_id: principal,
        });
        request
    };

    let relay = bind(11, "callosum".into(), "fed-app:remote-desktop");
    let mut scoped = bind(12, "prefrontal".into(), "flow");
    let mut scope = ScopeStamp::new(
        Principal::Reserved {
            module_id: "basal".into(),
        },
        "flow/import/1",
        1,
        ScopeKind::Worker,
    );
    scope.attributes.flow_id = Some("import-fixture".into());
    scoped.scope = Some(scope);
    for request in [relay, scoped] {
        let decision = handler.on_bind(&request).await;
        assert!(
            format!("{decision:?}").contains("caller_forbidden"),
            "{decision:?}"
        );
        assert!(!handler
            .import_bound
            .lock()
            .unwrap()
            .contains_key(&request.handle.channel));
    }
    let unscoped = bind(13, "prefrontal".into(), "prefrontal");
    let decision = handler.on_bind(&unscoped).await;
    assert!(format!("{decision:?}").contains("Accept"), "{decision:?}");
    assert!(handler.import_bound.lock().unwrap().contains_key(&13));
}
