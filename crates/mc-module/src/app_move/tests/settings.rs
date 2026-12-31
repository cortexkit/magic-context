use std::fs;

use super::super::settings::UserPaths;
use super::super::units::{self, Creation, Ensure, Info, Key, Unit};
use super::*;

const FIRST_PROJECT: &str = "pj-0123456789abcdef";
const PROMPT_PROJECT: &str = "pj-023456789abcdef1";
const BROKEN_PROJECT: &str = "pj-03456789abcdef12";
const EMPTY_PROJECT: &str = "pj-0456789abcdef123";

pub(super) fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

pub(super) fn engine(f: &Fixture) -> (Arc<Engine>, PathBuf) {
    let mut engine = f.engine();
    let xdg = f.dir.path().join("xdg");
    Arc::get_mut(&mut engine).unwrap().settings_paths =
        UserPaths::new(Some(f.dir.path()), Some(xdg.clone()));
    // One part at a time: the report names the file with the system's separators.
    (engine, xdg.join("cortexkit").join("magic-context.jsonc"))
}

pub(super) fn project_file(folder: &Path) -> PathBuf {
    folder.join(".cortexkit/magic-context.jsonc")
}

fn set_state(f: &Fixture, state: &str) {
    f.dest()
        .execute(
            "UPDATE app_moves SET state=?1 WHERE move_id=?2",
            params![state, ID],
        )
        .unwrap();
}

fn ensured(project: &str) -> Ensure {
    Ensure::Project {
        project: project.into(),
        created: Creation::Existing,
    }
}

fn unit(kind: &'static str, app: &str, source: &str) -> Unit {
    Unit {
        key: Key::new(kind, app, source),
        state: "done".into(),
        reason: None,
        mark: "synthetic".into(),
        info: Info::default(),
        targets: BTreeMap::new(),
        target: None,
        receipt: None,
    }
}

fn save_projects(f: &Fixture, folders: impl IntoIterator<Item = (PathBuf, &'static str)>) {
    let mut projects = unit("project", "", "old-project-key");
    projects.targets = folders
        .into_iter()
        .map(|(folder, id)| (folder.to_str().unwrap().into(), ensured(id)))
        .collect();
    projects.info.folders = projects.targets.keys().cloned().collect();
    units::put(&f.dest(), ID, &projects).unwrap();
}

pub(super) async fn settings(engine: &Arc<Engine>, apps: &[&str], move_id: Option<&str>) -> Value {
    let mut args = json!({"apps": apps});
    if let Some(id) = move_id {
        args["move_id"] = json!(id);
    }
    request(engine, "settings", args).await.unwrap()
}

fn tree(path: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut files = BTreeMap::from([(path.to_owned(), None)]);
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            files.extend(tree(&path));
        } else {
            files.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    files
}

fn stores(f: &Fixture) -> Vec<Option<Vec<u8>>> {
    [&f.old, &f.db.path, &f.dir.path().join("sessions.db")]
        .into_iter()
        .flat_map(|path| [path.to_owned(), path.with_extension("db-wal")])
        .map(|path| match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("{}: {error}", path.display()),
        })
        .collect()
}

#[tokio::test]
async fn reports_project_settings_without_a_user_file() {
    let f = Fixture::new();
    drop(f.legacy());
    let (engine, _) = engine(&f);
    let project = f.folder("paper");
    write(
        &project_file(&project),
        r#"{"dreamer":{"pi":{"model":"studio/project"}}}"#,
    );
    start(&engine).await;
    save_projects(&f, [(project, FIRST_PROJECT)]);
    set_state(&f, "ready");

    let answer = settings(&engine, &["pi"], Some(ID)).await;
    assert!(
        answer["report"]["choices"]["projects"]
            .as_array()
            .is_some_and(|projects| projects
                .iter()
                .any(|entry| entry["project_id"] == FIRST_PROJECT)),
        "the old plugin applied this project's model without a user file: {answer}"
    );
}

