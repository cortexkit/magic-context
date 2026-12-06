use super::fixture_tests::{head, Fixture, PROJECT};
use super::*;
use crate::config::{Config, Loader, SettingsSource};
use futures_util::FutureExt;
use subc_client_rs::config::{
    ConfigError, ConfigLayer, ConfigLayerSnapshot, ConfigStatus, ConfigView,
};

fn managed_reader(fixture: &Fixture) -> (AppRead, Arc<Config>) {
    let dir = fixture.dir.path();
    let config = Arc::new(Config::Files(
        Loader::with_user_path(dir.join("unused.json")).managed(dir),
    ));
    let reader = AppRead::new(Some(dir.join("sessions.db")), Some(dir.join("context.db")));
    reader.session_seen(
        &head(),
        &crate::route::Project {
            id: PROJECT.into(),
            root: dir.display().to_string(),
        },
        "head",
    );
    reader.attach(sessions::Attachment {
        config: config.clone(),
        dreamer: None,
        gate: Arc::default(),
    });
    (reader, config)
}

fn user_settings(model: &str) -> Value {
    json!({
        "embedding":{"provider":"openai-compatible","endpoint":"http://127.0.0.1:9/v1","model":model},
        "dreamer":{"disable":true},
    })
}

fn apply_user(config: &Config, model: &str) {
    config
        .loader()
        .unwrap()
        .config_apply(&ConfigView::new(
            1,
            user_settings(model),
            Default::default(),
            vec![],
            ConfigStatus::Active,
        ))
        .unwrap();
}

fn apply_project(config: &Config) {
    let layers = [
        (ConfigLayer::User, user_settings("machine-model")),
        (
            ConfigLayer::Project,
            json!({"embedding":{"model":"sample-embed"}}),
        ),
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

fn page_params() -> Value {
    json!({"level":"project","owner":PROJECT})
}

fn embedded_in_page(page: &Value) -> Option<&Value> {
    page["memories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == 1)
        .unwrap()
        .get("embedded")
}

async fn get(reader: &AppRead) -> Value {
    reader.read("memories.get", json!({"id":1})).await.unwrap()
}

async fn assert_embedded(reader: &AppRead, expected: Option<bool>) {
    let page = reader.read("memories.page", page_params()).await.unwrap();
    let detail = get(reader).await;
    let expected = expected.map(Value::Bool);
    assert_eq!(embedded_in_page(&page), expected.as_ref());
    assert_eq!(detail["memory"].get("embedded"), expected.as_ref());
}

#[tokio::test(start_paused = true)]
async fn memory_reads_and_the_next_watch_turn_do_not_wait_for_project_settings() {
    let fixture = Fixture::new();
    let (reader, config) = managed_reader(&fixture);
    let mut watch = reader
        .watch("test".into(), json!({"projects":[PROJECT]}))
        .await
        .unwrap();
    assert_eq!(watch.recv().await.unwrap().unwrap()["kind"], "resync");

    // Let the mailbox process just the page and change before checking both replies.
    let release = reader.gate_thread().await;
    let (send, mut response) = oneshot::channel();
    reader
        .tx
        .send(Command::Read("memories.page".into(), page_params(), send))
        .unwrap();
    reader.notifier().changed(Change::project_memories(PROJECT));
    drop(release);
    let after_change = reader.gate_thread().await;
    let pending = response.try_recv().unwrap().unwrap();
    assert_eq!(
        watch.recv().now_or_never().unwrap().unwrap().unwrap()["kind"],
        "memories"
    );
    assert!(matches!(config.settings_source(), SettingsSource::Waiting));
    assert_eq!(embedded_in_page(&pending), None);
    drop(after_change);
    assert_eq!(get(&reader).await["memory"].get("embedded"), None);

    apply_user(&config, "machine-model");
    assert_embedded(&reader, None).await;
    apply_project(&config);
    assert_embedded(&reader, Some(true)).await;

    let mut arrived = reader.read("memories.page", page_params()).await.unwrap();
    for row in arrived["memories"].as_array_mut().unwrap() {
        assert!(row.as_object_mut().unwrap().remove("embedded").is_some());
    }
    arrived["as_of_ms"] = pending["as_of_ms"].clone();
    assert_eq!(arrived, pending);
}

#[tokio::test]
async fn memory_reads_use_the_user_view_after_a_project_refusal() {
    let fixture = Fixture::new();
    let (reader, config) = managed_reader(&fixture);
    config.loader().unwrap().on_project_config_error(
        PROJECT.into(),
        ConfigError::Refused(subc_protocol::ErrorBody::new(
            "value_invalid",
            "invalid project settings",
        )),
    );
    assert_embedded(&reader, None).await;
    assert!(matches!(config.settings_source(), SettingsSource::Waiting));
    apply_user(&config, "sample-embed");
    assert_embedded(&reader, Some(true)).await;
}

#[tokio::test]
async fn memory_reads_use_the_user_view_when_project_settings_are_unsupported() {
    let fixture = Fixture::new();
    let (reader, config) = managed_reader(&fixture);
    config
        .loader()
        .unwrap()
        .on_config_error(&ConfigError::Refused(subc_protocol::ErrorBody::new(
            "capability_not_advertised",
            "no project settings",
        )));
    assert_embedded(&reader, None).await;
    assert!(matches!(config.settings_source(), SettingsSource::Waiting));
    apply_user(&config, "sample-embed");
    assert_embedded(&reader, Some(true)).await;
}

#[tokio::test]
async fn memory_reads_use_the_user_file_when_the_config_gate_is_unsupported() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.dir.path().join("unused.json"),
        user_settings("sample-embed").to_string(),
    )
    .unwrap();
    let (reader, config) = managed_reader(&fixture);
    config.loader().unwrap().config_files();
    assert_embedded(&reader, Some(true)).await;
}

#[tokio::test]
async fn dreamer_status_does_not_wait_for_the_first_user_view() {
    let fixture = Fixture::new();
    let (reader, config) = managed_reader(&fixture);
    let params = json!({"project":PROJECT});
    let pending = reader.read("dreamer.status", params.clone()).await.unwrap();
    assert!(matches!(config.settings_source(), SettingsSource::Waiting));
    assert_eq!(pending["config_source"], "user");
    assert_eq!(pending.get("enabled"), None);
    assert_eq!(pending.get("included"), None);

    apply_user(&config, "machine-model");
    let arrived = reader.read("dreamer.status", params).await.unwrap();
    let mut expected = pending;
    expected["as_of_ms"] = arrived["as_of_ms"].clone();
    expected["enabled"] = json!(false);
    expected["included"] = json!(true);
    assert_eq!(arrived, expected);
}
