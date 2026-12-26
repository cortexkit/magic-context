use super::*;
use crate::config::{Config, Loader};

const USER_BUDGET: u64 = 733;
const PROJECT_BUDGET: u64 = 1_733;

fn memory_settings(budget: u64) -> Value {
    json!({"memory":{"injection_budget_tokens":budget}})
}

async fn fixture_reader(fixture: &Fixture) -> AppRead {
    let dir = fixture.dir.path();
    let reader = AppRead::new(Some(dir.join("sessions.db")), Some(dir.join("context.db")));
    reader.fit_probe(Some(T as u64)).await;
    reader
}

fn attach_config(reader: &AppRead, config: Arc<Config>) {
    reader.attach(sessions::Attachment {
        config,
        dreamer: None,
        gate: Arc::default(),
    });
}

fn see_project(reader: &AppRead, fixture: &Fixture) {
    reader.session_seen(
        &head(),
        &crate::route::Project {
            id: PROJECT.into(),
            root: fixture.dir.path().display().to_string(),
        },
        "head",
    );
}

async fn reader(fixture: &Fixture, config: Arc<Config>, seen: bool) -> AppRead {
    let reader = fixture_reader(fixture).await;
    attach_config(&reader, config);
    if seen {
        see_project(&reader, fixture);
    }
    reader
}

#[tokio::test]
async fn file_settings_keep_the_same_replies_with_and_without_a_folder() {
    let fixture = fit_fixture();
    let dir = fixture.dir.path();
    let user = dir.join("user.json");
    std::fs::write(&user, memory_settings(USER_BUDGET).to_string()).unwrap();
    let project = dir.join(".cortexkit");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("magic-context.jsonc"),
        memory_settings(PROJECT_BUDGET).to_string(),
    )
    .unwrap();
    let config = Arc::new(Config::Files(Loader::with_user_path(user)));
    for (seen, tokens, source) in [
        (false, USER_BUDGET, "setting_without_project_folder"),
        (true, PROJECT_BUDGET, "setting"),
    ] {
        let files = reader(&fixture, config.clone(), seen).await;
        let mut settings = config.resolve(None, "", 0);
        settings.memory_budget_tokens = tokens;
        let fixed = reader(&fixture, Arc::new(settings.into()), seen).await;
        for (request, limit) in [
            (
                json!({"project":PROJECT}),
                json!({"tokens":tokens,"source":source}),
            ),
            (
                json!({"project":PROJECT,"budget_tokens":2222}),
                json!({"tokens":2222,"source":"override"}),
            ),
        ] {
            let actual = answer(&files, request.clone()).await;
            assert_eq!(actual["limit"], limit);
            let expected = answer(&fixed, request).await;
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }
}

#[cfg(feature = "managed-settings")]
mod managed {
    use super::*;
    use crate::app_read::fixture_tests::FORMS;
    use subc_client_rs::config::{
        ConfigAvailability, ConfigError, ConfigLayer, ConfigLayerSnapshot, ConfigState,
        ConfigStatus, ConfigView,
    };
    use tokio::time::{self, Instant as TestInstant};

    fn managed_loader(fixture: &Fixture) -> Loader {
        let dir = fixture.dir.path();
        Loader::with_user_path(dir.join("unused.json")).managed(dir)
    }

    fn config(fixture: &Fixture) -> Arc<Config> {
        let loader = managed_loader(fixture);
        loader
            .config_apply(&ConfigView::new(
                1,
                memory_settings(USER_BUDGET),
                Default::default(),
                vec![],
                ConfigStatus::Active,
            ))
            .unwrap();
        Arc::new(Config::Files(loader))
    }

    fn apply_project(config: &Config, project_layer: Value) {
        apply_project_for(config, PROJECT, Some(project_layer));
    }

    fn apply_project_for(config: &Config, id: &str, project_layer: Option<Value>) {
        let layers = [(ConfigLayer::User, memory_settings(USER_BUDGET))]
            .into_iter()
            .chain(project_layer.map(|layer| (ConfigLayer::Project, layer)))
            .map(|(layer, settings)| {
                ConfigLayerSnapshot::file(
                    crate::MODULE_ID,
                    layer,
                    "/test/settings.jsonc",
                    Some(serde_json::to_vec(&settings).unwrap()),
                )
            })
            .collect();
        let mut view = ConfigView::new(
            1,
            json!({}),
            Default::default(),
            layers,
            ConfigStatus::Unstamped,
        );
        view.project_id = Some(id.into());
        config.loader().unwrap().config_apply(&view).unwrap();
    }