#[tokio::test]
async fn combined_settings_keep_each_apps_model_and_report_shared_conflicts() {
    let f = Fixture::new();
    let (engine, _) = engine(&f);
    write(
        &f.dir.path().join("xdg/opencode/magic-context.json"),
        r#"{"enabled":true,"compaction":{"enabled":true},"memory":{"enabled":true},"historian":{"disable":false,"opencode":{"model":"studio/oc-summary"}}}"#,
    );
    write(
        &f.dir.path().join(".pi/agent/magic-context.jsonc"),
        r#"{"enabled":false,"compaction":{"enabled":false},"memory":{"enabled":false},"historian":{"disable":true,"pi":{"model":"studio/pi-summary"}}}"#,
    );
    let answer = settings(&engine, &["opencode2", "pi"], None).await;
    assert!(answer.to_string().contains("studio/oc-summary"), "{answer}");
    assert!(
        answer.to_string().contains("studio/pi-summary"),
        "Pi used its own file, but the combined report read only OpenCode's: {answer}"
    );
    let report = &answer["report"];
    assert_eq!(report["manages"], "nothing");
    assert_eq!(report["summaries"], false);
    assert!(report["settings"]["memory"].get("enabled").is_none());
    let left = report["left"].as_array().unwrap();
    for setting in [
        "enabled",
        "compaction.enabled",
        "historian.disable",
        "memory.enabled",
    ] {
        assert!(
            left.contains(&json!({"setting": setting, "reason":"folders_disagree"})),
            "{report}"
        );
    }
    let only_oc = settings(&engine, &["opencode2"], None).await;
    assert_eq!(only_oc["report"]["manages"], "context");
    assert_eq!(only_oc["report"]["summaries"], true);
    assert!(!only_oc.to_string().contains("folders_disagree"));
}

