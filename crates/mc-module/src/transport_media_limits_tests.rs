use super::*;

#[tokio::test]
async fn media_limits_published_ride_is_served_on_the_compaction_route() {
    let handler = Handler::new(Module::new(
        SubcRunnerClient::new(
            PathBuf::from("unused-media-limits-connection"),
            Arc::new(ChildScopes::new("media-limits")),
        ),
        crate::pass::Settings::default(),
        None,
        None,
    ));
    let route = Route {
        session: SessionRef::new("test", "mock", "media-limits"),
        project: None,
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let mut setup: Value = serde_json::from_slice(include_bytes!(
        "../testdata/compaction-0.5.4/setup-media-count-request.json"
    ))
    .unwrap();
    // The sample's runner does not know ck-mc's preset names.
    setup["params"]["preset"] = json!("worker");
    handler
        .compaction(&route, &serde_json::to_vec(&setup).unwrap(), None)
        .await
        .unwrap();
    let answer = handler
        .compaction(
            &route,
            include_bytes!("../testdata/compaction-0.5.4/ride-media-over-limit-request.json"),
            None,
        )
        .await
        .unwrap();
    let expected: Value = serde_json::from_slice(include_bytes!(
        "../testdata/compaction-0.5.4/ride-media-over-limit-answer.json"
    ))
    .unwrap();
    assert_eq!(answer, expected);

    let describe = step_describe();
    assert!(describe["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|claim| claim == cortexkit_role_compaction::COMPACTION_MEDIA_LIMITS_PROVIDES));
}