    #[tokio::test]
    async fn project_view_supplies_the_budget_without_setup() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        apply_project(&config, memory_settings(PROJECT_BUDGET));
        let reader = reader(&fixture, config, false).await;
        let result = answer(&reader, json!({"project":PROJECT})).await;
        assert_eq!(result["limit"]["tokens"], PROJECT_BUDGET);
        assert_eq!(result["limit"]["source"], "setting");
    }

    /// The kept view answers at once, and the daemon is still asked for the
    /// settings as they are now.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_and_a_restart_keep_the_projects_budget_and_ask_again() {
        let fixture = fit_fixture();
        let first = config(&fixture);
        apply_project(&first, memory_settings(PROJECT_BUDGET));
        first.loader().unwrap().on_project_config_error(
            PROJECT.into(),
            ConfigError::Refused(subc_protocol::ErrorBody::new("value_invalid", "a typo")),
        );
        let restarted = Arc::new(Config::Files(managed_loader(&fixture)));
        for (config, asked) in [(first, false), (restarted, true)] {
            let mut refreshes = refreshes(&config);
            let reader = reader(&fixture, config, false).await;
            let result = fit_work(&reader, json!({"project":PROJECT})).await.unwrap();
            assert_eq!(
                result["limit"],
                json!({"tokens":PROJECT_BUDGET,"source":"setting"})
            );
            // A refusal has only just been given, so that ask waits.
            if asked {
                assert_refresh(&mut refreshes);
            }
            assert!(refreshes.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn an_empty_project_layer_still_counts_as_a_project_view() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        apply_project(&config, json!({}));
        let reader = reader(&fixture, config, false).await;
        let result = answer(&reader, json!({"project":PROJECT})).await;
        assert_eq!(
            result["limit"],
            json!({"tokens":USER_BUDGET,"source":"setting"})
        );
    }

    async fn assert_user_fallback(fixture: &Fixture, config: Arc<Config>) {
        // A Setup folder does not mean daemon-managed project settings were used.
        let reader = reader(fixture, config, true).await;
        let result = answer(&reader, json!({"project":PROJECT})).await;
        assert_eq!(result["limit"]["tokens"], USER_BUDGET);
        assert_eq!(result["limit"]["source"], "setting_without_project_folder");
    }

    #[tokio::test]
    async fn a_project_view_not_yet_delivered_uses_the_user_view() {
        let fixture = fit_fixture();
        assert_user_fallback(&fixture, config(&fixture)).await;
    }

    #[tokio::test]
    async fn a_refused_project_view_uses_the_user_view() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        config.loader().unwrap().on_project_config_error(
            PROJECT.into(),
            ConfigError::Refused(subc_protocol::ErrorBody::new(
                "value_invalid",
                "invalid project settings",
            )),
        );
        assert_user_fallback(&fixture, config).await;
    }

    #[tokio::test]
    async fn unsupported_project_views_use_the_user_view() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        config
            .loader()
            .unwrap()
            .on_config_error(&ConfigError::Refused(subc_protocol::ErrorBody::new(
                "capability_not_advertised",
                "no project settings",
            )));
        assert_user_fallback(&fixture, config).await;
    }

    type Refreshes = tokio::sync::mpsc::UnboundedReceiver<(String, Option<String>)>;

    fn refreshes(config: &Config) -> Refreshes {
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        config.loader().unwrap().link_fit_project_queue(move |id| {
            let worker = std::thread::current().name().map(str::to_owned);
            send.send((id.to_owned(), worker)).is_ok()
        });
        receive
    }

    fn assert_refresh(refreshes: &mut Refreshes) {
        let (id, thread) = refreshes
            .try_recv()
            .expect("fit queued a refresh before answering");
        assert_eq!(id, PROJECT);
        assert!(
            thread
                .as_deref()
                .is_some_and(|name| name.starts_with("mc-fit-")),
            "project refresh ran on {thread:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_project_answers_not_ready_at_once_and_keeps_other_reads_free() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let mut refreshes = refreshes(&config);
        apply_project_for(&config, FORMS, Some(memory_settings(PROJECT_BUDGET)));
        let reader = reader(&fixture, config.clone(), false).await;
        let start = TestInstant::now();
        let params = json!({"project":PROJECT});
        assert_eq!(
            fit_work(&reader, params.clone()).await.unwrap_err(),
            fit::pending()
        );
        assert_eq!(TestInstant::now(), start);
        assert_refresh(&mut refreshes);
        let loader = config.loader().unwrap();
        assert_eq!(loader.fit_project_records(), 1);
        let page = reader
            .read("memories.page", json!({"level":"project","owner":PROJECT}))
            .await
            .unwrap();
        assert_eq!(page["owner"], PROJECT);
        assert!(reader.read("memories.get", json!({"id":1})).await.is_ok());
        assert!(reader.read("dreamer.status", params.clone()).await.is_ok());
        let other = fit_work(&reader, json!({"project":FORMS})).await.unwrap();
        assert_eq!(
            other["limit"],
            json!({"tokens":PROJECT_BUDGET,"source":"setting"})
        );
        assert_eq!(TestInstant::now(), start);
        for _ in 0..4 {
            assert_eq!(
                fit_work(&reader, params.clone()).await.unwrap_err(),
                fit::pending()
            );
        }
        assert!(refreshes.try_recv().is_err());
        apply_project(&config, memory_settings(PROJECT_BUDGET));
        assert_eq!(loader.fit_project_records(), 0);
        assert_eq!(
            fit_work(&reader, params).await.unwrap()["limit"],
            json!({"tokens":PROJECT_BUDGET,"source":"setting"})
        );
        assert!(refreshes.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_without_project_support_sends_no_fit_refresh() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let mut refreshes = refreshes(&config);
        let loader = config.loader().unwrap();
        loader.on_config_error(&ConfigError::Refused(subc_protocol::ErrorBody::new(
            "capability_not_advertised",
            "no project settings",
        )));
        let reader = reader(&fixture, config.clone(), false).await;
        let start = TestInstant::now();
        assert_eq!(
            fit_work(&reader, json!({"project":PROJECT})).await.unwrap()["limit"],
            fallback()
        );
        assert_eq!(TestInstant::now(), start);
        assert!(refreshes.try_recv().is_err());
        assert_eq!(loader.fit_project_records(), 0);
    }

    #[tokio::test]
    async fn unknown_projects_and_unsolicited_errors_create_no_fit_record() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let mut refreshes = refreshes(&config);
        let loader = config.loader().unwrap();
        let reader = reader(&fixture, config.clone(), false).await;
        assert_eq!(
            fit_work(&reader, unknown_project()).await.unwrap_err().code,
            "project_unknown"
        );
        loader.on_project_config_error(PROJECT.into(), ConfigError::Timeout);
        assert_eq!(loader.fit_project_records(), 0);
        assert!(refreshes.try_recv().is_err());
    }

    fn fallback() -> Value {
        json!({"tokens":USER_BUDGET,"source":"setting_without_project_folder"})
    }

    async fn assert_refresh_backoff(fail: impl FnOnce(&Loader)) {
        let fixture = fit_fixture();
        let reader = fixture_reader(&fixture).await;
        check_refresh_backoff(&reader, config(&fixture), fail).await;
    }

    async fn check_refresh_backoff(
        reader: &AppRead,
        config: Arc<Config>,
        fail: impl FnOnce(&Loader),
    ) {
        let mut refreshes = refreshes(&config);
        attach_config(reader, config.clone());
        let params = json!({"project":PROJECT});
        assert_eq!(
            fit_work(reader, params.clone()).await.unwrap_err(),
            fit::pending()
        );
        assert_refresh(&mut refreshes);
        fail(config.loader().unwrap());
        time::advance(std::time::Duration::from_millis(59_999)).await;
        for _ in 0..4 {
            assert_eq!(
                fit_work(reader, params.clone()).await.unwrap()["limit"],
                fallback()
            );
        }
        assert!(refreshes.try_recv().is_err());
        time::advance(std::time::Duration::from_millis(1)).await;
        for _ in 0..4 {
            assert_eq!(
                fit_work(reader, params.clone()).await.unwrap()["limit"],
                fallback()
            );
        }
        assert_refresh(&mut refreshes);
        assert!(refreshes.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn refused_refresh_uses_user_settings_during_backoff() {
        assert_refresh_backoff(|loader| {
            loader.on_project_config_error(
                PROJECT.into(),
                ConfigError::Refused(subc_protocol::ErrorBody::new(
                    "value_invalid",
                    "project refused",
                )),
            )
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn protocol_error_uses_user_settings_during_backoff() {
        assert_refresh_backoff(|loader| {
            loader.on_project_config_error(
                PROJECT.into(),
                ConfigError::Protocol("missing view".into()),
            )
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn transport_error_uses_user_settings_during_backoff() {
        assert_refresh_backoff(|loader| {
            loader.on_project_config_error(PROJECT.into(), ConfigError::ConnectionClosed)
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn sdk_timeout_uses_user_settings_during_backoff() {
        assert_refresh_backoff(|loader| {
            loader.on_project_config_error(PROJECT.into(), ConfigError::Timeout)
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn failed_apply_uses_user_settings_during_backoff() {
        assert_refresh_backoff(|loader| {
            let mut view = ConfigView::new(
                1,
                json!({}),
                Default::default(),
                vec![ConfigLayerSnapshot::file(
                    crate::MODULE_ID,
                    ConfigLayer::Project,
                    "/test/settings.jsonc",
                    Some(b"{".to_vec()),
                )],
                ConfigStatus::Unstamped,
            );
            view.project_id = Some(PROJECT.into());
            let reasons = loader.config_apply(&view).unwrap_err();
            loader.on_project_config_state(
                PROJECT,
                &ConfigState::Failed {
                    view: ConfigAvailability::NoApprovedConfig,
                    reasons,
                },
            );
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn gate_refusals_use_user_settings_during_backoff() {
        let fixture = fit_fixture();
        let reader = fixture_reader(&fixture).await;
        // Save the common user view once; each refusal needs its own refresh state.
        drop(config(&fixture));
        for code in ["config_gated", "not_delivery_target", "anchor_pending"] {
            let refusal = subc_protocol::ErrorBody::new(code, "project settings not available");
            let view = ConfigAvailability::NoApprovedConfig;
            let state = match code {
                "config_gated" => ConfigState::ConfigGated { view, refusal },
                "not_delivery_target" => ConfigState::NotDeliveryTarget { view, refusal },
                _ => ConfigState::AnchorPending { view, refusal },
            };
            let config = Arc::new(Config::Files(managed_loader(&fixture)));
            check_refresh_backoff(&reader, config, |loader| {
                loader.on_project_config_state(PROJECT, &state)
            })
            .await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refresh_that_cannot_be_queued_answers_not_ready_then_backs_off() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let refreshes = refreshes(&config);
        drop(refreshes);
        let reader = reader(&fixture, config, false).await;
        let params = json!({"project":PROJECT});
        let start = TestInstant::now();
        assert_eq!(
            fit_work(&reader, params.clone()).await.unwrap_err(),
            fit::pending()
        );
        assert_eq!(
            fit_work(&reader, params).await.unwrap()["limit"],
            fallback()
        );
        assert_eq!(TestInstant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn managed_labels_follow_the_view_not_the_folder_and_keep_override() {
        let fixture = fit_fixture();
        let reader = fixture_reader(&fixture).await;
        // Reuse the stores and the user view; a fresh loader without saved
        // project views isolates views, refusals, and outstanding refreshes
        // between cases.
        drop(config(&fixture));
        for seen in [false, true] {
            if seen {
                see_project(&reader, &fixture);
            }
            for state in [
                "no_link",
                "pending",
                "project",
                "empty",
                "no_project_layer",
                "refused",
                "unsupported",
            ] {
                let _ = std::fs::remove_file(
                    fixture
                        .dir
                        .path()
                        .join(crate::config::managed::PROJECT_VIEWS_FILE),
                );
                let config = Arc::new(Config::Files(managed_loader(&fixture)));
                let loader = config.loader().unwrap();
                let mut refreshes = (state != "no_link").then(|| refreshes(&config));
                match state {
                    "project" => apply_project(&config, memory_settings(PROJECT_BUDGET)),
                    "empty" => apply_project(&config, json!({})),
                    "no_project_layer" => apply_project_for(&config, PROJECT, None),
                    "refused" => loader.on_project_config_error(
                        PROJECT.into(),
                        ConfigError::Refused(subc_protocol::ErrorBody::new(
                            "value_invalid",
                            "cannot read project",
                        )),
                    ),
                    "unsupported" => {
                        loader.on_config_error(&ConfigError::Refused(
                            subc_protocol::ErrorBody::new(
                                "capability_not_advertised",
                                "no project settings",
                            ),
                        ));
                    }
                    _ => {}
                }
                attach_config(&reader, config);
                for override_budget in [None, Some(2222)] {
                    let mut params = json!({"project":PROJECT});
                    if let Some(tokens) = override_budget {
                        params["budget_tokens"] = json!(tokens);
                    }
                    let result = fit_work(&reader, params).await;
                    if state == "pending" {
                        assert_eq!(result.unwrap_err(), fit::pending());
                    } else {
                        let expected = match (state, override_budget) {
                            (_, Some(tokens)) => json!({"tokens":tokens,"source":"override"}),
                            ("project", None) => {
                                json!({"tokens":PROJECT_BUDGET,"source":"setting"})
                            }
                            ("empty" | "no_project_layer", None) => {
                                json!({"tokens":USER_BUDGET,"source":"setting"})
                            }
                            _ => fallback(),
                        };
                        assert_eq!(result.unwrap()["limit"], expected, "{state}, folder {seen}");
                    }
                }
                if let Some(refreshes) = &mut refreshes {
                    if state == "pending" {
                        assert_refresh(refreshes);
                    }
                    assert!(refreshes.try_recv().is_err(), "{state}, folder {seen}");
                }
            }
        }
    }
}
