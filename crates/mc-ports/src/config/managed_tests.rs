//! Managed settings: where the user tier comes from before and after the
//! daemon answers, the saved view, the one-time rewrite, and the hooks.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use subc_client_rs::config::{
    ConfigAvailability, ConfigLayer, ConfigLayerSnapshot, ConfigState, ConfigStatus, ConfigView,
    Layer, LayerValue, ValidationContext,
};

use super::*;
use crate::config::{Config, Loader};

const OPUS: &str = "anthropic/claude-opus-5-5";

struct Home {
    _root: tempfile::TempDir,
    user: PathBuf,
    data: PathBuf,
}

/// A user file holding `user`, and an empty data folder.
fn home(user: &Value) -> Home {
    let root = tempfile::tempdir().unwrap();
    let user_path = root.path().join("config/magic-context.jsonc");
    fs::create_dir_all(user_path.parent().unwrap()).unwrap();
    fs::write(&user_path, serde_json::to_string_pretty(user).unwrap()).unwrap();
    let data = root.path().join("data");
    fs::create_dir_all(&data).unwrap();
    Home {
        user: user_path,
        data,
        _root: root,
    }
}

/// The view the daemon would deliver for `user`.
fn view(user: Value, generation: u64) -> ConfigView {
    let tuple = super::super::review::schema()
        .review_tuple(
            &[LayerValue::new(Layer::User, user)],
            &ValidationContext::new("magic-context", None),
        )
        .unwrap();
    ConfigView::new(
        generation,
        tuple.effective,
        tuple.sources,
        vec![],
        ConfigStatus::Active,
    )
}

fn threshold(loader: &Loader) -> f64 {
    loader
        .resolve(None, OPUS, 200_000)
        .execute_threshold_percentage
}

fn control_first_wait(loader: &mut Loader) -> std::sync::mpsc::Receiver<FirstWait> {
    let (steps, received) = std::sync::mpsc::channel();
    Arc::get_mut(loader.managed.as_mut().unwrap())
        .unwrap()
        .first_wait_clock = Some(FirstWaitClock {
        now: Mutex::new(Instant::now()),
        steps,
    });
    received
}

fn advance_first_wait(loader: &Loader, by: Duration) {
    let managed = loader.managed.as_ref().unwrap();
    let _state = managed.lock();
    *managed
        .first_wait_clock
        .as_ref()
        .unwrap()
        .now
        .lock()
        .unwrap() += by;
    managed.changed.notify_all();
}

fn first_step(steps: &std::sync::mpsc::Receiver<FirstWait>) -> FirstWait {
    steps.recv_timeout(Duration::from_secs(120)).unwrap()
}

/// The file says 80; every view in these tests says 70; the default is 65.
fn file_at_80() -> Value {
    json!({"execute_threshold_percentage": {"default": 80}})
}

fn refusal(view: ConfigAvailability) -> ConfigState {
    ConfigState::ConfigGated {
        view,
        refusal: subc_protocol::ErrorBody::new("config_gated", "the settings wait for approval"),
    }
}

#[test]
fn unknown_nightly_task_names_are_logged_once_for_a_delivered_view() {
    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    let logs = crate::test_log::capture();
    for generation in [1, 2] {
        // Review rejects unknown names in a proposal. Exercise the module's
        // load path when a view containing one is delivered anyway.
        let mut delivered = view(json!({}), generation);
        delivered.effective["dreamer"]["tasks"]["Refresh-Primers"] = json!({
            "schedule": "{env:MC_TEST_SECRET} {file:private.txt} {vault:private-key}"
        });
        loader.config_apply(&delivered).unwrap();
    }
    let text = logs.text();
    assert_eq!(
        logs.count("unknown nightly task setting dreamer.tasks.Refresh-Primers; ignored"),
        1,
        "{text}"
    );
    for token in ["MC_TEST_SECRET", "private.txt", "private-key"] {
        assert!(!text.contains(token), "{text}");
    }
}

#[test]
fn a_saved_view_is_served_at_once_until_this_runs_view_arrives() {
    let home = home(&file_at_80());
    let first = Loader::with_user_path(home.user.clone()).managed(&home.data);
    first
        .config_apply(&view(
            json!({"execute_threshold_percentage": {"default": 70}}),
            4,
        ))
        .unwrap();
    // The next run starts from the saved view, without waiting and without
    // reading the user file.
    let mut next = Loader::with_user_path(home.user.clone()).managed(&home.data);
    let steps = control_first_wait(&mut next);
    assert_eq!(threshold(&next), 70.0);
    assert_eq!(next.settings_source().as_str(), "saved_view");
    assert_eq!(first_step(&steps), FirstWait::Skipped);
    // A refusal leaves the approved view in force.
    next.on_config_state(&refusal(ConfigAvailability::NoApprovedConfig));
    assert_eq!(threshold(&next), 70.0);
    next.config_apply(&view(
        json!({"execute_threshold_percentage": {"default": 75}}),
        5,
    ))
    .unwrap();
    assert_eq!(threshold(&next), 75.0);
}

#[test]
fn the_first_run_waits_for_the_daemons_first_view() {
    let home = home(&file_at_80());
    let mut loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    let steps = control_first_wait(&mut loader);
    std::thread::scope(|scope| {
        let resolve = scope.spawn(|| threshold(&loader));
        assert_eq!(
            first_step(&steps),
            FirstWait::Entered(Duration::from_secs(5))
        );
        loader
            .config_apply(&view(
                json!({"execute_threshold_percentage": {"default": 70}}),
                1,
            ))
            .unwrap();
        assert_eq!(resolve.join().unwrap(), 70.0);
    });
}

