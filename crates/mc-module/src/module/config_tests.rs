use super::*;
use cortexkit_role_compaction::rules::{EditCost, ProviderRules, SignedParts};
use cortexkit_role_compaction::setup::ModelRef;

#[cfg(feature = "managed-settings")]
#[test]
fn managed_setup_in_an_unregistered_folder_uses_only_the_user_view() {
    use subc_client_rs::config::{ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join(".cortexkit")).unwrap();
    std::fs::write(
        root.join(".cortexkit/magic-context.jsonc"),
        r#"{"execute_threshold_percentage":90}"#,
    )
    .unwrap();
    let loader =
        crate::config::Loader::with_user_path(root.join("user.jsonc")).managed_offline(root);
    let user = serde_json::json!({"execute_threshold_percentage":{"default":70}});
    loader
        .config_apply(&ConfigView::new(
            1,
            user.clone(),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        ))
        .unwrap();
    let mut project = ConfigView::new(
        0,
        user,
        Default::default(),
        vec![ConfigLayerSnapshot::file(
            crate::MODULE_ID,
            ConfigLayer::Project,
            root.join(".cortexkit/magic-context.jsonc")
                .to_string_lossy(),
            Some(br#"{"execute_threshold_percentage":{"default":85}}"#.to_vec()),
        )],
        ConfigStatus::Unstamped,
    );
    project.project_id = Some("pj-registered".to_owned());
    loader.config_apply(&project).unwrap();
    let config = Config::Files(loader);
    let mut route = Route {
        session: SessionRef::new("runner", "test", "folder-config"),
        project: None,
        workdir: Some(root.to_string_lossy().into_owned()),
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    assert_eq!(
        route_settings(&config, &route, "test/model", 100_000).execute_threshold_percentage,
        70.0
    );
    route.project = Some(crate::route::Project {
        id: "pj-registered".to_owned(),
        root: root.to_string_lossy().into_owned(),
    });
    assert_eq!(
        route_settings(&config, &route, "test/model", 100_000).execute_threshold_percentage,
        85.0
    );
}

#[test]
fn folder_only_setup_and_first_tool_match_later_passes() {
    let root = std::env::temp_dir().join(format!("ck-mc-folder-config-{}", std::process::id()));
    std::fs::create_dir_all(root.join(".cortexkit")).unwrap();
    std::fs::write(root.join("user.jsonc"), "{}").unwrap();
    std::fs::write(root.join(".cortexkit/magic-context.jsonc"), r#"{"execute_threshold_percentage":85,"history_budget_percentage":0.2,"memory":{"injection_budget_tokens":5000}}"#).unwrap();
    let config = Config::Files(crate::config::Loader::with_user_path(
        root.join("user.jsonc"),
    ));
    let route = Route {
        session: SessionRef::new("runner", "test", "folder-config"),
        project: None,
        workdir: Some(root.to_string_lossy().into_owned()),
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    let request = SetupRequest::new(
        "config-test",
        ModelRef::new("test", "model"),
        200_000,
        32_000,
        ProviderRules::new(SignedParts::None, EditCost::Suffix),
        Vec::new(),
        0,
    );
    let session = Session::new(&route, &request, preset::Features::NONE, None);
    let (folder, model, usable) = session.config_inputs();
    let later = config.resolve_for_project(folder, session.config_project_id(), &model, usable);
    let setup = route_settings(&config, &route, &model, usable);
    let first_tool = route_settings(&config, &route, "", 0);
    assert_eq!(later.execute_threshold_percentage, 85.0);
    assert_eq!(
        setup.execute_threshold_percentage,
        later.execute_threshold_percentage
    );
    assert_eq!(
        setup.history_budget_percentage,
        later.history_budget_percentage
    );
    assert_eq!(first_tool.memory_budget_tokens, later.memory_budget_tokens);
    std::fs::remove_dir_all(root).unwrap();
}
