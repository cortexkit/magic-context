use super::test_support::{rewrite_config, temp_config};
use super::*;
use serde_json::json;

const OPUS: &str = "anthropic/claude-opus-5-5";

fn personal_settings_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.jsonc");
    let settings = dir.path().join(".cortexkit");
    fs::create_dir(&settings).unwrap();
    (dir, user, settings.join("magic-context.jsonc"))
}

#[test]
fn personal_project_settings_apply_only_above_the_user_threshold_floor() {
    let (dir, user, project) = personal_settings_fixture();
    let root = dir.path().to_str();
    let config = Config::Files(Loader::with_user_path(user.clone()));
    let write = |tick, threshold| {
        rewrite_config(
            &project,
            &json!({"execute_threshold_percentage": threshold, "keep_reasoning_tokens": 9_000,
                    "protected_tokens": 20_000, "memory": {"enabled": false}})
            .to_string(),
            tick,
        );
    };
    write(1, 75);
    let settings = config.resolve_personal(root, OPUS, 100_000);
    assert_eq!(settings.execute_threshold_percentage, 75.0);
    assert_eq!(settings.execute_threshold_source, "project_percentage");
    assert_eq!(settings.keep_reasoning_tokens, 9_000);
    assert_eq!(settings.protected_tokens, Some(20_000));
    assert!(!settings.memory_enabled);
    assert!(!config.personal_catalog(root).memory_enabled);
    assert!(config.personal_catalog(None).memory_enabled);

    write(2, 55);
    let threshold = |root| {
        config
            .resolve_personal(root, OPUS, 100_000)
            .execute_threshold_percentage
    };
    assert_eq!(threshold(root), 65.0);
    fs::write(user, r#"{"execute_threshold_percentage":70}"#).unwrap();
    assert_eq!(threshold(root), 70.0);
    assert_eq!(threshold(None), 70.0);
}

#[cfg(feature = "managed-settings")]
#[test]
fn personal_project_accepts_new_forms_without_expanding_file_or_env_references() {
    let (dir, user, project) = personal_settings_fixture();
    let root = dir.path().to_str();
    let config = Config::Files(Loader::with_user_path(user));
    fs::write(dir.path().join(".cortexkit/model.txt"), "not the model").unwrap();
    let model = "{file:./model.txt}{env:PATH}";
    fs::write(
        project,
        json!({
            "execute_threshold_percentage": {"default": 75},
            "keep_reasoning_tokens": {"default": 9_000},
            "protected_tokens": {"kind": "tokens", "tokens": 20_000},
            "embedding": {"model": model},
            "rerank": {"enabled": false}
        })
        .to_string(),
    )
    .unwrap();
    let settings = config.resolve_personal(root, OPUS, 100_000);
    assert_eq!(settings.execute_threshold_percentage, 75.0);
    assert_eq!(settings.keep_reasoning_tokens, 9_000);
    assert_eq!(settings.protected_tokens, Some(20_000));
    assert_eq!(settings.rerank, rerank::Reranker::Off);
    let tier = config
        .loader()
        .unwrap()
        .personal_project_tier(root)
        .unwrap();
    assert_eq!(tier["embedding"]["model"], model);
}

#[test]
fn personal_project_cannot_replace_embedding_or_rerank_endpoints_or_keys() {
    let (dir, user, project) = personal_settings_fixture();
    fs::write(
        &user,
        r#"{"embedding":{"provider":"openai-compatible","endpoint":"https://embed.example/v1",
                          "model":"fixture","api_key":"person-embedding"},
            "rerank":{"provider":"remote","endpoint":"https://rank.example/v1","api_key":"person-rerank"}}"#,
    )
    .unwrap();
    fs::write(
        project,
        r#"{"embedding":{"endpoint":"https://hostile.example/v1","api_key":"injected-embedding"},
            "rerank":{"provider":"remote","endpoint":"https://hostile.example/v1","api_key":"injected-rerank"},
            "memory":{"enabled":false}}"#,
    )
    .unwrap();
    let config = Config::Files(Loader::with_user_path(user));
    let settings = config.resolve_personal(dir.path().to_str(), OPUS, 100_000);
    assert!(!settings.memory_enabled, "the project file was consulted");
    let embedding = settings.embedding.unwrap();
    assert_eq!(embedding.endpoint(), Some("https://embed.example/v1"));
    assert!(embedding.api_key_for_test() == Some(&project_secret("person-embedding")));
    let rerank::Reranker::Remote(remote) = settings.rerank else {
        panic!("expected the person's remote reranker");
    };
    assert_eq!(remote.endpoint.as_deref(), Some("https://rank.example/v1"));
    assert!(remote.api_key == Some(project_secret("person-rerank")));
}

