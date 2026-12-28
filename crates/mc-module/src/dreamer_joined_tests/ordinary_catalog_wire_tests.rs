use cortexkit_role_llm_runner::send::SendRequest;
use cortexkit_role_tool_provider::catalog::CatalogRequest;
use mc_ports::child_scopes::ChildScopes;
use mc_ports::client::Child;
use serde_json::json;
use std::collections::BTreeMap;

#[tokio::test]
async fn ordinary_dreamer_catalog_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let workdir = subc_daemon::ProjectRootId::from_path(dir.path()).unwrap();
    mc_dreamer::dreamer::run::tests::ordinary_dreamer_catalog_is_silent(
        workdir.as_path(),
        fetch_ordinary_catalog,
        super::with_transport,
    )
    .await;
}

fn fetch_ordinary_catalog<'a>(
    child: &'a Child,
    send: &'a SendRequest,
) -> futures_util::future::BoxFuture<'a, ()> {
    use crate::child_scopes::tests::Recorder;
    use crate::transport::{Handler, SubcRunnerClient};
    use cortexkit_role_tool_provider::catalog::SystemTextItem;
    use cortexkit_role_tool_provider::ops::TOOL_CATALOG;
    use subc_client_rs::{ModuleHandler, RouteBindRequest, RouteHandle};
    use subc_protocol::tool_call::ToolCallRequest;
    use subc_protocol::{BindIdentity, Principal, RouteTarget};

    Box::pin(async move {
        let scopes = std::sync::Arc::new(ChildScopes::new(crate::MODULE_ID));
        let recorder = std::sync::Arc::new(Recorder::default());
        scopes.set_publisher(recorder.clone());
        let scope = recorder
            .mint_stamp(&scopes, child.project_root.as_deref().unwrap())
            .await;
        let handler = Handler::new(crate::module::Module::new(
            SubcRunnerClient::new("unused-connection-file".into(), scopes),
            crate::pass::Settings::default(),
            None,
            None,
        ));
        let plan = send.plan.as_ref().unwrap();
        let preset = crate::catalog::Preset::Dreamer.as_str();
        let args = CatalogRequest::default()
            .with_preset(preset)
            .with_composition(plan["composition"].as_object().unwrap().clone())
            .with_system_text(
                serde_json::from_value::<SystemTextItem>(plan["system_text_items"][0].clone())
                    .unwrap(),
            );
        let mut call = ToolCallRequest::new(TOOL_CATALOG, serde_json::to_value(args).unwrap());
        call.preset = Some(preset.into());
        let call = serde_json::to_vec(&call).unwrap();
        let mut bind = RouteBindRequest::new(
            RouteHandle::detached(7, 1),
            RouteTarget::ToolProvider {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("runner", child.session.session.clone()),
        );
        bind.scope = Some(scope);
        bind.principal = Some(Principal::Reserved {
            module_id: child.session.runner.clone(),
        });
        for roles in [
            Some(BTreeMap::from([("tool-provider".into(), "v1".into())])),
            None,
        ] {
            bind.role_versions = roles;
            handler.on_bind(&bind).await;
            let (reply, logs) = crate::test_log::logged_async(handler.dispatch(7, &call)).await;
            let reply: serde_json::Value = serde_json::from_slice(&reply.unwrap()).unwrap();
            assert_eq!(reply["tools"], json!([]));
            assert!(logs.is_empty(), "{logs}");
        }
    })
}
