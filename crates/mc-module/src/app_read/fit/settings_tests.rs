use super::*;
use crate::config::{Config, Loader};

const USER_BUDGET: u64 = 733;
const PROJECT_BUDGET: u64 = 1_733;

fn memory_settings(budget: u64) -> Value {
    json!({"memory":{"injection_budget_tokens":budget}})
}

async fn reader(fixture: &Fixture, config: Arc<Config>, seen: bool) -> AppRead {
    let dir = fixture.dir.path();
    let reader = AppRead::new(Some(dir.join("sessions.db")), Some(dir.join("context.db")));
    reader.attach(sessions::Attachment {
        config,
        dreamer: None,
        gate: Arc::default(),
    });
    if seen {
        reader.session_seen(
            &head(),
            &crate::route::Project {
                id: PROJECT.into(),
                root: dir.display().to_string(),
            },
            "head",
        );
    }
    reader.fit_probe(Some(T as u64)).await;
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
    use subc_client_rs::config::{
        ConfigError, ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView,
    };

    fn config(fixture: &Fixture) -> Arc<Config> {
        let dir = fixture.dir.path();
        let loader = Loader::with_user_path(dir.join("unused.json")).managed(dir);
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
        let layers = [
            (ConfigLayer::User, memory_settings(USER_BUDGET)),
            (ConfigLayer::Project, project_layer),
        ]
        .into_iter()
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
        view.project_id = Some(PROJECT.into());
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

    fn pending_fit(reader: &AppRead) -> tokio::task::JoinHandle<Result<Value, Refusal>> {
        let reader = reader.clone();
        tokio::spawn(async move { fit(&reader, json!({"project":PROJECT})).await })
    }

    fn fit_without_caller_timer(
        reader: &AppRead,
    ) -> tokio::task::JoinHandle<Result<Value, Refusal>> {
        let reader = reader.clone();
        tokio::spawn(async move { fit_work(&reader, json!({"project":PROJECT})).await })
    }

    async fn queued(
        task: &mut tokio::task::JoinHandle<Result<Value, Refusal>>,
        refreshes: &mut Refreshes,
    ) {
        tokio::select! {
            biased;
            answer = task => panic!("fit answered before requesting the project view: {answer:?}"),
            request = refreshes.recv() => {
                let (id, thread) = request.unwrap();
                assert_eq!(id, PROJECT);
                assert!(thread.as_deref().is_some_and(|name| name.starts_with("mc-fit-")), "project refresh ran on {thread:?}");
            },
        }
    }

    #[tokio::test]
    async fn a_held_project_refresh_times_out_but_does_not_hold_other_reads() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let mut refreshes = refreshes(&config);
        let reader = reader(&fixture, config.clone(), false).await;
        let mut first = pending_fit(&reader);
        queued(&mut first, &mut refreshes).await;
        let page = reader
            .read("memories.page", json!({"level":"project","owner":PROJECT}))
            .await
            .unwrap();
        assert_eq!(page["owner"], PROJECT);
        assert!(!first.is_finished());

        tokio::time::pause();
        tokio::time::advance(APP_READ_DEADLINE).await;
        assert_eq!(first.await.unwrap().unwrap_err(), fit::pending());
        // Even separate resolves after the first deadline share the outstanding
        // request; the daemon has not answered any of them yet.
        for _ in 0..4 {
            let result = fit_work(&reader, json!({"project":PROJECT})).await;
            assert_eq!(result.unwrap_err(), fit::pending());
            assert!(refreshes.try_recv().is_err());
        }
        tokio::time::resume();

        apply_project(&config, memory_settings(PROJECT_BUDGET));
        let result = answer(&reader, json!({"project":PROJECT})).await;
        assert_eq!(
            result["limit"],
            json!({"tokens":PROJECT_BUDGET,"source":"setting"})
        );
        assert!(refreshes.try_recv().is_err());
    }

    #[tokio::test]
    async fn simultaneous_fits_and_setup_share_the_pending_project_refresh() {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let mut refreshes = refreshes(&config);
        let reader = reader(&fixture, config.clone(), false).await;
        let mut first = pending_fit(&reader);
        queued(&mut first, &mut refreshes).await;
        let mut later = Vec::new();
        for _ in 0..4 {
            let (reply, caller, pending) = fit::Reply::pair();
            reader
                .tx
                .send(Command::Fit(json!({"project":PROJECT}), reply))
                .unwrap();
            later.push((caller, pending));
        }
        assert!(config.loader().unwrap().queue_fit_test_setup(PROJECT));
        reader.session_seen(
            &head(),
            &crate::route::Project {
                id: PROJECT.into(),
                root: fixture.dir.path().display().to_string(),
            },
            "head",
        );
        let (reply, caller, rooted) = fit::Reply::pair();
        reader
            .tx
            .send(Command::Fit(json!({"project":PROJECT}), reply))
            .unwrap();
        later.push((caller, rooted));
        reader.fit_stats().await;
        assert!(refreshes.try_recv().is_err());

        apply_project(&config, memory_settings(PROJECT_BUDGET));
        let first = first.await.unwrap().unwrap();
        assert_eq!(
            first["limit"],
            json!({"tokens":PROJECT_BUDGET,"source":"setting"})
        );
        for (_caller, pending) in later {
            assert_eq!(pending.await.unwrap().unwrap()["limit"], first["limit"]);
        }
        assert!(refreshes.try_recv().is_err());
    }

    async fn assert_refresh_backoff(code: &str, retry_ms: Option<u64>) {
        let fixture = fit_fixture();
        let config = config(&fixture);
        let mut refreshes = refreshes(&config);
        let reader = reader(&fixture, config.clone(), false).await;
        let mut initial = fit_without_caller_timer(&reader);
        queued(&mut initial, &mut refreshes).await;
        let logs = crate::test_log::capture();
        tokio::time::pause();
        // Advance only explicitly while the fit's OS thread finishes its wait.
        let (release_clock, held) = mpsc::channel::<()>();
        let clock = tokio::task::spawn_blocking(move || {
            let _ = held.recv();
        });
        let reject = || {
            let mut error = subc_protocol::ErrorBody::new(code, "project settings not available");
            if let Some(ms) = retry_ms {
                error = error.with_detail(json!({"retry_after_ms":ms}));
            }
            config
                .loader()
                .unwrap()
                .on_project_config_error(PROJECT.into(), ConfigError::Refused(error));
        };
        let fallback = json!({"tokens":USER_BUDGET,"source":"setting_without_project_folder"});
        reject();
        assert_eq!(initial.await.unwrap().unwrap()["limit"], fallback);
        tokio::time::advance(std::time::Duration::from_millis(
            retry_ms.unwrap_or(60_000) - 1,
        ))
        .await;
        let cached = tokio::select! {
            request = refreshes.recv() => panic!("fit retried before the refusal's retry time: {request:?}"),
            result = fit_work(&reader, json!({"project":PROJECT})) => result.unwrap(),
        };
        assert_eq!(cached["limit"], fallback);
        assert!(refreshes.try_recv().is_err());

        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        let mut retry = fit_without_caller_timer(&reader);
        queued(&mut retry, &mut refreshes).await;
        reject();
        assert_eq!(retry.await.unwrap().unwrap()["limit"], fallback);
        drop(release_clock);
        clock.await.unwrap();
        let warnings: Vec<_> = logs
            .text()
            .lines()
            .filter(|line| line.contains("memory fit could not read project settings"))
            .map(str::to_owned)
            .collect();
        assert_eq!(warnings.len(), 1, "{}", logs.text());
        assert!(warnings[0].contains("WARN") && warnings[0].contains(code));
    }

    #[tokio::test]
    async fn a_project_refresh_refusal_uses_the_daemons_retry_time() {
        assert_refresh_backoff("value_invalid", Some(10_000)).await;
    }

    #[tokio::test]
    async fn an_unsupported_project_refresh_backs_off_for_sixty_seconds() {
        assert_refresh_backoff("capability_not_advertised", None).await;
    }
}