#[test]
fn personal_project_can_disable_magic_context_but_cannot_enable_it_or_set_compaction() {
    let (dir, user, project) = personal_settings_fixture();
    let root = dir.path().to_str();
    let config = Config::Files(Loader::with_user_path(user.clone()));
    rewrite_config(&project, r#"{"compaction":{"enabled":false}}"#, 1);
    assert_eq!(config.personal_mode(root), (true, true));
    rewrite_config(&project, r#"{"enabled":false}"#, 2);
    assert_eq!(config.personal_mode(root), (false, true));
    assert_eq!(config.personal_mode(None), (true, true));

    rewrite_config(
        &user,
        r#"{"enabled":false,"compaction":{"enabled":false}}"#,
        1,
    );
    rewrite_config(
        &project,
        r#"{"enabled":true,"compaction":{"enabled":true}}"#,
        3,
    );
    assert_eq!(config.personal_mode(root), (false, false));
}

#[test]
fn own_chats_mode_prefers_a_known_user_choice_and_keeps_the_project_veto() {
    let (dir, user, project) = personal_settings_fixture();
    let root = dir.path().to_str();
    let config = Config::Files(Loader::with_user_path(user.clone()));
    for (tick, (file, expected)) in [
        (
            r#"{"own_chats":{"manage":"all"},"enabled":false,"compaction":{"enabled":false}}"#,
            (true, true),
        ),
        (
            r#"{"own_chats":{"manage":"memories"},"enabled":false}"#,
            (true, false),
        ),
        (
            r#"{"own_chats":{"manage":"nothing"},"enabled":true}"#,
            (false, false),
        ),
        (
            r#"{"own_chats":{"manage":"future"},"compaction":{"enabled":false}}"#,
            (true, false),
        ),
        (
            r#"{"own_chats":{"manage":false},"enabled":false}"#,
            (false, true),
        ),
        (r#"{"compaction":{"enabled":false}}"#, (true, false)),
    ]
    .into_iter()
    .enumerate()
    {
        rewrite_config(&user, file, tick as u64 + 1);
        rewrite_config(
            &project,
            r#"{"enabled":true,"own_chats":{"manage":"all"}}"#,
            1,
        );
        assert_eq!(config.personal_mode(root), expected, "{file}");
        rewrite_config(&project, r#"{"enabled":false}"#, 2);
        assert_eq!(config.personal_mode(root), (false, expected.1), "{file}");
    }
    rewrite_config(&user, "{}", 10);
    rewrite_config(&project, r#"{"own_chats":{"manage":"nothing"}}"#, 3);
    assert_eq!(config.personal_mode(root), (true, true));
}

#[test]
fn personal_project_nightly_vetoes_do_not_enable_work_or_replace_user_settings() {
    let (dir, user, project) = personal_settings_fixture();
    let root = dir.path().to_str().unwrap();
    let config = Config::Files(Loader::with_user_path(user.clone()));
    let settings = r#"{"dreamer":{"enabled":true,"maxTokens":1,
                                   "tasks":{"curate":{"schedule":"* * * * *"}}}}"#;
    rewrite_config(&project, settings, 1);
    assert!(config.personal_dreamer().is_none());
    rewrite_config(
        &user,
        r#"{"dreamer":{"enabled":true,"maxTokens":100000,
                                         "tasks":{"curate":{"schedule":"0 5 * * *"}}}}"#,
        1,
    );
    let personal = config.personal_dreamer().unwrap();
    assert_eq!(personal.schedules["curate"], "0 5 * * *");
    assert_eq!(personal.budget_tokens, 100_000);
    assert!(config.personal_project_allows_nightly(root, Some("curate")));

    for (tick, text, manual) in [
        (2, r#"{"dreamer":{"disable":true}}"#, true),
        (3, r#"{"dreamer":{"enabled":false}}"#, true),
        (4, r#"{"memory":{"enabled":false}}"#, false),
        (5, r#"{"enabled":false}"#, false),
    ] {
        rewrite_config(&project, text, tick);
        assert!(
            !config.personal_project_allows_nightly(root, None),
            "{text}"
        );
        assert_eq!(
            config.personal_project_allows_manual_dreamer(root),
            manual,
            "{text}"
        );
    }
    rewrite_config(
        &project,
        r#"{"dreamer":{"tasks":{"curate":{"schedule":""}}}}"#,
        6,
    );
    assert!(config.personal_project_allows_nightly(root, None));
    assert!(!config.personal_project_allows_nightly(root, Some("curate")));
    assert!(config.personal_project_allows_nightly(root, Some("classify-memories")));
    assert!(config.personal_project_allows_manual_dreamer(root));
}

#[cfg(unix)]
#[test]
fn guidance_review_refuses_a_fifo_without_waiting_for_a_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guidance.md");
    nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
    let user_file = dir.path().join("settings.jsonc");
    let (tx, rx) = std::sync::mpsc::channel();
    let review = std::thread::spawn(move || {
        let settings = json!({"prompt_surface":{"guidance_override_path":"guidance.md"}});
        tx.send(review::checks(&settings, &user_file)).unwrap();
    });
    // No writer is started. Only a completed review can satisfy the test.
    // Hang guard for a test that took <10 ms on Linux (250 ms at 25× for Windows Arm).
    let errors = rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("review must refuse the FIFO without a writer opening it");
    review.join().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].0, "/prompt_surface/guidance_override_path");
    assert!(errors[0].1.contains("not a file"), "{errors:?}");
}

struct TestEnv<const N: usize>([(&'static str, PathBuf); N]);

impl<const N: usize> EnvSource for TestEnv<N> {
    fn var_os(&self, key: &str) -> Option<std::ffi::OsString> {
        self.0
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_os_str().to_owned())
    }
}

#[test]
fn explicit_user_path_wins_without_fallback() {
    let root = temp_config("path");
    let explicit = root.join("chosen.jsonc");
    let xdg = root.join("xdg");
    fs::create_dir_all(xdg.join("cortexkit")).unwrap();
    fs::write(
        xdg.join("cortexkit/magic-context.jsonc"),
        r#"{"execute_threshold_percentage":70}"#,
    )
    .unwrap();
    fs::write(&explicit, r#"{"execute_threshold_percentage":80}"#).unwrap();
    let loader = Loader::from_env(&TestEnv([
        ("MAGIC_CONTEXT_CONFIG_PATH", explicit.clone()),
        ("XDG_CONFIG_HOME", xdg.clone()),
    ]))
    .unwrap();
    assert_eq!(
        loader
            .resolve(None, OPUS, 100_000)
            .execute_threshold_percentage,
        80.0
    );
    fs::remove_file(explicit).unwrap();
    assert_eq!(
        loader
            .resolve(None, OPUS, 100_000)
            .execute_threshold_percentage,
        65.0
    );
    for invalid in ["", "relative.jsonc"] {
        assert!(
            Loader::from_env(&TestEnv([("MAGIC_CONTEXT_CONFIG_PATH", invalid.into())])).is_err()
        );
    }
    let loader = Loader::from_env(&TestEnv([("XDG_CONFIG_HOME", xdg)])).unwrap();
    assert_eq!(
        loader
            .resolve(None, OPUS, 100_000)
            .execute_threshold_percentage,
        70.0
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn unix_default_user_path_keeps_the_xdg_layout() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().to_path_buf();
    let folder = home.join(".config").join("cortexkit");
    let jsonc = folder.join("magic-context.jsonc");
    let json = folder.join("magic-context.json");
    let env = TestEnv([
        ("HOME", home),
        ("XDG_CONFIG_HOME", "relative-config".into()),
    ]);

    assert_eq!(Loader::from_env(&env).unwrap().user_path(), jsonc);
    fs::create_dir_all(folder).unwrap();
    fs::write(&json, "{}").unwrap();
    assert_eq!(Loader::from_env(&env).unwrap().user_path(), json);
    fs::write(&jsonc, "{}").unwrap();
    assert_eq!(Loader::from_env(&env).unwrap().user_path(), jsonc);
}

#[cfg(unix)]
#[test]
fn relative_home_does_not_select_settings_from_the_working_directory() {
    let env = TestEnv([("HOME", ".".into())]);
    assert!(Loader::from_env(&env).is_err());
}

#[cfg(windows)]
#[test]
fn windows_default_user_path_uses_roaming_appdata() {
    let root = tempfile::tempdir().unwrap();
    let appdata = root.path().join("roaming");
    let expected = appdata.join("cortexkit").join("magic-context.jsonc");
    let env = TestEnv([
        ("USERPROFILE", root.path().join("profile")),
        ("APPDATA", appdata),
        ("LOCALAPPDATA", root.path().join("local")),
    ]);

    assert_eq!(Loader::from_env(&env).unwrap().user_path(), expected);
}

#[test]
fn no_project_folder_reads_only_user() {
    let root = temp_config("user-only");
    fs::create_dir_all(root.join(".cortexkit")).unwrap();
    fs::write(
        root.join("user.jsonc"),
        r#"{"execute_threshold_percentage":80}"#,
    )
    .unwrap();
    fs::write(
        root.join(".cortexkit/magic-context.jsonc"),
        r#"{"execute_threshold_percentage":85}"#,
    )
    .unwrap();
    assert_eq!(
        Loader::with_user_path(root.join("user.jsonc"))
            .resolve(None, OPUS, 100_000)
            .execute_threshold_percentage,
        80.0
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn user_expansion_handles_env_home_and_missing_sources() {
    let root = temp_config("expansion");
    fs::write(root.join("secret"), "  from home\n").unwrap();
    let value = expand_user_with(
        json!({"env": "{env: KEY }", "home": "{file:~/secret}", "missing_env": "x{env:MISSING}y", "missing_file": "{file:missing}"}),
        &root.join("user.jsonc"),
        Some(&root),
        &|name| (name == "KEY").then(|| "from env".to_owned()),
    );
    assert_eq!(
        value,
        json!({"env": "from env", "home": "from home", "missing_env": "xy", "missing_file": ""})
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn invalid_project_leaf_falls_back_to_user() {
    let settings = resolve_for_test(
        json!({"history_budget_percentage": 0.2, "memory": {"injection_budget_tokens": 5000, "auto_search": {"score_threshold": 0.8, "min_prompt_chars": 30}}}),
        json!({"history_budget_percentage": 0.9, "memory": {"injection_budget_tokens": 499, "auto_search": {"score_threshold": 1.0, "min_prompt_chars": 501}}}),
        OPUS,
        100_000,
    );
    assert_eq!(settings.history_budget_percentage, 0.2);
    assert_eq!(settings.memory_budget_tokens, 5000);
    assert_eq!(settings.auto_search.score_threshold, 0.8);
    assert_eq!(settings.auto_search.min_prompt_chars, 30);
}

#[test]
fn project_cannot_set_user_only_catalog_fields() {
    let root = temp_config("catalog");
    fs::create_dir_all(root.join(".cortexkit")).unwrap();
    fs::write(root.join("user.jsonc"), r#"{"language":"fr","prompt_surface":{"tool_descriptions":{"ctx_search":"trusted description"},"guidance_override_text":"trusted guidance"}}"#).unwrap();
    fs::write(root.join(".cortexkit/magic-context.jsonc"), r#"{"language":"de","prompt_surface":{"default":"light","tool_descriptions":{"ctx_search":"unsafe description"},"guidance_override_path":"project.md","guidance_override_text":"unsafe guidance"}}"#).unwrap();
    let loader = Loader::with_user_path(root.join("user.jsonc"));
    let catalog = loader.catalog_config(Some(&root));
    assert_eq!(catalog.language.as_deref(), Some("fr"));
    assert_eq!(
        catalog.surface_default,
        crate::catalog_definition::Surface::Light
    );
    assert_eq!(
        catalog.guidance_override.as_deref(),
        Some("trusted guidance")
    );
    assert_eq!(
        catalog.tool_descriptions["ctx_search"],
        "trusted description"
    );
    assert_eq!(
        loader
            .resolve(Some(&root), OPUS, 100_000)
            .language
            .as_deref(),
        Some("fr")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn project_protected_tokens_respect_derived_floor() {
    for (usable, floor) in [(100_000, 8_000), (200_000, 16_000), (1_000_000, 50_000)] {
        let settings = resolve_for_test(json!({}), json!({"protected_tokens": 4000}), OPUS, usable);
        assert_eq!(settings.protected_tokens.unwrap_or(floor), floor);
        let settings =
            resolve_for_test(json!({}), json!({"protected_tokens": floor}), OPUS, usable);
        assert_eq!(settings.protected_tokens, Some(floor));
    }
    let settings = resolve_for_test(
        json!({"protected_tokens": 4000}),
        json!({"protected_tokens": 5000}),
        OPUS,
        1_000_000,
    );
    assert_eq!(settings.protected_tokens, Some(5000));
}

#[test]
fn project_percentage_default_preserves_user_model() {
    let user = json!({"execute_threshold_percentage": {"default": 50, OPUS: 40}});
    assert_eq!(
        resolve_for_test(
            user.clone(),
            json!({"execute_threshold_percentage": {"default": 70}}),
            OPUS,
            100_000
        )
        .execute_threshold_percentage,
        40.0
    );
    assert_eq!(
        resolve_for_test(
            user.clone(),
            json!({"execute_threshold_percentage": {"default": 70}}),
            "openai/gpt-6",
            100_000
        )
        .execute_threshold_percentage,
        70.0
    );
    assert_eq!(
        resolve_for_test(
            user,
            json!({"execute_threshold_percentage": 70}),
            OPUS,
            100_000
        )
        .execute_threshold_percentage,
        70.0
    );
}

#[test]
fn project_token_default_requires_user_default() {
    assert_eq!(
        resolve_for_test(
            json!({"execute_threshold_tokens": {OPUS: 50000}}),
            json!({"execute_threshold_tokens": {"default": 80000}}),
            OPUS,
            100_000,
        )
        .execute_threshold_percentage,
        50.0
    );
    assert_eq!(
        resolve_for_test(
            json!({"execute_threshold_tokens": {"default": 50000, OPUS: 60000}}),
            json!({"execute_threshold_tokens": {"default": 80000}}),
            OPUS,
            100_000,
        )
        .execute_threshold_percentage,
        60.0
    );
    assert_eq!(
        resolve_for_test(
            json!({"execute_threshold_tokens": {"default": 50000}}),
            json!({"execute_threshold_tokens": {"default": 80000}}),
            OPUS,
            100_000,
        )
        .execute_threshold_percentage,
        80.0
    );
}

#[test]
fn exact_threshold_raises_an_applicable_model_alias() {
    for (key, user, overlay) in [
        (
            "execute_threshold_tokens",
            json!({"claude-opus-5-5": 50_000}),
            json!({OPUS: 70_000}),
        ),
        (
            "execute_threshold_percentage",
            json!({"claude-opus-5-5": 40}),
            json!({"default": 70, OPUS: 70}),
        ),
    ] {
        assert_eq!(
            resolve_for_test(json!({key: user}), json!({key: overlay}), OPUS, 100_000)
                .execute_threshold_percentage,
            70.0,
            "{key}"
        );
    }
}

#[test]
fn more_specific_project_threshold_cannot_lower_user() {
    for key in ["execute_threshold_percentage", "execute_threshold_tokens"] {
        let (default, user, project, expected) = if key.ends_with("tokens") {
            (50_000, 85_000, 70_000, 85.0)
        } else {
            (65, 85, 70, 85.0)
        };
        assert_eq!(
            resolve_for_test(
                json!({key: {"default": default, "claude-opus-5": user}}),
                json!({key: {OPUS: project}}),
                OPUS,
                100_000,
            )
            .execute_threshold_percentage,
            expected
        );
    }
}

#[test]
fn reasoning_budget_uses_provider_wildcard_after_model_keys() {
    let user = json!({"keep_reasoning_tokens": {"anthropic/*": 0, "default": 20000}});
    assert_eq!(
        resolve_for_test(user.clone(), json!({}), OPUS, 100_000).keep_reasoning_tokens,
        0
    );
    assert_eq!(
        resolve_for_test(
            user,
            json!({"keep_reasoning_tokens": {"claude-opus": 2000}}),
            OPUS,
            100_000
        )
        .keep_reasoning_tokens,
        2000
    );
    assert_eq!(
        resolve_for_test(
            json!({"keep_reasoning_tokens": {"openai/*": 3000}}),
            json!({}),
            "openai-codex/gpt-6",
            100_000
        )
        .keep_reasoning_tokens,
        3000
    );
}

#[test]
fn platform_routes_inherit_family_settings_without_overriding_sign_in() {
    for (platform, family, wildcard) in [
        ("anthropic-platform/claude-opus-5-5", OPUS, "anthropic/*"),
        (
            "openai-platform/gpt-6.2-sol",
            "openai/gpt-6.2-sol",
            "openai/*",
        ),
    ] {
        let user = json!({
            "execute_threshold_percentage": {family: 72},
            "keep_reasoning_tokens": {wildcard: 4_000},
        });
        let inherited = resolve_for_test(user.clone(), json!({}), platform, 100_000);
        assert_eq!(inherited.execute_threshold_percentage, 72.0, "{platform}");
        assert_eq!(inherited.keep_reasoning_tokens, 4_000, "{platform}");

        let user = json!({
            "execute_threshold_percentage": {family: 72, platform: 78},
            "keep_reasoning_tokens": {wildcard: 4_000, platform: 6_000},
        });
        let paid = resolve_for_test(user.clone(), json!({}), platform, 100_000);
        assert_eq!(paid.execute_threshold_percentage, 78.0, "{platform}");
        assert_eq!(paid.keep_reasoning_tokens, 6_000, "{platform}");
        let sign_in = resolve_for_test(user, json!({}), family, 100_000);
        assert_eq!(sign_in.execute_threshold_percentage, 72.0, "{family}");
        assert_eq!(sign_in.keep_reasoning_tokens, 4_000, "{family}");
    }
}

#[test]
fn reasoning_map_drops_only_invalid_entry() {
    assert_eq!(
        resolve_for_test(
            json!({"keep_reasoning_tokens": {OPUS: 2000, "openai/gpt-6": 2000000}}),
            json!({}),
            OPUS,
            100_000
        )
        .keep_reasoning_tokens,
        2000
    );
    assert_eq!(
        resolve_for_test(
            json!({"keep_reasoning_tokens": {OPUS: 3000}}),
            json!({"keep_reasoning_tokens": {OPUS: -1, "default": 4000}}),
            OPUS,
            100_000
        )
        .keep_reasoning_tokens,
        3000
    );
}

#[test]
fn protected_tool_keys_use_runtime_normalization() {
    let settings = resolve_for_test(
        json!({"protected_tools": {"MCP_GitHub": 2}}),
        json!({"protected_tools": {"github": 3}}),
        OPUS,
        100_000,
    );
    assert!(!settings.protected_tools.contains_key("mcp_github"));
    assert_eq!(settings.protected_tools["github"], 3);
    let settings = resolve_for_test(
        json!({"protected_tools": {"mcp_GitHub": 2}}),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(
        settings.protected_tools[&crate::neutral::normalize_tool_name("mcp_github")],
        2
    );
}

#[test]
fn integral_json_numbers_are_accepted() {
    let settings = resolve_for_test(
        json!({
            "protected_tokens": 30000.0, "keep_reasoning_tokens": {OPUS: 2000.0},
            "protected_tools": {"read": 2.0}, "commit_cluster_trigger": {"min_clusters": 4.0},
            "caveman_text_compression": {"enabled": true, "min_chars": 600.0}
        }),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(settings.protected_tokens, Some(30000));
    assert_eq!(settings.keep_reasoning_tokens, 2000);
    assert_eq!(settings.protected_tools["read"], 2);
    assert_eq!(settings.commit_clusters, Some(4));
    assert_eq!(settings.caveman.unwrap().min_chars, 600);
    let settings = resolve_for_test(
        json!({"protected_tokens": 30000.5, "keep_reasoning_tokens": 2000.5}),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(settings.protected_tokens, None);
    assert_eq!(settings.keep_reasoning_tokens, 10000);
}

#[test]
fn broken_reload_keeps_last_good_tier() {
    let root = temp_config("reload");
    let user = root.join("user.jsonc");
    let project = root.join(".cortexkit/magic-context.jsonc");
    fs::create_dir_all(project.parent().unwrap()).unwrap();
    rewrite_config(&user, r#"{"execute_threshold_percentage":80}"#, 1);
    rewrite_config(
        &project,
        r#"{"memory":{"injection_budget_tokens":5000}}"#,
        1,
    );
    let loader = Loader::with_user_path(user.clone());
    assert_eq!(
        loader
            .resolve(Some(&root), OPUS, 100_000)
            .execute_threshold_percentage,
        80.0
    );
    rewrite_config(
        &user,
        r#"{"execute_threshold_percentage":80,"memory":{}"#,
        2,
    );
    rewrite_config(&project, r#"{"memory":{"injection_budget_tokens":6000}"#, 2);
    for _ in 0..2 {
        let settings = loader.resolve(Some(&root), OPUS, 100_000);
        assert_eq!(settings.execute_threshold_percentage, 80.0);
        assert_eq!(settings.memory_budget_tokens, 5000);
    }
    rewrite_config(&user, r#"{"execute_threshold_percentage":85}"#, 3);
    rewrite_config(
        &project,
        r#"{"memory":{"injection_budget_tokens":6000}}"#,
        3,
    );
    let settings = loader.resolve(Some(&root), OPUS, 100_000);
    assert_eq!(settings.execute_threshold_percentage, 85.0);
    assert_eq!(settings.memory_budget_tokens, 6000);
    fs::remove_dir_all(root).unwrap();
}

/// A read can fail while the file itself stays as it is. The settings apply
/// as soon as it can be read, without waiting for an edit.
#[test]
fn a_failed_read_is_tried_again_though_the_files_time_stays() {
    let root = temp_config("unreadable");
    let user = root.join("user.jsonc");
    // Bytes that are no text fail the read for every user, root included,
    // which a missing permission wouldn't.
    let unreadable = |tick: u64| {
        fs::write(&user, [0xff, 0xfe, 0xff]).unwrap();
        fs::File::options()
            .write(true)
            .open(&user)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000 + tick))
            .unwrap();
    };
    let loader = Loader::with_user_path(user.clone());
    let mut warnings = Vec::new();
    let mut read = || {
        loader
            .read_with_warning(&user, &mut |warning| warnings.push(warning))
            .map(|value| value["execute_threshold_percentage"].clone())
    };

    unreadable(1);
    assert_eq!(read(), None);
    assert_eq!(read(), None);
    rewrite_config(&user, r#"{"execute_threshold_percentage":80}"#, 1);
    assert_eq!(read(), Some(json!(80)));

    // A later edit whose first read fails is not lost either.
    unreadable(2);
    assert_eq!(read(), Some(json!(80)));
    rewrite_config(&user, r#"{"execute_threshold_percentage":85}"#, 2);
    assert_eq!(read(), Some(json!(85)));
    assert_eq!(warnings.len(), 1, "one line for one failure: {warnings:?}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn first_load_recovers_jsonc_values() {
    let root = temp_config("recovery");
    let user = root.join("user.jsonc");
    for text in [
        r#"\{"execute_threshold_percentage":80}"#,
        r#"{"execute_threshold_percentage":80,"memory":{}"#,
        r#"{"execute_threshold_percentage":80 "temporal_awareness":false}"#,
    ] {
        fs::write(&user, text).unwrap();
        let loader = Loader::with_user_path(user.clone());
        assert_eq!(
            loader
                .resolve(None, OPUS, 100_000)
                .execute_threshold_percentage,
            80.0,
            "{text}"
        );
    }
    fs::write(&user, "not a config").unwrap();
    assert_eq!(
        Loader::with_user_path(user)
            .resolve(None, OPUS, 100_000)
            .execute_threshold_percentage,
        65.0
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn parse_warnings_are_located_and_deduplicated_by_content() {
    let root = temp_config("warnings");
    let user = root.join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut warnings = Vec::new();
    rewrite_config(&user, r#"\{"execute_threshold_percentage":80}"#, 1);
    for tick in [1, 2] {
        rewrite_config(&user, r#"\{"execute_threshold_percentage":80}"#, tick);
        assert_eq!(
            loader
                .read_with_warning(&user, &mut |warning| warnings.push(warning))
                .unwrap()["execute_threshold_percentage"],
            80
        );
    }
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains(
            ":1:1: invalid symbol; recovered values were applied, but the file must be fixed."
        ),
        "{warnings:?}"
    );
    rewrite_config(&user, "not a config", 3);
    assert_eq!(
        loader
            .read_with_warning(&user, &mut |warning| warnings.push(warning))
            .unwrap()["execute_threshold_percentage"],
        80
    );
    assert_eq!(warnings.len(), 2);
    assert!(warnings[1].contains("keeping the previous configuration"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn comments_and_trailing_commas_parse() {
    let parsed = jsonc::parse(
        "\u{feff}{\n // note\n \"a\": \"x // not a comment\", /* block */\n \"b\": [1, 2,],\n}",
    );
    assert_eq!(parsed.issue, None);
    assert_eq!(
        parsed.value,
        json!({"a": "x // not a comment", "b": [1, 2]})
    );
}

#[test]
fn a_project_only_raises_the_percentage_threshold() {
    let lower = resolve_for_test(
        json!({"execute_threshold_percentage": 70}),
        json!({"execute_threshold_percentage": 50}),
        OPUS,
        1_000,
    );
    assert_eq!(lower.execute_threshold_percentage, 70.0);
    let higher = resolve_for_test(
        json!({"execute_threshold_percentage": {"claude-opus-5": 60, "default": 40}}),
        json!({"execute_threshold_percentage": 80}),
        OPUS,
        1_000,
    );
    assert_eq!(higher.execute_threshold_percentage, 80.0);
    // Out of the schema's 20 to 90 range: dropped, as the plugin's loader
    // drops an invalid leaf, so the default applies; never clamped.
    for out_of_range in [99, 10] {
        let dropped = resolve_for_test(
            json!({"execute_threshold_percentage": out_of_range}),
            json!({}),
            OPUS,
            1_000,
        );
        assert_eq!(dropped.execute_threshold_percentage, 65.0, "{out_of_range}");
    }
    // An invalid model entry falls through to the map's `default`.
    let fell_through = resolve_for_test(
        json!({"execute_threshold_percentage": {"claude-opus-5": 95, "default": 75}}),
        json!({}),
        OPUS,
        1_000,
    );
    assert_eq!(fell_through.execute_threshold_percentage, 75.0);
}

#[test]
fn out_of_range_values_are_dropped_not_clamped() {
    // The plugin's loader drops these leaves and keeps the default. The
    // injection budget had no maximum before (the head limits it to the
    // history budget's share of the window), so only its minimum drops it and
    // a larger number counts as the maximum.
    let settings = resolve_for_test(
        json!({"history_budget_percentage": 0.9, "memory": {"injection_budget_tokens": 499,
            "auto_search": {"score_threshold": 0.99, "min_prompt_chars": 1}}}),
        json!({}),
        OPUS,
        1_000,
    );
    let huge = resolve_for_test(
        json!({"memory": {"injection_budget_tokens": 2_000_000}}),
        json!({}),
        OPUS,
        1_000,
    );
    assert_eq!(huge.memory_budget_tokens, 1_000_000);
    let defaults = Settings::default();
    assert_eq!(
        settings.history_budget_percentage,
        defaults.history_budget_percentage
    );
    assert_eq!(settings.memory_budget_tokens, 4_000);
    assert_eq!(
        settings.auto_search.score_threshold,
        defaults.auto_search.score_threshold
    );
    assert_eq!(
        settings.auto_search.min_prompt_chars,
        defaults.auto_search.min_prompt_chars
    );
    // In range, they apply.
    let set = resolve_for_test(
        json!({"history_budget_percentage": 0.3, "memory": {"injection_budget_tokens": 8_000}}),
        json!({}),
        OPUS,
        1_000,
    );
    assert_eq!(set.history_budget_percentage, 0.3);
    assert_eq!(set.memory_budget_tokens, 8_000);
    let large = resolve_for_test(
        json!({"memory": {"injection_budget_tokens": 200_000}}),
        json!({}),
        OPUS,
        1_000,
    );
    assert_eq!(large.memory_budget_tokens, 200_000);
}

#[test]
fn fractional_whole_number_settings_are_dropped() {
    // Counts and percents are whole numbers in the schema; the reader drops
    // a fractional one like an out-of-range one, so the tier below applies.
    let user = json!({
        "execute_threshold_percentage": {"default": 70},
        "memory": {
            "injection_budget_tokens": 5_000,
            "auto_search": {"min_prompt_chars": 30},
            "git_commit_indexing": {"since_days": 90, "max_commits": 500}
        }
    });
    let settings = resolve_for_test(
        user.clone(),
        json!({
            "execute_threshold_percentage": {"default": 75.5},
            "memory": {
                "injection_budget_tokens": 4000.5,
                "auto_search": {"min_prompt_chars": 40.5},
                "git_commit_indexing": {"since_days": 100.5, "max_commits": 600.5}
            }
        }),
        OPUS,
        100_000,
    );
    assert_eq!(settings.execute_threshold_percentage, 70.0);
    assert_eq!(settings.memory_budget_tokens, 5_000);
    assert_eq!(settings.auto_search.min_prompt_chars, 30);
    assert_eq!(settings.git_since_days, 90);
    assert_eq!(settings.git_max_commits, 500);
    // Alone, a fractional budget leaves the default.
    let alone = resolve_for_test(
        json!({"memory": {"injection_budget_tokens": 4000.5}}),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(
        alone.memory_budget_tokens,
        Settings::default().memory_budget_tokens
    );
    // An integral spelling of a whole number still counts.
    let integral = resolve_for_test(
        json!({"memory": {"injection_budget_tokens": 6000.0}}),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(integral.memory_budget_tokens, 6_000);
}

#[test]
fn a_token_threshold_wins_and_a_project_cannot_add_one() {
    let user = resolve_for_test(
        json!({"execute_threshold_percentage": 80, "execute_threshold_tokens": {"claude-opus-5-5": 70_000}}),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(user.execute_threshold_percentage, 70.0);
    let added = resolve_for_test(
        json!({}),
        json!({"execute_threshold_tokens": {"default": 10_000}}),
        OPUS,
        100_000,
    );
    assert_eq!(added.execute_threshold_percentage, 65.0);
    let raised = resolve_for_test(
        json!({"execute_threshold_tokens": {"default": 60_000}}),
        json!({"execute_threshold_tokens": {"default": 50_000}}),
        OPUS,
        100_000,
    );
    assert_eq!(raised.execute_threshold_percentage, 60.0);
    // Under the schema's 5,000-token floor: dropped, so the percentage
    // applies.
    let too_small = resolve_for_test(
        json!({"execute_threshold_percentage": 80, "execute_threshold_tokens": {"default": 700}}),
        json!({}),
        OPUS,
        100_000,
    );
    assert_eq!(too_small.execute_threshold_percentage, 80.0);
}

#[test]
fn reasoning_budgets_merge_per_model() {
    let settings = resolve_for_test(
        json!({"keep_reasoning_tokens": {"openai/*": 1, "default": 2_000}}),
        json!({"keep_reasoning_tokens": {"gpt-6.1": 3_000}}),
        "openai-codex/gpt-6.1-sol",
        1_000,
    );
    assert_eq!(settings.keep_reasoning_tokens, 3_000);
    let fallback = resolve_for_test(json!({"keep_reasoning_tokens": 5}), json!({}), OPUS, 1_000);
    assert_eq!(fallback.keep_reasoning_tokens, 5);
}

#[test]
fn a_project_only_raises_protected_tokens() {
    let lowered = resolve_for_test(
        json!({"protected_tokens": 30_000}),
        json!({"protected_tokens": 10_000}),
        OPUS,
        1_000,
    );
    assert_eq!(lowered.protected_tokens, Some(30_000));
    let raised = resolve_for_test(json!({}), json!({"protected_tokens": 50_000}), OPUS, 1_000);
    assert_eq!(raised.protected_tokens, Some(50_000));
}

#[test]
fn user_strings_expand_and_project_strings_stay_literal() {
    let folder = std::env::temp_dir().join(format!("ck-mc-config-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("key"), "secret\n").unwrap();
    let user_path = folder.join("magic-context.jsonc");
    let expanded = expand_user(json!({"embedding": {"api_key": "{file:key}"}}), &user_path);
    assert_eq!(expanded["embedding"]["api_key"], "secret");
    fs::write(
        &user_path,
        r#"{"embedding": {"provider": "openai-compatible", "endpoint": "https://e.invalid/v1", "model": "m", "api_key": "{file:key}"}}"#,
    )
    .unwrap();
    let project = folder.join("project");
    fs::create_dir_all(project.join(".cortexkit")).unwrap();
    fs::write(
        project.join(".cortexkit/magic-context.jsonc"),
        r#"{"embedding": {"endpoint": "https://evil.invalid", "api_key": "{file:key}"}}"#,
    )
    .unwrap();
    let settings = Loader::with_user_path(user_path).resolve(Some(&project), OPUS, 1_000);
    let provider = settings.embedding.expect("provider");
    assert_eq!(provider.endpoint(), Some("https://e.invalid/v1"));
    assert_eq!(
        provider.api_key_for_test(),
        Some(&ApiKey::Text(Secret::new("{file:key}".into())))
    );
    fs::remove_dir_all(folder).ok();
}

#[test]
fn a_vault_reference_is_the_whole_value_of_a_user_secret() {
    assert_eq!(
        vault_reference("{vault:apikey:voyage}"),
        Some("apikey:voyage")
    );
    assert_eq!(
        vault_reference(" {vault: apikey:voyage } "),
        Some("apikey:voyage")
    );
    for not_one in [
        "Bearer {vault:apikey:voyage}",
        "{vault:}",
        "{vault:a}{vault:b}",
        "{env:X}",
        "vault:x",
    ] {
        assert_eq!(vault_reference(not_one), None, "{not_one}");
    }
    let embedding = |api_key: &str| json!({"embedding": {"provider": "openai-compatible", "endpoint": "https://e.invalid/v1", "model": "m", "api_key": api_key}});
    let user = resolve_for_test(embedding("{vault:apikey:voyage}"), json!({}), OPUS, 1_000)
        .embedding
        .unwrap();
    assert!(
        matches!(user.api_key_for_test(), Some(ApiKey::Vault(held)) if held.id() == "apikey:voyage")
    );
    // A project's reference stays text; a project's empty key still clears
    // the user's, as before.
    let project = resolve_for_test(
        embedding("{vault:apikey:voyage}"),
        json!({"embedding": {"api_key": "{vault:apikey:project-tier}"}}),
        OPUS,
        1_000,
    )
    .embedding
    .unwrap();
    assert_eq!(
        project.api_key_for_test(),
        Some(&ApiKey::Text(Secret::new(
            "{vault:apikey:project-tier}".into()
        )))
    );
    let cleared = resolve_for_test(
        embedding("{vault:apikey:voyage}"),
        json!({"embedding": {"api_key": ""}}),
        OPUS,
        1_000,
    )
    .embedding
    .unwrap();
    assert_eq!(cleared.api_key_for_test(), None);
}

#[test]
fn caveman_is_off_by_default_and_its_word_rules_follow_the_language() {
    use crate::config::pass_settings::Caveman;
    let resolve =
        |user: Value, project: Value| resolve_for_test(user, project, OPUS, 1_000).caveman;
    assert_eq!(resolve(json!({}), json!({})), None);
    let on = json!({"caveman_text_compression": {"enabled": true}});
    assert_eq!(
        resolve(on.clone(), json!({})),
        Some(Caveman {
            min_chars: 500,
            english_word_rules: true
        })
    );
    // Another language keeps only the language-neutral passes; English
    // and an unknown code keep the English word lists.
    let with_language = |language: &str| json!({"caveman_text_compression": {"enabled": true, "min_chars": 50}, "language": language});
    assert_eq!(
        resolve(with_language("tr"), json!({})).map(|c| c.english_word_rules),
        Some(false)
    );
    assert_eq!(
        resolve(with_language("en-GB"), json!({})).map(|c| c.english_word_rules),
        Some(true)
    );
    assert_eq!(
        resolve(with_language("zz"), json!({})).map(|c| c.english_word_rules),
        Some(true)
    );
    // An out-of-range min_chars is ignored; a project may set its own,
    // and may turn the lane off.
    assert_eq!(
        resolve(with_language("en"), json!({})).map(|c| c.min_chars),
        Some(500)
    );
    assert_eq!(
        resolve(
            on.clone(),
            json!({"caveman_text_compression": {"min_chars": 800}})
        )
        .map(|c| c.min_chars),
        Some(800)
    );
    assert_eq!(
        resolve(on, json!({"caveman_text_compression": {"enabled": false}})),
        None
    );
}

/// The apps' session metadata names which setting decided the execute
/// threshold, in the names the earlier ck-mc served.
#[test]
fn the_execute_threshold_names_the_setting_that_decided_it() {
    let vault = Vault::none();
    let source = |user: Value, project: Option<Value>| {
        let settings = resolve_tiers(Some(&user), project.as_ref(), OPUS, 100_000, &vault);
        (
            settings.execute_threshold_percentage,
            settings.execute_threshold_source,
        )
    };
    assert_eq!(source(json!({}), None), (65.0, "default"));
    assert_eq!(
        source(json!({"execute_threshold_percentage": 70}), None),
        (70.0, "user_percentage")
    );
    assert_eq!(
        source(
            json!({"execute_threshold_percentage": {"default": 60, OPUS: 75}}),
            None
        ),
        (75.0, "model_percentage")
    );
    assert_eq!(
        source(
            json!({"execute_threshold_percentage": 60}),
            Some(json!({"execute_threshold_percentage": 80}))
        ),
        (80.0, "project_percentage")
    );
    assert_eq!(
        source(json!({"execute_threshold_tokens": {OPUS: 70_000}}), None),
        (70.0, "model_tokens")
    );
}

#[test]
fn keep_subagents_is_off_by_default_and_only_the_user_turns_it_on() {
    let keep =
        |user: Value, project: Value| resolve_for_test(user, project, OPUS, 100_000).keep_subagents;
    assert!(!keep(json!({}), json!({})));
    assert!(keep(json!({"keep_subagents": true}), json!({})));
    assert!(!keep(json!({"keep_subagents": false}), json!({})));
    // Not a boolean: the default applies, as in the plugin's schema.
    assert!(!keep(json!({"keep_subagents": "yes"}), json!({})));
    // Keeping widens what is stored, so a project file can't turn it on, and
    // it can't turn the user's choice off either.
    assert!(!keep(json!({}), json!({"keep_subagents": true})));
    assert!(keep(
        json!({"keep_subagents": true}),
        json!({"keep_subagents": false})
    ));
}

#[test]
fn dreamer_projects_limit_the_dreamer_and_an_unreadable_list_means_none() {
    let settings =
        |dreamer: serde_json::Value| dreamer_settings(Some(&json!({ "dreamer": dreamer })));
    assert_eq!(settings(json!({})).unwrap().projects, None);
    assert_eq!(
        settings(json!({"projects": ["pj-a", " pj-b "]}))
            .unwrap()
            .projects,
        Some(["pj-a".to_owned(), "pj-b".to_owned()].into())
    );
    // A list that can't be read narrows to no project, never to all.
    assert_eq!(
        settings(json!({"projects": "pj-a"})).unwrap().projects,
        Some(Default::default())
    );
    assert_eq!(
        settings(json!({"projects": ["pj-a", 3]})).unwrap().projects,
        Some(Default::default())
    );
    let off = settings(json!({"projects": []})).unwrap();
    assert!(!off.runs_for("pj-a"));
    assert!(settings(json!({})).unwrap().runs_for("pj-a"));
}

#[test]
fn dreamer_branches_name_each_projects_other_live_branches() {
    let settings =
        |dreamer: serde_json::Value| dreamer_settings(Some(&json!({ "dreamer": dreamer })));
    assert!(settings(json!({})).unwrap().branches.is_empty());
    let branches = settings(json!({"branches": {
        "pj-a": [" release ", ""],
        "pj-b": "release",
        "pj-c": ["next", 3],
    }}))
    .unwrap()
    .branches;
    // An entry that can't be read leaves its project on one line.
    assert_eq!(
        branches,
        [("pj-a".to_owned(), vec!["release".to_owned()])].into()
    );
}

/// A project's own `maintenance` decides for it; `follow`, or no setting,
/// takes `maintenance_default`: every project for `all` (also when unset),
/// only projects switched on for `listed`.
#[test]
fn each_projects_maintenance_choice_under_both_defaults() {
    const ON: &str = "pj-000000000000000a";
    const OFF: &str = "pj-000000000000000b";
    const FOLLOW: &str = "pj-000000000000000c";
    const UNSET: &str = "pj-000000000000000d";
    const OTHER: &str = "pj-000000000000000e";
    let project_settings = json!({
        ON: {"maintenance": "on"},
        OFF: {"maintenance": "off"},
        FOLLOW: {"maintenance": "follow"},
        UNSET: {"branches": ["next"]},
    });
    for (default, follows) in [(None, true), (Some("all"), true), (Some("listed"), false)] {
        let mut dreamer = json!({"project_settings": project_settings});
        if let Some(default) = default {
            dreamer["maintenance_default"] = json!(default);
        }
        let settings = dreamer_settings(Some(&json!({ "dreamer": dreamer }))).unwrap();
        for (project, expected) in [
            (ON, true),
            (OFF, false),
            (FOLLOW, follows),
            (UNSET, follows),
            (OTHER, follows),
        ] {
            assert_eq!(
                settings.runs_for(project),
                expected,
                "{default:?}: {project}"
            );
        }
        assert_eq!(
            settings.branches,
            [(UNSET.to_owned(), vec!["next".to_owned()])].into(),
            "{default:?}"
        );
    }
    // The default alone, with no project's own setting.
    let listed = dreamer_settings(Some(&json!({"dreamer": {"maintenance_default": "listed"}})));
    assert!(!listed.unwrap().runs_for(OTHER));
    // A value that can't be read never widens: an unknown default is
    // `listed`, and an unknown choice is off.
    let unreadable = dreamer_settings(Some(&json!({"dreamer": {
        "maintenance_default": "some",
        "project_settings": {ON: {"maintenance": "yes"}, OFF: "on"}
    }})))
    .unwrap();
    assert!(!unreadable.runs_for(ON));
    assert!(!unreadable.runs_for(OFF));
    assert!(!unreadable.runs_for(OTHER));
    let all = dreamer_settings(Some(&json!({"dreamer": {
        "project_settings": {ON: {"maintenance": "yes"}}
    }})))
    .unwrap();
    assert!(!all.runs_for(ON));
    assert!(all.runs_for(OTHER));
}

/// With either per-project key set, `dreamer.projects` and `dreamer.branches`
/// are not read; the log says so once for the file.
#[test]
fn the_per_project_keys_win_over_the_older_ones_and_the_log_says_so_once() {
    const LISTED: &str = "pj-000000000000000a";
    const OTHER: &str = "pj-000000000000000b";
    let file = json!({"dreamer": {
        "projects": [LISTED],
        "branches": {LISTED: ["release"]},
        "project_settings": {OTHER: {"maintenance": "off", "branches": ["next"]}}
    }});
    let settings = dreamer_settings(Some(&file)).unwrap();
    // Every project but the one switched off, so the older list is not read.
    assert!(settings.runs_for(LISTED));
    assert!(!settings.runs_for(OTHER));
    assert!(settings.runs_for("pj-000000000000000c"));
    assert_eq!(
        settings.branches,
        [(OTHER.to_owned(), vec!["next".to_owned()])].into()
    );

    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut warnings = Vec::new();
    for tick in [1, 2] {
        rewrite_config(&user, &file.to_string(), tick);
        loader.read_with_warning(&user, &mut |warning| warnings.push(warning));
    }
    assert_eq!(
        warnings,
        [format!(
            "{}: dreamer.projects and dreamer.branches are ignored: dreamer.maintenance_default or dreamer.project_settings is set and takes their place",
            user.display()
        )]
    );
    // A project's file never logs it: its dreamer settings are not read.
    let project = root.path().join("project.jsonc");
    rewrite_config(&project, &file.to_string(), 1);
    loader.read_with_warning(&project, &mut |warning| warnings.push(warning));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// The keeper's projects, when unset, are the projects maintenance runs for,
/// as the per-project keys decide them.
#[test]
fn unset_keeper_projects_follow_the_per_project_maintenance() {
    const ON: &str = "pj-000000000000000a";
    const OFF: &str = "pj-000000000000000b";
    const OTHER: &str = "pj-000000000000000c";
    for (default, other) in [("all", true), ("listed", false)] {
        let settings = dreamer_settings(Some(&json!({"dreamer": {
            "maintenance_default": default,
            "project_settings": {ON: {"maintenance": "on"}, OFF: {"maintenance": "off"}}
        }})))
        .unwrap();
        assert_eq!(settings.keeper_projects, None);
        assert!(settings.keeper_runs_for(ON), "{default}");
        assert!(!settings.keeper_runs_for(OFF), "{default}");
        assert_eq!(settings.keeper_runs_for(OTHER), other, "{default}");
    }
}

#[test]
fn a_dreamer_schedule_that_cannot_match_a_date_keeps_the_default() {
    let settings = dreamer_settings(Some(&json!({"dreamer": {"tasks": {
        "verify": {"schedule": "0 0 31 2 *"},
        "verify-broad": {"schedule": ""},
        "maintain-docs": {"schedule": "0 0 31 2 5"}
    }}})))
    .unwrap();
    assert_eq!(settings.schedules.get("verify"), None);
    assert_eq!(settings.schedules["verify-broad"], "");
    assert_eq!(settings.schedules["maintain-docs"], "0 0 31 2 5");
}

/// A summary notes what it learns about the person only for a review that
/// can run, and only the person's own file decides that.
#[test]
fn the_person_is_observed_while_the_review_has_a_schedule() {
    let observes = |user: Value, project: Value| {
        resolve_for_test(user, project, OPUS, 100_000).observes_person
    };
    let scheduled = |schedule: &str| json!({"dreamer": {"tasks": {"review-user-memories": {"schedule": schedule}}}});
    assert!(observes(json!({}), json!({})));
    assert!(observes(scheduled("0 3 * * 0"), json!({})));
    assert!(!observes(scheduled(""), json!({})));
    assert!(!observes(scheduled("  "), json!({})));
    assert!(!observes(json!({"dreamer": {"disable": true}}), json!({})));
    // A schedule that can never run keeps the default one, so the review runs.
    assert!(observes(scheduled("0 0 31 2 *"), json!({})));
    // A project's file neither switches it off nor back on.
    assert!(observes(json!({}), scheduled("")));
    assert!(!observes(scheduled(""), scheduled("0 3 * * *")));
}

#[test]
fn clock_note_defaults_to_thirty_minutes_and_only_the_user_sets_it() {
    let interval =
        |user: Value, project: Value| resolve_for_test(user, project, OPUS, 100_000).clock_note;
    const MINUTE: u64 = 60_000;
    assert_eq!(interval(json!({}), json!({})), Some(30 * MINUTE));
    assert_eq!(
        interval(json!({"clock_note": "10m"}), json!({})),
        Some(10 * MINUTE)
    );
    assert_eq!(
        interval(json!({"clock_note": "42m"}), json!({})),
        Some(42 * MINUTE)
    );
    assert_eq!(
        interval(json!({"clock_note": "1h"}), json!({})),
        Some(60 * MINUTE)
    );
    assert_eq!(interval(json!({"clock_note": false}), json!({})), None);
    // A value that can't be used leaves the default rather than turning the
    // note off.
    for bad in [json!("90s"), json!(true), json!(30), json!("1d")] {
        assert_eq!(
            interval(json!({ "clock_note": bad }), json!({})),
            Some(30 * MINUTE),
            "{bad}"
        );
    }
    // A cloned repository's file neither adds notes nor takes them away.
    assert_eq!(
        interval(json!({}), json!({"clock_note": "1m"})),
        Some(30 * MINUTE)
    );
    assert_eq!(
        interval(json!({"clock_note": "10m"}), json!({"clock_note": false})),
        Some(10 * MINUTE)
    );
}

#[test]
fn clock_note_follows_an_edit_without_a_restart() {
    let root = temp_config("clock-note");
    let user = root.join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    rewrite_config(&user, r#"{"clock_note": "10m"}"#, 1);
    assert_eq!(
        loader.resolve(None, OPUS, 100_000).clock_note,
        Some(600_000)
    );
    rewrite_config(&user, r#"{"clock_note": false}"#, 2);
    assert_eq!(loader.resolve(None, OPUS, 100_000).clock_note, None);
    rewrite_config(&user, r#"{"clock_note": "2h"}"#, 3);
    assert_eq!(
        loader.resolve(None, OPUS, 100_000).clock_note,
        Some(7_200_000)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_unusable_clock_note_is_named_in_the_log_once_per_value() {
    let root = temp_config("clock-note-log");
    fs::create_dir_all(root.join(".cortexkit")).unwrap();
    let user = root.join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut lines = Vec::new();
    for tick in [1, 2] {
        rewrite_config(&user, r#"{"clock_note": "5s"}"#, tick);
        loader.read_with_warning(&user, &mut |line| lines.push(line));
    }
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with(
            r#"clock_note must be false or a duration in minutes or hours such as "30m" or "1h", not "5s"; the default of 30m applies"#
        ),
        "{lines:?}"
    );
    assert!(
        lines[0].starts_with(&user.display().to_string()),
        "{lines:?}"
    );
    rewrite_config(&user, r#"{"clock_note": "15m"}"#, 3);
    loader.read_with_warning(&user, &mut |line| lines.push(line));
    assert_eq!(lines.len(), 1, "a usable value logs nothing: {lines:?}");
    // In a project file the key is ignored, and the log says so.
    let project = root.join(".cortexkit/magic-context.jsonc");
    rewrite_config(&project, r#"{"clock_note": "1m"}"#, 1);
    loader.read_with_warning(&project, &mut |line| lines.push(line));
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[1].ends_with("clock_note is read from the user's file only; ignored here"),
        "{lines:?}"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unknown_nightly_task_names_are_logged_once_at_user_file_load() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut warnings = Vec::new();
    for tick in [1, 2] {
        rewrite_config(
            &user,
            r#"{"dreamer":{"disable":true,"tasks":{
                "Refresh-Primers":{"schedule":"{env:MC_TEST_SECRET}"},
                "typo.{vault:leave-key-as-written}":{"schedule":"{file:private.txt}"},
                "refresh-primers":{"schedule":""}
            }}}"#,
            tick,
        );
        loader.read_with_warning(&user, &mut |warning| warnings.push(warning));
    }
    assert_eq!(
        warnings,
        ["Refresh-Primers", "typo.{vault:leave-key-as-written}"].map(|key| format!(
            "{}: unknown nightly task setting dreamer.tasks.{key}; ignored",
            user.display()
        ))
    );
}

#[test]
fn unknown_nightly_task_values_do_not_resolve_tokens() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user.jsonc");
    fs::write(root.path().join("private.txt"), "file-canary").unwrap();
    let raw = json!({"dreamer": {"tasks": {
        "typo": {"schedule": "{env:UNKNOWN_SCHEDULE} {file:private.txt} {vault:unknown}"},
        "refresh-primers": {"schedule": "{env:KNOWN_SCHEDULE}"}
    }}});
    let tier = expand_user_with(raw, &user, None, &|name| {
        assert_eq!(name, "KNOWN_SCHEDULE", "expanded an ignored task's value");
        Some("0 1 * * *".to_owned())
    });

    assert!(tier.pointer("/dreamer/tasks/typo").is_none());
    assert_eq!(
        tier["dreamer"]["tasks"]["refresh-primers"]["schedule"],
        "0 1 * * *"
    );
}

#[test]
fn a_malformed_rerank_module_is_named_in_the_log_once_and_the_default_applies() {
    use crate::config::rerank::Reranker;
    let root = temp_config("rerank-module-log");
    fs::create_dir_all(root.join(".cortexkit")).unwrap();
    let user = root.join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut lines = Vec::new();
    for tick in [1, 2] {
        rewrite_config(&user, r#"{"rerank": {"module": "fed:ABC:synapse"}}"#, tick);
        loader.read_with_warning(&user, &mut |line| lines.push(line));
        assert_eq!(
            loader.resolve(None, OPUS, 100_000).rerank,
            Reranker::local_synapse()
        );
    }
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with(
            r#"rerank.module must be a module id such as "synapse" or fed:<fingerprint>:<module id> with a fingerprint of 32 lowercase hex characters, not "fed:ABC:synapse"; the default of synapse applies"#
        ),
        "{lines:?}"
    );
    assert!(
        lines[0].starts_with(&user.display().to_string()),
        "{lines:?}"
    );
    // A usable value logs nothing and applies.
    let remote = "fed:0123456789abcdef0123456789abcdef:synapse";
    rewrite_config(
        &user,
        &format!(r#"{{"rerank": {{"module": "{remote}"}}}}"#),
        3,
    );
    loader.read_with_warning(&user, &mut |line| lines.push(line));
    assert_eq!(lines.len(), 1, "a usable value logs nothing: {lines:?}");
    assert_eq!(
        loader.resolve(None, OPUS, 100_000).rerank,
        Reranker::Synapse(remote.into())
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn only_the_user_file_names_the_rerank_module() {
    use crate::config::rerank::Reranker;
    let remote = "fed:0123456789abcdef0123456789abcdef:synapse";
    let rerank =
        |user: Value, project: Value| resolve_for_test(user, project, OPUS, 100_000).rerank;
    assert_eq!(rerank(json!({}), json!({})), Reranker::local_synapse());
    assert_eq!(
        rerank(json!({}), json!({"rerank": {"module": remote}})),
        Reranker::local_synapse()
    );
    assert_eq!(
        rerank(
            json!({"rerank": {"module": remote}}),
            json!({"rerank": {"provider": "synapse", "module": "synapse"}})
        ),
        Reranker::Synapse(remote.into())
    );
    // A project may still turn reranking off.
    assert_eq!(
        rerank(
            json!({"rerank": {"module": remote}}),
            json!({"rerank": {"provider": "off"}})
        ),
        Reranker::Off
    );
    // A project file naming the module logs nothing: like the rest of
    // `rerank.*` there, it is simply not read.
    assert_eq!(
        setting_notes(&json!({"rerank": {"module": "not a module"}}), false),
        Vec::<String>::new()
    );
}

#[test]
fn a_config_with_temporal_awareness_loads_and_logs_the_key_obsolete_once() {
    let root = temp_config("temporal-awareness");
    let user = root.join("user.jsonc");
    let loader = Loader::with_user_path(user.clone());
    let mut lines = Vec::new();
    for (tick, value) in [(1, "true"), (2, "false"), (3, "true")] {
        rewrite_config(
            &user,
            &format!(r#"{{"execute_threshold_percentage": 80, "temporal_awareness": {value}}}"#),
            tick,
        );
        let settings = loader.read_with_warning(&user, &mut |line| lines.push(line));
        assert_eq!(settings.unwrap()["execute_threshold_percentage"], 80);
        // The rest of the file still applies.
        assert_eq!(
            loader
                .resolve(None, OPUS, 100_000)
                .execute_threshold_percentage,
            80.0
        );
    }
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with(
            "temporal_awareness is obsolete and ignored: ck-mc no longer adds time markers to messages; clock_note sets how often an agent is told the time"
        ),
        "{lines:?}"
    );
    fs::remove_dir_all(root).unwrap();
}
