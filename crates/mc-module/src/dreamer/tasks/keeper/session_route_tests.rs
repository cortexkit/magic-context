use super::*;
use crate::child_scopes::{tests::Recorder, ChildScopes};
use crate::transport::{Handler, SubcRunnerClient};
use cortexkit_role_llm_runner::send::SendRequest;
use cortexkit_role_tool_provider::catalog::{CatalogRequest, SystemTextItem};
use cortexkit_role_tool_provider::ops::TOOL_CATALOG;
use futures_util::future::BoxFuture;
use subc_client_rs::{ModuleHandler, RouteBindRequest, RouteHandle};
use subc_daemon::ProjectRootId;
use subc_protocol::scope::ScopeStamp;
use subc_protocol::tool_call::ToolCallRequest;
use subc_protocol::{BindIdentity, Principal, RouteTarget};

#[tokio::test]
async fn keeper_mirror_serves_model_runner_catalog_and_tool_calls() {
    let scratch = tempfile::tempdir().unwrap();
    let root = ProjectRootId::from_path(scratch.path()).unwrap();
    let pass = pass(root.as_path(), false).await;
    let db = store(root.as_path());
    memory(&db, 1, "project", &pass.project, "Keep the current rules.");
    let plan = reserve(&db, "route-test", &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);

    let sample: Value = serde_json::from_str(include_str!(
        "../../../../testdata/mc-attribution-samples-v1/read-page.json"
    ))
    .unwrap();
    let dreamer = &sample["response"]["result"]["facts"][1]["subject"];
    let mut client = client(&["p/a"], &[Ends::Reply("done")]);
    client.runner_identity = Some((
        dreamer["runner"].as_str().unwrap().into(),
        dreamer["harness"].as_str().unwrap().into(),
    ));
    client.plans = vec!["broca"];
    client.before_child_send = Some(fetch_and_call);
    let end = run_session(&client, db, pass.clone(), plan.key, "aft", options())
        .await
        .unwrap();
    assert!(end.started);
    end.result.unwrap().unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    let child = &sends[0].0;
    assert_eq!(child.session.session, "mc-dream:keeper-route-test-0:0.0");
    assert_eq!(child.project_root.as_deref(), pass.mirror.root().to_str());
    assert_ne!(child.project_root.as_deref(), pass.folder.to_str());
}

async fn mint(scopes: &ChildScopes, recorder: &Recorder, workdir: &str) -> ScopeStamp {
    let selector = scopes.for_child(workdir).await.unwrap();
    let published = recorder.syncs.lock().unwrap();
    let record = published
        .last()
        .unwrap()
        .1
        .iter()
        .find(|record| record.scope_ref == selector.scope_ref)
        .unwrap();
    assert_eq!(selector.scope_epoch, Some(record.scope_epoch));
    // The daemon canonicalizes the published folder at sync and puts it on the bind stamp.
    let root = ProjectRootId::from_path_allowing_missing(record.workdir.as_ref().unwrap()).unwrap();
    ScopeStamp::new(
        selector.owner,
        record.scope_ref.clone(),
        record.scope_epoch,
        record.kind,
    )
    .with_workdir(Some(root.as_path().to_str().unwrap().to_owned()))
    .with_project_id(record.project_id.clone())
}

