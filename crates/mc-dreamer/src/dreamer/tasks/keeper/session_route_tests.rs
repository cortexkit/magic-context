use super::*;
pub async fn keeper_mirror_serves_model_runner_catalog_and_tool_calls(
    root: &std::path::Path,
    fetch_and_call: for<'a> fn(
        &'a crate::client::Child,
        &'a cortexkit_role_llm_runner::send::SendRequest,
    ) -> futures_util::future::BoxFuture<'a, ()>,
    install: fn(&mut Client),
) {
    let pass = pass(root, false).await;
    let db = store(root);
    memory(&db, 1, "project", &pass.project, "Keep the current rules.");
    let plan = reserve(&db, "route-test", &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);

    let sample: Value = serde_json::from_str(include_str!(
        "../../../../../mc-module/testdata/mc-attribution-samples-v1/read-page.json"
    ))
    .unwrap();
    let dreamer = &sample["response"]["result"]["facts"][1]["subject"];
    let mut client = client(&["p/a"], &[Ends::Reply("done")]).with_transport(install);
    client.runner_identity = Some((
        dreamer["runner"].as_str().unwrap().into(),
        dreamer["harness"].as_str().unwrap().into(),
    ));
    client.plans = vec!["broca"];
    client.before_child_send = Some(fetch_and_call);
    let end = run_session(&client, db, pass.clone(), plan.key, &AFT, options())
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