#[test]
fn a_refusal_with_no_approved_view_serves_the_defaults_not_the_file() {
    let home = home(&file_at_80());
    let mut loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    let steps = control_first_wait(&mut loader);
    std::thread::scope(|scope| {
        let resolve = scope.spawn(|| threshold(&loader));
        assert_eq!(
            first_step(&steps),
            FirstWait::Entered(Duration::from_secs(5))
        );
        loader.on_config_state(&refusal(ConfigAvailability::NoApprovedConfig));
        assert_eq!(resolve.join().unwrap(), 65.0);
    });
    // Even a read whose values were discarded would populate the file cache.
    assert!(!loader.cache.lock().unwrap().contains_key(&home.user));
    // A view approved later replaces the defaults.
    loader
        .config_apply(&view(
            json!({"execute_threshold_percentage": {"default": 70}}),
            2,
        ))
        .unwrap();
    assert_eq!(threshold(&loader), 70.0);
}

#[test]
fn no_answer_within_the_wait_serves_the_defaults() {
    let home = home(&file_at_80());
    let mut loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    let steps = control_first_wait(&mut loader);
    std::thread::scope(|scope| {
        let resolve = scope.spawn(|| threshold(&loader));
        assert_eq!(
            first_step(&steps),
            FirstWait::Entered(Duration::from_secs(5))
        );
        advance_first_wait(&loader, Duration::from_millis(4_999));
        assert_eq!(
            first_step(&steps),
            FirstWait::Entered(Duration::from_millis(1))
        );
        advance_first_wait(&loader, Duration::from_millis(1));
        assert_eq!(first_step(&steps), FirstWait::Expired);
        assert_eq!(resolve.join().unwrap(), 65.0);
    });
    assert_eq!(loader.settings_source().as_str(), "defaults");
    assert!(!loader.cache.lock().unwrap().contains_key(&home.user));
    // It waits once: later resolutions don't wait again.
    assert_eq!(threshold(&loader), 65.0);
    assert_eq!(first_step(&steps), FirstWait::Skipped);
}

#[test]
fn a_daemon_without_a_config_gate_has_the_user_file_read() {
    let home = home(&json!({"execute_threshold_percentage": {"default": 80}, "clock_note": "off"}));
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader.config_files();
    assert_eq!(loader.settings_source().as_str(), "file");
    let settings = loader.resolve(None, OPUS, 200_000);
    assert_eq!(settings.execute_threshold_percentage, 80.0);
    // The file is read in the managed shape: `clock_note: "off"` switches
    // the clock note off.
    assert_eq!(settings.clock_note, None);
}

fn project_view(id: &str, layers: &[(ConfigLayer, &str)]) -> ConfigView {
    let layers = layers
        .iter()
        .map(|(layer, bytes)| {
            ConfigLayerSnapshot::file(
                crate::MODULE_ID,
                layer.clone(),
                "/test/settings.jsonc",
                Some(bytes.as_bytes().to_vec()),
            )
        })
        .collect();
    let mut view = ConfigView::new(
        0,
        json!({"execute_threshold_percentage": {"default": 42}}),
        Default::default(),
        layers,
        ConfigStatus::Unstamped,
    );
    view.project_id = Some(id.to_owned());
    view
}

fn project_config(loader: &Loader, id: &str) -> crate::config::pass_settings::Settings {
    loader.resolve_for_project(None, Some(id), OPUS, 200_000)
}