fn fetch_and_call<'a>(child: &'a Child, send: &'a SendRequest) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        let scopes = Arc::new(ChildScopes::new(crate::MODULE_ID));
        let recorder = Arc::new(Recorder::default());
        scopes.set_publisher(recorder.clone());
        let root = child.project_root.as_deref().unwrap();
        let scope = mint(&scopes, &recorder, root).await;
        assert_eq!(scope.workdir.as_deref(), Some(root));
        let other_root = Path::new(root).parent().unwrap().to_str().unwrap();
        let other_scope = mint(&scopes, &recorder, other_root).await;
        let foreign = ChildScopes::new("other-module");
        let foreign_recorder = Arc::new(Recorder::default());
        foreign.set_publisher(foreign_recorder.clone());
        let foreign_scope = mint(&foreign, &foreign_recorder, root).await;
        let handler = Handler::new(crate::module::Module::new(
            SubcRunnerClient::new("unused-connection-file".into(), scopes),
            crate::pass::Settings::default(),
            None,
            None,
        ));

        let plan = send.plan.as_ref().unwrap();
        assert!(!plan.contains_key("compaction_item"));
        assert_eq!(plan["step_transform_items"], json!([]));
        let preset = crate::catalog::Preset::Dreamer.as_str();
        let args = CatalogRequest::default()
            .with_preset(preset)
            .with_composition(plan["composition"].as_object().unwrap().clone())
            .with_system_text(
                serde_json::from_value::<SystemTextItem>(plan["system_text_items"][0].clone())
                    .unwrap(),
            );
        let mut catalog = ToolCallRequest::new(TOOL_CATALOG, serde_json::to_value(args).unwrap());
        catalog.preset = Some(preset.into());
        let catalog = serde_json::to_vec(&catalog).unwrap();
        let mut tool = ToolCallRequest::new(
            "git_read",
            json!({"checkout":"main","command":"log","options":["--oneline"]}),
        );
        tool.preset = Some(preset.into());
        let tool = serde_json::to_vec(&tool).unwrap();

        // A tool-only provider gets the `runner` harness and the original session ID.
        let mut bind = RouteBindRequest::new(
            RouteHandle::detached(7, 1),
            RouteTarget::ToolProvider {
                module_id: crate::MODULE_ID.into(),
            },
            BindIdentity::new("runner", child.session.session.clone()),
        );
        bind.principal = Some(Principal::Reserved {
            module_id: child.session.runner.clone(),
        });
        bind.scope = Some(scope);
        bind.role_versions = Some(BTreeMap::from([("tool-provider".into(), "v1".into())]));

        let mut native = bind.clone();
        native.identity.harness.clone_from(&child.session.harness);
        handler.on_bind(&native).await;
        assert!(handler.dispatch(7, &catalog).await.is_ok());
        handler.on_bind(&bind).await;
        let reply = handler.dispatch(7, &catalog).await.unwrap();
        let reply: Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(
            reply["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["name"].as_str().unwrap())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "git_read",
                "history_read",
                "history_search",
                "memory_search",
                "submit"
            ])
        );
        let result = handler.dispatch(7, &tool).await.unwrap();
        let result: Value = serde_json::from_slice(&result).unwrap();
        assert_ne!(result["is_error"], true, "{result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("main evidence"),
            "{result}"
        );

        bind.role_versions = None;
        handler.on_bind(&bind).await;
        assert!(handler.dispatch(7, &catalog).await.is_ok());
        assert!(handler.dispatch(7, &tool).await.is_err());
        bind.role_versions = Some(BTreeMap::from([("tool-provider".into(), "v1".into())]));
        let mut wrong_session = bind.clone();
        wrong_session.identity.session.push_str("-other");
        let mut wrong_folder = bind.clone();
        wrong_folder.scope = Some(other_scope);
        let mut wrong_owner = bind.clone();
        wrong_owner.scope = Some(foreign_scope);
        let mut wrong_harness = bind.clone();
        wrong_harness.identity.harness = "another-harness".into();
        let mut wrong_runner = bind.clone();
        wrong_runner.principal = Some(Principal::Reserved {
            module_id: "thalamus-harness".into(),
        });
        for (case, mismatch) in [
            ("session ID", wrong_session),
            ("workdir", wrong_folder),
            ("scope owner", wrong_owner),
            ("harness", wrong_harness),
            ("attested runner", wrong_runner),
        ] {
            handler.on_bind(&mismatch).await;
            let refusal = handler.dispatch(7, &catalog).await.expect_err(case);
            assert_eq!(refusal.code, "invalid_request", "{refusal:?}");
            assert_eq!(refusal.detail.unwrap()["field"], "composition");
            assert!(handler.dispatch(7, &tool).await.is_err(), "{case}");
        }
    })
}
