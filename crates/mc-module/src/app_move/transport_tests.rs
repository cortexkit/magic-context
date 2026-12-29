use super::*;

#[tokio::test]
async fn app_move_admission_is_local_classic_and_lives_only_on_its_own_route() {
    let ProviderRole::InternalService {
        operations,
        agent_facing,
        ..
    } = provider()
    else {
        panic!("the installer must have an internal service");
    };
    assert!(!agent_facing);
    assert!(operations.iter().any(|op| op == "app_move.settings"));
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
    let bind = |principal, mode| {
        let mut request = RouteBindRequest::new(
            RouteHandle::detached(12, 1),
            RouteTarget::InternalService {
                module_id: crate::MODULE_ID.into(),
                service_id: crate::app_move::SERVICE_ID.into(),
            },
            BindIdentity::new("ck", "offline-move"),
        );
        request.principal = principal;
        request.call_mode = mode;
        request
    };
    for request in [
        bind(Some(Principal::Unverified), CallMode::Classic),
        bind(
            Some(Principal::Reserved {
                module_id: "callosum".into(),
            }),
            CallMode::Classic,
        ),
        bind(Some(Principal::Direct), CallMode::Flow),
    ] {
        assert!(format!("{:?}", handler.on_bind(&request).await).contains("caller_forbidden"));
        assert!(!handler.app_move.is_bound(12));
    }
    let local = bind(Some(Principal::Direct), CallMode::Classic);
    assert!(format!("{:?}", handler.on_bind(&local).await).contains("Accept"));
    assert!(handler.app_move.is_bound(12));
    handler.on_route_gone(&local.handle).await;
    assert!(!handler.app_move.is_bound(12));
}