#[test]
fn delivered_project_config_raises_threshold_only_for_its_project() {
    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader
        .config_apply(&view(
            json!({"execute_threshold_percentage":{"default":70}}),
            1,
        ))
        .unwrap();
    loader.config_apply(&project_view("pj-a", &[
        (ConfigLayer::User, r#"{"execute_threshold_percentage":{"default":70}}"#),
        (ConfigLayer::Project, "{ // keep later pressure local to this project\n\"execute_threshold_percentage\":{\"default\":85},\n}"),
    ])).unwrap();
    assert_eq!(
        project_config(&loader, "pj-a").execute_threshold_percentage,
        85.0
    );
    assert_eq!(
        project_config(&loader, "pj-b").execute_threshold_percentage,
        70.0
    );
    assert_eq!(threshold(&loader), 70.0);
}

#[test]
fn lower_project_threshold_does_not_drop_its_other_settings() {
    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader
        .config_apply(&project_view(
            "pj-a",
            &[
                (
                    ConfigLayer::User,
                    r#"{"execute_threshold_percentage":{"default":80}}"#,
                ),
                (
                    ConfigLayer::Project,
                    r#"{"execute_threshold_percentage":{"default":70},"memory":{"enabled":false}}"#,
                ),
            ],
        ))
        .unwrap();
    let config = project_config(&loader, "pj-a");
    assert_eq!(config.execute_threshold_percentage, 80.0);
    assert!(!config.memory_enabled);
}

#[test]
fn workspace_then_project_applies_the_same_rules_at_each_tier() {
    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader.config_apply(&project_view("pj-a", &[
        (ConfigLayer::Project, r#"{"execute_threshold_percentage":{"anthropic/claude-opus-5-5":75},"protected_tokens":{"kind":"tokens","tokens":20000},"history_budget_percentage":0.3,"rerank":{"enabled":true}}"#),
        (ConfigLayer::Workspace, r#"{"execute_threshold_percentage":{"default":82},"protected_tokens":{"kind":"tokens","tokens":30000},"history_budget_percentage":0.2,"rerank":{"enabled":false}}"#),
        (ConfigLayer::User, r#"{"execute_threshold_percentage":{"default":70}}"#),
    ])).unwrap();
    let config = project_config(&loader, "pj-a");
    assert_eq!(config.execute_threshold_percentage, 82.0);
    assert_eq!(config.protected_tokens, Some(30_000));
    assert_eq!(config.history_budget_percentage, 0.3);
    assert!(matches!(
        config.rerank,
        crate::config::rerank::Reranker::Off
    ));
}

/// `rerank.provider: "off"` is how the 0.49 plugin's project files switch
/// reranking off. Only a project's file may have it.
#[test]
fn an_old_project_file_still_switches_reranking_off() {
    let old = r#"{"rerank":{"provider":"off"}}"#;
    let schema = subc_config::Schema::new(crate::config::settings_catalog().clone()).unwrap();
    for (layer, taken) in [
        (Layer::User, false),
        (Layer::Workspace, false),
        (Layer::Project, true),
    ] {
        let reviewed = schema.review_tuple(
            &[LayerValue::new(layer, serde_json::from_str(old).unwrap())],
            &ValidationContext::new(crate::MODULE_ID, Some("pj-0123456789abcdef".into())),
        );
        assert_eq!(reviewed.is_ok(), taken, "{layer:?}: {reviewed:?}");
    }

    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader
        .config_apply(&project_view(
            "pj-a",
            &[(ConfigLayer::User, "{}"), (ConfigLayer::Project, old)],
        ))
        .unwrap();
    assert!(matches!(
        project_config(&loader, "pj-a").rerank,
        crate::config::rerank::Reranker::Off
    ));
}

#[test]
fn only_an_unsupported_config_refusal_falls_back_globally() {
    for code in ["unknown_control_op", "capability_not_advertised"] {
        let home = home(&file_at_80());
        let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
        loader
            .config_apply(&view(
                json!({"execute_threshold_percentage":{"default":70}}),
                1,
            ))
            .unwrap();
        for id in ["pj-a", "pj-b"] {
            loader
                .config_apply(&project_view(
                    id,
                    &[(
                        ConfigLayer::Project,
                        r#"{"execute_threshold_percentage":{"default":85}}"#,
                    )],
                ))
                .unwrap();
        }
        assert!(loader.project_settings_available());
        loader.on_config_error(&ConfigError::Refused(subc_protocol::ErrorBody::new(
            code,
            "unsupported",
        )));
        assert!(!loader.project_settings_available());
        for id in ["pj-a", "pj-b"] {
            assert_eq!(
                project_config(&loader, id).execute_threshold_percentage,
                70.0
            );
        }
    }
}

fn refused(code: &str) -> ConfigError {
    ConfigError::Refused(subc_protocol::ErrorBody::new(code, "invalid file"))
}

const MEMORY_OFF: &[(ConfigLayer, &str)] = &[
    (ConfigLayer::User, r#"{"memory":{"enabled":true}}"#),
    (
        ConfigLayer::Project,
        "{ // no memories in this project\n\"memory\":{\"enabled\":false},}",
    ),
];

/// A project's settings outlive a restart, whether the daemon then refuses
/// the file or hasn't answered, until a good view replaces them.
#[test]
fn a_projects_last_good_view_is_saved_for_the_next_start() {
    let home = home(&file_at_80());
    let start = || Loader::with_user_path(home.user.clone()).managed(&home.data);
    let memory = |loader: &Loader, id: &str| project_config(loader, id).memory_enabled;
    let first = start();
    first.config_apply(&view(json!({}), 1)).unwrap();
    first
        .config_apply(&project_view("pj-a", MEMORY_OFF))
        .unwrap();
    assert!(!memory(&first, "pj-a"));
    // The general view stays as an older build reads it.
    let general: Value =
        serde_json::from_slice(&fs::read(home.data.join(VIEW_FILE)).unwrap()).unwrap();
    assert_eq!(general["format"], 1);
    assert!(general.get("projects").is_none());

    let next = start();
    assert!(!memory(&next, "pj-a"), "before the daemon answers");
    assert!(
        memory(&next, "pj-b"),
        "another project has its own settings"
    );
    assert!(!memory(
        &Loader::with_user_path(home.user.clone()).managed_offline(&home.data),
        "pj-a"
    ));
    next.on_project_config_error("pj-a".into(), refused("value_invalid"));
    assert!(!memory(&next, "pj-a"), "after a refusal");
    assert!(!memory(&start(), "pj-a"), "a refusal is not saved");

    next.config_apply(&project_view(
        "pj-a",
        &[(ConfigLayer::Project, r#"{"memory":{"enabled":true}}"#)],
    ))
    .unwrap();
    assert!(memory(&next, "pj-a"));
    assert!(memory(&start(), "pj-a"));
}

/// The daemon can be late with one project's settings, or refuse them. What
/// the person has changed for all projects since then applies there as well.
#[test]
fn an_older_project_view_takes_the_persons_newer_settings() {
    let home = home(&file_at_80());
    let start = || Loader::with_user_path(home.user.clone()).managed(&home.data);
    let first = start();
    let on = json!({"memory": {"enabled": true}});
    first.config_apply(&view(on, 1)).unwrap();
    first
        .config_apply(&project_view(
            "pj-a",
            &[
                (ConfigLayer::User, r#"{"memory":{"enabled":true}}"#),
                (
                    ConfigLayer::Project,
                    r#"{"execute_threshold_percentage":{"default":85}}"#,
                ),
            ],
        ))
        .unwrap();
    first
        .config_apply(&view(json!({"memory": {"enabled": false}}), 2))
        .unwrap();

    let restarted = start();
    first.on_project_config_error("pj-a".into(), refused("value_invalid"));
    for (case, loader) in [("restarted", &restarted), ("refused", &first)] {
        let settings = project_config(loader, "pj-a");
        assert!(!settings.memory_enabled, "{case}");
        assert_eq!(settings.execute_threshold_percentage, 85.0, "{case}");
    }
}

/// After a start the project's view can be there first. It then knows more
/// than the general view from the run before.
#[test]
fn a_new_project_view_counts_before_the_saved_general_one() {
    let home = home(&file_at_80());
    let start = || Loader::with_user_path(home.user.clone()).managed(&home.data);
    start()
        .config_apply(&view(json!({"memory": {"enabled": true}}), 1))
        .unwrap();
    let next = start();
    next.config_apply(&project_view(
        "pj-a",
        &[(ConfigLayer::User, r#"{"memory":{"enabled":false}}"#)],
    ))
    .unwrap();
    assert!(!project_config(&next, "pj-a").memory_enabled);
}

#[test]
fn a_project_the_daemon_does_not_know_leaves_no_settings_behind() {
    let home = home(&file_at_80());
    let start = || Loader::with_user_path(home.user.clone()).managed(&home.data);
    let loader = start();
    loader.config_apply(&view(json!({}), 1)).unwrap();
    for id in ["pj-a", "pj-b"] {
        loader.config_apply(&project_view(id, MEMORY_OFF)).unwrap();
    }
    loader.on_project_config_error("pj-a".into(), refused("unknown_project"));
    for loader in [loader, start()] {
        assert!(project_config(&loader, "pj-a").memory_enabled);
        assert!(!project_config(&loader, "pj-b").memory_enabled);
    }
}

/// An unreadable file counts as no saved view, with one warning, and the
/// next good view replaces it.
#[test]
fn unreadable_saved_project_views_count_as_absent() {
    let home = home(&file_at_80());
    let path = home.data.join(PROJECT_VIEWS_FILE);
    for damaged in ["{", r#"{"format": 2, "projects": {}}"#] {
        fs::write(&path, damaged).unwrap();
        let logs = crate::test_log::capture();
        let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
        loader.config_apply(&view(json!({}), 1)).unwrap();
        assert!(project_config(&loader, "pj-a").memory_enabled);
        assert_eq!(
            logs.count("the saved settings of the projects cannot be read"),
            1,
            "{}",
            logs.text()
        );
        drop(logs);
        loader
            .config_apply(&project_view("pj-a", MEMORY_OFF))
            .unwrap();
        let next = Loader::with_user_path(home.user.clone()).managed(&home.data);
        assert!(!project_config(&next, "pj-a").memory_enabled);
    }
}

/// A daemon without managed settings delivers nothing for a project either,
/// so what an earlier one delivered must not stay in force for good.
#[test]
fn a_daemon_without_a_config_gate_ends_the_saved_project_views() {
    let home = home(&file_at_80());
    Loader::with_user_path(home.user.clone())
        .managed(&home.data)
        .config_apply(&project_view("pj-a", MEMORY_OFF))
        .unwrap();
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    assert!(!project_config(&loader, "pj-a").memory_enabled);
    loader.config_files();
    let settings = project_config(&loader, "pj-a");
    assert!(settings.memory_enabled);
    assert_eq!(settings.execute_threshold_percentage, 80.0);
}

#[test]
fn a_broken_project_file_keeps_last_good_and_other_projects_still_resolve() {
    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader
        .config_apply(&view(
            json!({"execute_threshold_percentage":{"default":70}}),
            1,
        ))
        .unwrap();
    loader
        .config_apply(&project_view(
            "pj-a",
            &[(
                ConfigLayer::Project,
                r#"{"execute_threshold_percentage":{"default":85},"memory":{"enabled":false}}"#,
            )],
        ))
        .unwrap();
    for code in ["value_invalid", "bound_violated", "layer_forbidden"] {
        loader.on_project_config_error("pj-a".into(), refused(code));
    }
    assert!(loader.project_settings_available());
    let kept = project_config(&loader, "pj-a");
    assert_eq!(kept.execute_threshold_percentage, 85.0);
    assert!(!kept.memory_enabled, "memory stays off for the project");
    assert_eq!(
        project_config(&loader, "pj-b").execute_threshold_percentage,
        70.0
    );
    loader
        .config_apply(&project_view(
            "pj-c",
            &[(
                ConfigLayer::Project,
                r#"{"execute_threshold_percentage":{"default":90}}"#,
            )],
        ))
        .unwrap();
    assert_eq!(
        project_config(&loader, "pj-c").execute_threshold_percentage,
        90.0
    );
}

#[test]
fn a_command_without_the_daemon_serves_the_saved_view_or_the_defaults_at_once() {
    let home = home(&file_at_80());
    let mut offline = Loader::with_user_path(home.user.clone()).managed_offline(&home.data);
    let steps = control_first_wait(&mut offline);
    assert_eq!(threshold(&offline), 65.0);
    assert_eq!(first_step(&steps), FirstWait::Skipped);
    Loader::with_user_path(home.user.clone())
        .managed(&home.data)
        .config_apply(&view(
            json!({"execute_threshold_percentage": {"default": 70}}),
            3,
        ))
        .unwrap();
    let mut offline = Loader::with_user_path(home.user.clone()).managed_offline(&home.data);
    let steps = control_first_wait(&mut offline);
    assert_eq!(threshold(&offline), 70.0);
    assert_eq!(first_step(&steps), FirstWait::Skipped);
}

#[test]
fn each_applied_view_is_saved_whole_or_not_at_all() {
    let home = home(&file_at_80());
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    loader
        .config_apply(&view(
            json!({"execute_threshold_percentage": {"default": 70}, "embedding": {"api_key": {"kind": "vault", "key": {"vault_ref": "openai"}}}}),
            7,
        ))
        .unwrap();
    let saved: Value =
        serde_json::from_slice(&fs::read(home.data.join(VIEW_FILE)).unwrap()).unwrap();
    assert_eq!(saved["generation"], 7);
    assert_eq!(
        saved["effective"]["execute_threshold_percentage"]["default"],
        70
    );
    assert_eq!(
        saved["sources"]["/execute_threshold_percentage/default"],
        "user"
    );
    // Only the saved view is left in the folder, no temporary file.
    let names: Vec<_> = fs::read_dir(&home.data)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [VIEW_FILE]);
    // A view that can't be saved is refused, and the one in force stays.
    let blocked = home.data.join("blocked");
    fs::write(&blocked, "a file where the folder should be").unwrap();
    let stuck = Loader::with_user_path(home.user.clone()).managed(&blocked);
    stuck.config_files();
    assert!(stuck
        .config_apply(&view(
            json!({"execute_threshold_percentage": {"default": 75}}),
            8
        ))
        .is_err());
    assert_eq!(threshold(&stuck), 80.0);
}

#[test]
fn the_declaration_names_the_schema_and_the_user_file() {
    let home = home(&json!({}));
    let declaration = Loader::with_user_path(home.user.clone())
        .managed(&home.data)
        .config_declaration()
        .unwrap();
    assert_eq!(&declaration.schema, super::super::review::schema_value());
    assert_eq!(declaration.user_file, home.user.to_string_lossy());
    assert!(declaration.project_dirs.is_empty());
    // A loader that reads files declares nothing.
    assert!(Loader::with_user_path(home.user.clone())
        .config_declaration()
        .is_none());
}

#[test]
fn declared_settings_fingerprints() {
    use sha2::{Digest, Sha256};

    let data = tempfile::tempdir().unwrap();
    // The request includes the user file path. Keep it fixed so changes to
    // the serialized request are distinguishable from temporary paths.
    let declaration = Loader::with_user_path("/fixture/config.jsonc".into())
        .managed(data.path())
        .config_declaration()
        .unwrap();
    let bytes = serde_json::to_vec(&declaration).unwrap();
    let schema = subc_client_rs::config::Schema::new(declaration.schema).unwrap();
    println!(
        "config.declare: {} bytes, sha256:{:x}",
        bytes.len(),
        Sha256::digest(&bytes)
    );
    println!("canonical schema digest: {}", schema.digest().unwrap());
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn the_rewrite_converts_once_keeps_the_comments_and_saves_the_old_bytes() {
    let home = home(&json!({}));
    let old = "{\n  // Summarize later.\n  \"execute_threshold_percentage\": 70,\n  \"clock_note\": false, // quiet\n  \"no_setting\": \"5m\"\n}\n";
    fs::write(&home.user, old).unwrap();
    let Rewrite::Rewritten(saved) = rewrite_0_49(&home.user, &home.data) else {
        panic!("not rewritten");
    };
    assert_eq!(
        read(&home.user),
        "{\n  // Summarize later.\n  \"execute_threshold_percentage\": {\n    \"default\": 70\n  },\n  \"clock_note\": \"off\" // quiet\n}\n"
    );
    assert!(saved.starts_with(home.data.join(BACKUP_FOLDER)));
    assert_eq!(read(&saved), old);
    // No temporary file is left beside the user file.
    let names: Vec<_> = fs::read_dir(home.user.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["magic-context.jsonc"]);
    // The second start finds nothing to convert.
    assert_eq!(rewrite_0_49(&home.user, &home.data), Rewrite::Unchanged);
    assert_eq!(
        fs::read_dir(home.data.join(BACKUP_FOLDER)).unwrap().count(),
        1
    );
}

#[test]
fn a_file_with_nothing_to_convert_or_a_syntax_issue_is_left_untouched() {
    let home = home(&json!({}));
    for text in [
        "{\n  // Nothing to do.\n  \"clock_note\": \"1h\"\n}\n",
        "{\n  \"clock_note\": false\n  \"language\": \"en\"\n}\n",
    ] {
        fs::write(&home.user, text).unwrap();
        let modified = fs::metadata(&home.user).unwrap().modified().unwrap();
        let rewrite = rewrite_0_49(&home.user, &home.data);
        assert!(
            matches!(rewrite, Rewrite::Unchanged | Rewrite::Refused(_)),
            "{rewrite:?}"
        );
        assert_eq!(read(&home.user), text);
        assert_eq!(
            fs::metadata(&home.user).unwrap().modified().unwrap(),
            modified
        );
        assert!(!home.data.join(BACKUP_FOLDER).exists());
    }
    let Rewrite::Refused(why) = rewrite_0_49(&home.user, &home.data) else {
        panic!("a syntax issue is refused");
    };
    assert!(why.contains("syntax issue at 3:"), "{why}");
    fs::remove_file(&home.user).unwrap();
    assert_eq!(rewrite_0_49(&home.user, &home.data), Rewrite::Missing);
}

#[test]
fn a_repeated_key_to_remove_or_rename_refuses_the_whole_rewrite() {
    let home = home(&json!({}));
    for (text, key) in [
        (r#"{"no_setting":"5m","no_setting":"1h"}"#, "/no_setting"),
        (
            r#"{"dreamer":{"tasks":{"keeper":{"apply_min_confidence":90,"apply_min_confidence":101}}}}"#,
            "/dreamer/tasks/keeper/apply_min_confidence",
        ),
    ] {
        fs::write(&home.user, text).unwrap();
        let rewrite = rewrite_0_49(&home.user, &home.data);
        let Rewrite::Refused(why) = rewrite else {
            panic!("expected a refusal for {key}, got {rewrite:?}");
        };
        assert!(
            why.contains(&format!("{key} is written more than once")),
            "{why}"
        );
        assert!(
            why.contains("Remove the extra copies and restart Magic Context"),
            "{why}"
        );
        assert_eq!(read(&home.user), text);
        assert!(!home.data.join(BACKUP_FOLDER).exists());
    }
}

#[cfg(unix)]
#[test]
fn a_linked_user_file_is_rewritten_where_it_points() {
    let home = home(&json!({}));
    let target = home.data.join("dotfiles-magic-context.jsonc");
    fs::write(&target, "{\"clock_note\": false}").unwrap();
    fs::remove_file(&home.user).unwrap();
    std::os::unix::fs::symlink(&target, &home.user).unwrap();
    assert!(matches!(
        rewrite_0_49(&home.user, &home.data),
        Rewrite::Rewritten(_)
    ));
    assert!(fs::symlink_metadata(&home.user)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(read(&target), "{\"clock_note\": \"off\"}");
}

/// Settings a person made for the 0.49 plugin, which reads the same file.
const PLUGIN_FILE: &str =
    include_str!("../../../mc-module/testdata/plugin-user-settings/magic-context.jsonc");

#[path = "managed_own_file_tests.rs"]
mod own_file;

#[test]
fn a_plugin_users_file_stays_byte_for_byte_and_nothing_is_declared() {
    let home = home(&json!({}));
    fs::write(&home.user, PLUGIN_FILE).unwrap();
    for _ in 0..2 {
        let loader = Loader::with_user_path(home.user.clone()).start_managed(&home.data);
        assert_eq!(read(&home.user), PLUGIN_FILE);
        assert!(loader.config_declaration().is_none());
        // The daemon's file fallback must not bypass the opt-out allow-list.
        loader.config_files();
        assert_eq!(threshold(&loader), 65.0);
    }
    assert!(!home.data.join(BACKUP_FOLDER).exists());
}

#[test]
fn settings_approved_before_the_plugin_came_stay_in_force() {
    let home = home(&json!({}));
    Loader::with_user_path(home.user.clone())
        .managed(&home.data)
        .config_apply(&view(json!({"history_budget_percentage": 0.3}), 4))
        .unwrap();
    fs::write(&home.user, PLUGIN_FILE).unwrap();
    let loader = Loader::with_user_path(home.user.clone()).start_managed(&home.data);
    assert!(loader.config_declaration().is_none());
    assert!(loader.settings_source() == SettingsSource::SavedBesidePlugin);
    // Without a declaration the daemon has no project settings either.
    assert!(!loader.project_settings_available());
    assert_eq!(read(&home.user), PLUGIN_FILE);
    assert_eq!(
        loader
            .resolve(None, OPUS, 200_000)
            .history_budget_percentage,
        0.3
    );
}

#[test]
fn dreamer_status_includes_opt_outs_beside_the_plugin() {
    let home = home(&json!({}));
    let loader = Loader::with_user_path(home.user.clone()).managed(&home.data);
    assert_eq!(Config::Files(loader).dreamer_status("pj-test"), None);

    Loader::with_user_path(home.user.clone())
        .managed(&home.data)
        .config_apply(&view(json!({"dreamer":{"enabled":true}}), 4))
        .unwrap();
    let legacy = r#"{"historian":{"opencode":{"model":"p/m"}},"dreamer":{"disable":true}}"#;
    fs::write(&home.user, legacy).unwrap();
    let loader = Loader::with_user_path(home.user.clone()).start_managed(&home.data);
    assert!(loader.config_declaration().is_none());
    let config = Config::Files(loader);
    assert!(config.dreamer().is_none());
    assert!(!config.resolve(None, OPUS, 200_000).observes_person);
    assert_eq!(read(&home.user), legacy);
    assert_eq!(config.dreamer_status("pj-test"), Some((false, true)));
}

#[test]
fn unconverted_plugin_file_cannot_restart_a_task_switched_off_there() {
    let home = home(&json!({}));
    Loader::with_user_path(home.user.clone()).managed(&home.data)
        .config_apply(&view(json!({"dreamer": {"tasks": {
            "reflect-events": {"schedule": "1 2 * * *"}, "refresh-primers": {"schedule": "3 4 * * *"},
            "maintain-docs": {"schedule": "5 6 * * *"}
        }}}), 4)).unwrap();
    let text = r#"{"dreamer":{"tasks":{
        "retrospective":{"schedule":""},"promote-primers":{"schedule":""},
        "maintain-docs":{"schedule":""},"verify":{"schedule":""},"verify-broad":{"schedule":""}
    }}}"#;
    fs::write(&home.user, text).unwrap();
    let loader = Loader::with_user_path(home.user.clone()).start_managed(&home.data);
    assert!(loader.config_declaration().is_none());
    let settings = Config::Files(loader)
        .dreamer()
        .expect("only the selected tasks are off");
    for kind in [
        "reflect-events",
        "refresh-primers",
        "maintain-docs",
        "keeper",
    ] {
        assert_eq!(
            settings.schedules.get(kind).map(String::as_str),
            Some(""),
            "{kind}"
        );
    }
    assert_eq!(read(&home.user), text);
}

#[test]
fn unreadable_task_inventory_defers_rewrite_until_a_readable_start() {
    let home = home(&json!({}));
    let database =
        crate::context_db::ContextDb::create_for_tests(&home.data.join("mc.db")).unwrap();
    let text = r#"{"dreamer":{"tasks":{"verify":{"schedule":"15 4 * * *"},"map-memories":{"schedule":""}}}}"#;
    fs::write(&home.user, text).unwrap();
    let record = crate::memory_profile::task_kinds::RECORD_KEY;
    database
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO schema_migrations_meta (key, value) VALUES (?1, 'not json')",
                [record],
            )
        })
        .unwrap();
    let inventory = crate::memory_profile::task_kinds::checked_installed_kinds;
    let logs = crate::test_log::capture();
    let loader = Loader::with_user_path(home.user.clone());
    let unavailable = database.with_connection(|conn| inventory(conn));
    assert!(unavailable.is_none());
    loader.start_managed_with_task_inventory(&home.data, unavailable);
    assert_eq!(read(&home.user), text);
    assert_eq!(logs.count("put off settings conversion"), 1);
    assert_eq!(logs.count("no installed memory pack runs"), 0);

    database
        .with_connection(|conn| {
            crate::memory_profile::task_kinds::record(
                conn,
                &["verify".into()].into_iter().collect(),
            )
        })
        .unwrap();
    Loader::with_user_path(home.user.clone()).start_managed_with_task_inventory(
        &home.data,
        database.with_connection(|conn| inventory(conn)),
    );
    let saved: Value = serde_json::from_str(&read(&home.user)).unwrap();
    assert_eq!(
        saved["dreamer"]["tasks"],
        json!({"verify":{"schedule":"15 4 * * *"}})
    );
    assert_eq!(
        logs.count("the settings name a nightly task that no installed memory pack runs"),
        1
    );
}

#[test]
fn approved_settings_only_yield_to_permitted_opt_outs_beside_the_plugin() {
    let home = home(&json!({}));
    let approved = view(
        json!({"execute_threshold_percentage": {"default": 70},
            "memory": {"injection_budget_tokens": 6500, "auto_promote": true,
                "auto_search": {"enabled": true}, "git_commit_indexing": {"enabled": true}},
            "mural": {"enabled": true}, "caveman_text_compression": {"enabled": false},
            "commit_cluster_trigger": {"enabled": true}, "embedding": {"provider": "synapse"}
        }),
        4,
    );
    Loader::with_user_path(home.user.clone())
        .managed(&home.data)
        .config_apply(&approved)
        .unwrap();
    fs::write(&home.user, r#"{
        "execute_threshold_percentage": 88, "dreamer": {"disable": true, "inject_docs": false},
        "memory": {"enabled": false, "auto_promote": false, "auto_search": {"enabled": false},
            "injection_budget_tokens": 9999, "git_commit_indexing": {"enabled": false}},
        "mural": {"enabled": false}, "caveman_text_compression": {"enabled": true},
        "commit_cluster_trigger": {"enabled": false},
        "embedding": {"provider": "off", "endpoint": "https://disallowed.example", "api_key": "never-logged-credential"},
        "rerank": {"provider": "off"}
    }"#).unwrap();
    let logs = crate::test_log::capture();
    let config = Config::Files(Loader::with_user_path(home.user.clone()).start_managed(&home.data));
    let settings = config.resolve(None, OPUS, 200_000);
    assert!(config.dreamer().is_none());
    for (name, enabled) in [
        ("memory", settings.memory_enabled),
        ("auto_promote", settings.auto_promote),
        ("auto_search", settings.auto_search.enabled),
        ("git_commits", settings.git_commits_enabled),
        ("mural", settings.mural_enabled),
        ("project_docs", settings.project_docs_enabled),
    ] {
        assert!(!enabled, "{name} stayed enabled");
    }
    assert!(settings.caveman.is_none());
    assert!(settings.commit_clusters.is_none());
    assert!(settings.embedding.is_none());
    assert!(matches!(
        settings.rerank,
        crate::config::rerank::Reranker::Off
    ));
    assert_eq!(settings.execute_threshold_percentage, 70.0);
    assert_eq!(settings.memory_budget_tokens, 6500);
    assert!(!logs.text().contains("never-logged-credential"));
    assert!(!logs.text().contains("disallowed.example"));
}

#[test]
fn legacy_project_only_supplies_project_layer_opt_outs() {
    let home = home(&json!({}));
    let user = r#"{"historian":{"opencode":{"model":"p/m"}}}"#;
    fs::write(&home.user, user).unwrap();
    let root = home.data.join("project");
    fs::create_dir_all(root.join(".cortexkit")).unwrap();
    fs::write(
        root.join(".cortexkit/magic-context.jsonc"),
        r#"{
        "dreamer":{"disable":true,"inject_docs":false},"embedding":{"provider":"off"},
        "memory":{"enabled":false},"rerank":{"provider":"off"}
    }"#,
    )
    .unwrap();
    let config = Config::Files(Loader::with_user_path(home.user.clone()).start_managed(&home.data));
    let root = root.to_str().unwrap();
    for settings in [
        config.resolve(Some(root), OPUS, 200_000),
        config
            .resolve_for_fit(Some(root), "p", Instant::now())
            .unwrap()
            .0,
        config
            .resolve_for_project_now(root, "p", OPUS, 200_000)
            .unwrap(),
    ] {
        assert!(!settings.project_docs_enabled);
        assert!(!settings.memory_enabled);
        assert!(matches!(
            settings.rerank,
            crate::config::rerank::Reranker::Off
        ));
    }
    assert!(config.dreamer().is_some());
    assert!(config.resolve(None, OPUS, 200_000).project_docs_enabled);
}

#[test]
fn invalid_plugin_settings_never_apply_partial_opt_outs_or_log_the_text() {
    let home = home(&json!({}));
    fs::write(
        home.data.join(crate::storage_paths::PREVIOUS_CONTEXT_DB),
        b"",
    )
    .unwrap();
    let text = r#"{"memory":{"enabled":false},"secret":"unapproved-contents-not-for-logs" NO}"#;
    fs::write(&home.user, text).unwrap();
    let logs = crate::test_log::capture();
    let config = Config::Files(Loader::with_user_path(home.user.clone()).start_managed(&home.data));
    assert!(config.resolve(None, OPUS, 200_000).memory_enabled);
    assert!(config.resolve(None, OPUS, 200_000).memory_enabled);
    assert_eq!(logs.count("could not read opt-outs"), 1);
    assert!(!logs.text().contains("unapproved-contents-not-for-logs"));
    assert_eq!(read(&home.user), text);
}

#[test]
fn beside_the_plugins_store_only_settings_of_ck_mcs_own_are_converted() {
    let home = home(&json!({}));
    let store = home.data.join(crate::storage_paths::PREVIOUS_CONTEXT_DB);
    // Settings that both read, or that neither is known to have.
    for shared in [
        r#"{"protected_tokens": 20000}"#,
        r#"{"rerank": {"provider": "off"}}"#,
        r#"{"embedding": {"provider": "local"}}"#,
        r#"{"dreamer": {"tasks": {"curate": {"schedule": "never"}}}}"#,
        r#"{"from_a_newer_plugin": true, "clock_note": false}"#,
        // A name that only begins like one of ck-mc's own.
        r#"{"clock_notes": false}"#,
    ] {
        fs::write(&store, b"").unwrap();
        fs::write(&home.user, shared).unwrap();
        assert_eq!(
            rewrite_0_49(&home.user, &home.data),
            Rewrite::LeftToThePlugin,
            "{shared}"
        );
        assert_eq!(read(&home.user), shared);
        fs::remove_file(&store).unwrap();
        assert!(
            matches!(rewrite_0_49(&home.user, &home.data), Rewrite::Rewritten(_)),
            "{shared}"
        );
    }
    fs::write(&store, b"").unwrap();
    for (own, converted) in [
        (r#"{"clock_note": false}"#, r#"{"clock_note": "off"}"#),
        (
            r#"{"language": "de", "rerank_backend": {"provider": "other"}}"#,
            r#"{"language": "de", "rerank_backend": {"provider": "synapse"}}"#,
        ),
    ] {
        fs::write(&home.user, own).unwrap();
        assert!(matches!(
            rewrite_0_49(&home.user, &home.data),
            Rewrite::Rewritten(_)
        ));
        assert_eq!(read(&home.user), converted);
    }
}

/// The plugin's setup writes its settings before the plugin's first start
/// makes the store.
#[test]
fn a_setting_only_the_plugin_has_tells_of_it_without_its_store() {
    let home = home(&json!({}));
    for text in [
        r#"{"historian": {"opencode": {"model": "p/small"}}}"#,
        r#"{"compaction": {"enabled": false}}"#,
        r#"{"temporal_awareness": true}"#,
        r#"{"dreamer": {"disable": true}}"#,
        r#"{"dreamer": {"tasks": {"retrospective": {"schedule": "0 5 * * *"}}}}"#,
        r#"{"dreamer": {"maxTokens": 9000}}"#,
    ] {
        fs::write(&home.user, text).unwrap();
        assert_eq!(
            rewrite_0_49(&home.user, &home.data),
            Rewrite::LeftToThePlugin,
            "{text}"
        );
        assert_eq!(read(&home.user), text);
    }
}