#[tokio::test]
async fn settings_do_not_write_files_or_stores_or_call_another_module() {
    let f = Fixture::new();
    drop(f.legacy());
    let (engine, user) = engine(&f);
    let project = f.folder("paper");
    write(&user, r#"{"historian":{"pi":{"model":"studio/personal"}}}"#);
    write(
        &project_file(&project),
        r#"{"dreamer":{"pi":{"model":"studio/project"}}}"#,
    );
    write(&f.dir.path().join(".pi/agent/magic-context.json"), "{}");
    start(&engine).await;
    save_projects(&f, [(project.clone(), FIRST_PROJECT)]);
    set_state(&f, "ready");
    f.fake.deny_backend.store(true, Ordering::SeqCst);

    let files_before = tree(&f.dir.path().join("xdg"));
    let legacy_before = tree(&f.dir.path().join(".pi"));
    let project_before = tree(&project);
    let stores_before = stores(&f);

    let before = settings(&engine, &["pi"], None).await;
    assert_eq!(before["report"]["choices"]["projects"], json!([]));
    assert!(before.get("projects").is_none());
    assert_eq!(
        before["report"]["choices"]["apps"][0]["choices"][0]["order"][0]["model"],
        "studio/personal"
    );
    let ready = settings(&engine, &["pi"], Some(ID)).await;
    assert_eq!(
        ready["report"]["choices"]["projects"][0]["project_id"],
        FIRST_PROJECT
    );
    assert_eq!(tree(&f.dir.path().join("xdg")), files_before);
    assert_eq!(tree(&f.dir.path().join(".pi")), legacy_before);
    assert_eq!(tree(&project), project_before);
    assert!(
        stores(&f) == stores_before,
        "app_move.settings changed a database or WAL"
    );
}

#[tokio::test]
async fn settings_use_recorded_ids_and_all_folders_for_named_projects() {
    let f = Fixture::new();
    drop(f.legacy());
    let (engine, user) = engine(&f);
    write(&user, "{}");
    start(&engine).await;
    set_state(&f, "ready");
    assert!(settings(&engine, &["opencode2"], Some(ID))
        .await
        .get("projects")
        .is_none());
    let first = f.folder("birch");
    let second = f.folder("alder");
    let chat_only = f.folder("cypress");
    let broken = f.folder("dogwood");
    let empty = f.folder("elm");
    let not_in_move = f.folder("fir");
    for folder in [&first, &not_in_move] {
        write(
            &project_file(folder),
            r#"{"dreamer":{"opencode":{"model":"studio/nightly"},"pi":{"model":"studio/pi-nightly"}}}"#,
        );
    }
    write(
        &project_file(&chat_only),
        r#"{"system_prompt_injection":{"enabled":false}}"#,
    );
    write(&project_file(&broken), "{");
    save_projects(
        &f,
        [
            (first.clone(), FIRST_PROJECT),
            (second.clone(), FIRST_PROJECT),
            (broken.clone(), BROKEN_PROJECT),
            (empty, EMPTY_PROJECT),
        ],
    );
    let dest = f.dest();
    let project_key = Key::new("project", "", "old-project-key");
    let mut existing = units::all(&dest, ID).unwrap().remove(&project_key).unwrap();
    existing
        .targets
        .insert(not_in_move.to_str().unwrap().into(), ensured(FIRST_PROJECT));
    units::put(&dest, ID, &existing).unwrap();
    drop(dest);
    let mut chat = unit("chat", "opencode2", "synthetic-chat");
    chat.info.ensured_folder = Some(chat_only.to_str().unwrap().into());
    chat.info.project = Some(ensured(PROMPT_PROJECT));
    units::put(&f.dest(), ID, &chat).unwrap();
    set_state(&f, "ready");

    let reply = settings(&engine, &["opencode2"], Some(ID)).await;
    let report = &reply["report"];
    assert_eq!(
        report["choices"]["projects"],
        json!([{
            "project_id": FIRST_PROJECT, "app":"opencode2", "set_by":"project_file",
            "choices":[{"consumer":"magic-context.dream","order":[{"model":"studio/nightly"}]}],
        }])
    );
    assert_eq!(
        report["plugin"]["projects"],
        json!([{
            "project_id": PROMPT_PROJECT, "set_by":"project_file", "guidance":false,
        }])
    );
    assert_eq!(
        report["choices"]["left"],
        json!([{
            "project_id": BROKEN_PROJECT, "setting":"project", "reason":"no_counterpart",
        }])
    );
    assert_eq!(
        reply["projects"],
        json!([
            {"project_id":FIRST_PROJECT,"folders":[second,first]},
            {"project_id":PROMPT_PROJECT,"folders":[chat_only]},
            {"project_id":BROKEN_PROJECT,"folders":[broken]},
        ])
    );
    assert!(!report.to_string().contains(f.dir.path().to_str().unwrap()));
    assert_eq!(
        report["choices"]["apps"],
        json!([{"app":"opencode2","choices":[]}])
    );
    assert_eq!(
        report["nightly"],
        json!([{"app":"opencode2","on":false,"model":"chat_model"}])
    );
    set_state(&f, "switched");
    assert_eq!(settings(&engine, &["opencode2"], Some(ID)).await, reply);
}

#[tokio::test]
async fn settings_of_an_app_that_was_not_asked_for_are_not_read() {
    let f = Fixture::new();
    let (engine, _) = engine(&f);
    write(
        &f.dir.path().join(".pi/agent/magic-context.jsonc"),
        r#"{"enabled":false}"#,
    );
    assert_eq!(
        settings(&engine, &["opencode2"], None).await,
        json!({"report":null})
    );
}

#[tokio::test]
async fn settings_answer_while_a_change_of_the_move_is_admitted() {
    let f = Fixture::new();
    let (engine, user) = engine(&f);
    write(&user, "{}");
    let admitted = engine.clone();
    let (held, wait) = (tokio::sync::oneshot::channel(), std::sync::mpsc::channel());
    let holder = std::thread::spawn(move || {
        let _change = admitted.admission.lock().unwrap();
        held.0.send(()).unwrap();
        wait.1.recv().unwrap();
    });
    held.1.await.unwrap();
    let answer = settings(&engine, &["pi"], None).await;
    wait.0.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(answer["report"]["manages"], "context");
}

#[tokio::test]
async fn settings_read_the_shared_file_then_only_requested_legacy_locations() {
    let f = Fixture::new();
    let (engine, user) = engine(&f);
    write(
        &user.with_file_name("magic-context.module.jsonc"),
        "not an old setting",
    );
    let oc_legacy = f.dir.path().join("xdg/opencode/magic-context.json");
    write(&oc_legacy, r#"{"compaction":{"enabled":false}}"#);
    assert_eq!(
        settings(&engine, &["pi"], None).await,
        json!({"report":null})
    );
    let pi_legacy = f.dir.path().join(".pi/agent/magic-context.jsonc");
    write(&pi_legacy, r#"{"enabled":false}"#);
    assert_eq!(
        settings(&engine, &["pi"], None).await["report"]["manages"],
        "nothing"
    );
    let both = settings(&engine, &["pi", "opencode2"], None).await;
    assert_eq!(both["report"]["manages"], "nothing");
    assert!(
        both["report"]["left"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["setting"] == "enabled" && entry["reason"] == "folders_disagree"
            }),
        "{both}"
    );
    write(&user.with_extension("json"), "{}");
    assert_eq!(
        settings(&engine, &["opencode2"], None).await["report"]["manages"],
        "context"
    );
    let link_target = f.dir.path().join("linked-old-settings");
    write(
        &link_target,
        "{\n// The plugin allowed a final comma.\n\"enabled\":false,\n}",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&link_target, &user).unwrap();
    #[cfg(not(unix))]
    fs::copy(&link_target, &user).unwrap();
    assert_eq!(
        settings(&engine, &["opencode2"], None).await["report"]["manages"],
        "nothing"
    );
    assert_eq!(
        fs::read_to_string(&oc_legacy).unwrap(),
        r#"{"compaction":{"enabled":false}}"#
    );
}

#[tokio::test]
async fn settings_distinguish_absent_broken_and_oversized_files() {
    let f = Fixture::new();
    let (engine, user) = engine(&f);
    assert_eq!(
        settings(&engine, &["pi"], None).await,
        json!({"report":null})
    );
    write(&user.with_extension("json"), "{}");
    let unreadable = json!({"report":null,"unreadable":{"file":user,"reason":"not_json"}});
    write(&user, "{\"enabled\":false /* unfinished */");
    assert_eq!(settings(&engine, &["pi"], None).await, unreadable);
    // Use otherwise-valid JSONC so the size bound, not a syntax error, is tested.
    let mut padded = "{}".to_owned();
    padded.push_str(&" ".repeat(1024 * 1024 - 2));
    write(&user, &padded);
    assert!(settings(&engine, &["pi"], None).await["report"].is_object());
    padded.push(' ');
    write(&user, &padded);
    assert_eq!(settings(&engine, &["pi"], None).await, unreadable);
}

#[cfg(unix)]
#[tokio::test]
async fn settings_reports_a_permission_denied_file_without_trying_a_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let (engine, user) = engine(&f);
    write(&user.with_extension("json"), "{}");
    write(&user, "{}");
    fs::set_permissions(&user, fs::Permissions::from_mode(0o000)).unwrap();
    if nix::unistd::geteuid().is_root() && fs::File::open(&user).is_ok() {
        // A privileged test process can read mode 000. A directory still
        // checks the same refusal and the non-fallback rule under that runner.
        fs::remove_file(&user).unwrap();
        fs::create_dir(&user).unwrap();
    } else {
        assert_eq!(
            fs::File::open(&user).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
    assert_eq!(
        settings(&engine, &["pi"], None).await,
        json!({"report":null,"unreadable":{"file":user,"reason":"no_access"}})
    );
}

#[tokio::test]
async fn settings_with_an_id_refuses_unfinished_and_unknown_moves_before_reading_files() {
    let f = Fixture::new();
    drop(f.legacy());
    let (engine, user) = engine(&f);
    write(&user, "malformed");
    assert_eq!(start(&engine).await["move"]["state"], "running");
    for state in ["running", "failed", "given_up"] {
        set_state(&f, state);
        let error = request(&engine, "settings", json!({"apps":["pi"],"move_id":ID}))
            .await
            .unwrap_err();
        assert_eq!(error.code, "not_ready");
        assert_eq!(error.message, "This move is not ready yet.");
    }
    let error = request(
        &engine,
        "settings",
        json!({"apps":["pi"],"move_id":"unknown"}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "unknown_move");
    assert_eq!(error.message, "This move doesn't exist.");
    for params in [
        json!({}),
        json!({"apps":[]}),
        json!({"apps":["pi","pi"]}),
        json!({"apps":["opencode2","pi","pi"]}),
        json!({"apps":["omp"]}),
        json!({"apps":["pi"],"move_id":" "}),
        json!({"apps":["pi"],"after_switch":true}),
    ] {
        assert_eq!(
            request(&engine, "settings", params).await.unwrap_err().code,
            "invalid_params"
        );
    }
}

#[tokio::test]
async fn settings_return_a_vault_name_but_no_key_token_or_env_file_reference() {
    let f = Fixture::new();
    drop(f.legacy());
    let (engine, user) = engine(&f);
    let project = f.folder("keepsake");
    write(
        &user,
        r#"{
      "embedding":{"provider":"openai","api_key":"synthetic-plain-secret"},
      "rerank":{"api_key":"{vault:synthetic-vault-name}"},
      "historian":{"pi":{"model":"studio/synthetic-plain-secret",
                          "fallback_models":["studio/{env:SYNTHETIC_ENV_NAME}"]}},
      "system_prompt_injection":{"skip_signatures":["{file:/synthetic/secret-file}"]}
    }"#,
    );
    write(
        &project_file(&project),
        r#"{
      "dreamer":{"pi":{"model":"studio/nightly"}},
      "system_prompt_injection":{"skip_signatures":["Bearer synthetic-bearer-token"]}
    }"#,
    );
    start(&engine).await;
    save_projects(&f, [(project, FIRST_PROJECT)]);
    set_state(&f, "ready");
    let reply = settings(&engine, &["pi"], Some(ID)).await;
    assert_eq!(reply["report"]["keys"], json!(["embedding"]));
    assert_eq!(
        reply["report"]["settings"]["rerank_backend"]["api_key"],
        json!({"kind":"vault","key":{"vault_ref":"synthetic-vault-name"}})
    );
    let encoded = reply.to_string();
    assert!(encoded.contains("studio/nightly"));
    for secret in [
        "synthetic-plain-secret",
        "{vault:",
        "SYNTHETIC_ENV_NAME",
        "secret-file",
        "synthetic-bearer-token",
    ] {
        assert!(!encoded.contains(secret), "settings included {secret}");
    }
}

#[tokio::test]
async fn settings_stop_after_two_thousand_project_files() {
    let f = Fixture::new();
    drop(f.legacy());
    let (engine, user) = engine(&f);
    write(&user, "{}");
    start(&engine).await;
    let folders: Vec<_> = (0..=2000)
        .map(|i| f.dir.path().join(format!("p{i:04}")))
        .collect();
    write(
        &project_file(&folders[1999]),
        r#"{"dreamer":{"pi":{"model":"studio/inside"}}}"#,
    );
    write(
        &project_file(&folders[2000]),
        r#"{"dreamer":{"pi":{"model":"studio/outside"}}}"#,
    );
    save_projects(
        &f,
        folders.into_iter().enumerate().map(|(i, folder)| {
            (
                folder,
                if i == 2000 {
                    EMPTY_PROJECT
                } else {
                    FIRST_PROJECT
                },
            )
        }),
    );
    set_state(&f, "ready");
    let reply = settings(&engine, &["pi"], Some(ID)).await;
    let projects = reply["report"]["choices"]["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["project_id"], FIRST_PROJECT);
    assert_eq!(
        projects[0]["choices"][0]["order"][0]["model"],
        "studio/inside"
    );
}
