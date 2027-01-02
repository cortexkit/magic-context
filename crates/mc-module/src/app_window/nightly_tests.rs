use super::*;
use crate::{context_db::ContextDb, module::Module, store};
use mc_ports::own_app::test_support::Owner;

/// Preview and confirm `task` in a person's own project with four memories,
/// and return what the app was asked, once it was told that the run ended or
/// the run recorded an end without asking.
async fn confirmed_run(
    task: &'static str,
    reply: &'static str,
    settings: crate::pass::Settings,
) -> (Vec<String>, (String, Option<String>), Vec<Option<String>>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let store = store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let route = crate::personal::tests::route(dir.path(), "bound-night", true, ScopeKind::Head);
    let project = route.project.clone().unwrap();
    let chat = route.session;
    store
        .save(
            &chat,
            &store::Durable {
                setup_scope: Some(store::SetupScope {
                    project: Some(project.clone()),
                    workdir: Some(project.root.clone()),
                    agent_id: None,
                }),
                chat_scope: route.chat_scope.as_deref().cloned(),
                ..store::Durable::default()
            },
        )
        .unwrap();
    db.with_connection(|conn| {
        for id in 1..=4 {
            let text = format!("Made-up rule {id}.");
            conn.execute("INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                  first_seen_at, created_at, updated_at, last_seen_at)
                           VALUES (?1,'project',?2,'swe:project-rules','PROJECT_RULES',?3,?4,0,0,0,0)",
             rusqlite::params![id, project.id, text, crate::memory_writes::normalized_hash(&text)]).unwrap();
        }
    });
    let methods = std::sync::Arc::new(Mutex::new(Vec::new()));
    let calls = methods.clone();
    let owner = Owner::new(move |method, params| {
        calls.lock().unwrap().push(method.to_owned());
        Ok(match method {
            "personal.task_model" => {
                assert_eq!(params["chat"], "bound-night");
                assert_eq!(params["task"], format!("magic-context.dream.{task}"));
                json!({"result":{"choice":{"provider":"test","model":"model","sign_in":"fixture", "context":400_000,"output":4_000,"source":"configured"}}})
            }
            "personal.task_run" => {
                json!({"result":{"task_id":params["task_id"],"state":"running"}})
            }
            "personal.task_result" => {
                json!({"result":{"task_id":params["task_id"],"state":"done","text":reply,"cut":false}})
            }
            "personal.task_end" => json!({"result":{"ended":true}}),
            other => panic!("unexpected call {other}"),
        })
    });
    // A project that no Fonso works in: the registry names it only when the
    // read asks for such folders.
    let module = Module::new(
        owner.with_personal_project(&project.id),
        settings,
        Some(db),
        Some(store),
    );
    let call = |method, params| {
        run_window_command(
            &module,
            method,
            params,
            chat.clone(),
            Some(project.id.clone()),
        )
    };
    let args = |task| json!({"id":"dreamer_run_now","args":{"task":task},"caller":{"app":"desktop","admission":"operator_app"}});
    let tool = call("commands.preview", args("maintain-docs"))
        .await
        .unwrap();
    assert_eq!(tool["available"], false);
    assert_eq!(tool["reason"], "own_app_tools_hold");
    assert!(tool["effect"].as_str().unwrap().contains("needs tools"));
    let mut run = args(task);
    let preview = call("commands.preview", run.clone()).await.unwrap();
    assert_eq!(preview["available"], true, "{preview}");
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM dream_schedules", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(methods.lock().unwrap().is_empty());
    run["preview_version"] = preview["version"].clone();
    run["request_id"] = json!("confirm");
    let answer = call("commands.run", run).await.unwrap();
    assert_eq!(answer["outcome"], "started", "{answer}");
    let ended = tokio::time::timeout(std::time::Duration::from_secs(120), async {
        loop {
            let end = conn.query_row(
                "SELECT outcome, error FROM dream_task_runs WHERE ended_at IS NOT NULL",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            );
            // The app hears of the end after the run is recorded.
            let told = methods
                .lock()
                .unwrap()
                .last()
                .is_none_or(|method| method == "personal.task_end");
            if let (Ok(end), true) = (end, told) {
                return end;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(module.config().personal_dreamer().is_none());
    let cues = conn
        .prepare("SELECT mural_cue FROM memories ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let methods = methods.lock().unwrap().clone();
    (methods, ended, cues)
}

const ASKED: [&str; 4] = [
    "personal.task_model",
    "personal.task_run",
    "personal.task_result",
    "personal.task_end",
];

#[tokio::test]
async fn app_window_nightly_preview_is_read_only_and_confirmed_run_uses_the_bound_chat() {
    let (asked, (outcome, _), _) = confirmed_run(
        "curate",
        "<curate></curate>",
        crate::pass::Settings::default(),
    )
    .await;
    assert_eq!(asked, ASKED);
    assert_eq!(outcome, "nothing_to_do");
}

/// The mural's cues are written only for a person who switched it on, and the
/// engine for the person's own projects reads that from the person's settings.
#[tokio::test]
async fn cues_in_a_persons_own_project_follow_the_persons_mural_setting() {
    let reply = "<cues><cue id=\"1\">rule 1</cue><cue id=\"2\">rule 2</cue><cue id=\"3\">rule 3</cue><cue id=\"4\">rule 4</cue></cues>";
    let (asked, (outcome, error), cues) =
        confirmed_run("compress-cues", reply, crate::pass::Settings::default()).await;
    assert_eq!(asked, [""; 0]);
    assert_eq!(outcome, "nothing_to_do");
    assert_eq!(error.as_deref(), Some("mural is not enabled"));
    assert_eq!(cues, [None, None, None, None]);

    let on = crate::pass::Settings {
        mural_enabled: true,
        ..crate::pass::Settings::default()
    };
    let (asked, (outcome, error), cues) = confirmed_run("compress-cues", reply, on).await;
    assert_eq!(asked, ASKED);
    assert_eq!(outcome, "applied", "{error:?}");
    assert_eq!(cues.iter().flatten().count(), 4, "{cues:?}");
}

/// A person who switched memory off for a project gets no nightly work there,
/// also not by hand.
#[tokio::test]
async fn a_project_with_memory_off_starts_no_nightly_task_by_hand() {
    use crate::config::{test_support::rewrite_config, Config, Loader};
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let store = store::Store::open(&dir.path().join("sessions.db")).unwrap();
    let route = crate::personal::tests::route(dir.path(), "memory-off", true, ScopeKind::Head);
    let project = route.project.clone().unwrap();
    let state = store::Durable {
        setup_scope: Some(store::SetupScope {
            project: Some(project.clone()),
            workdir: Some(project.root.clone()),
            agent_id: None,
        }),
        chat_scope: route.chat_scope.as_deref().cloned(),
        ..store::Durable::default()
    };
    store.save(&route.session, &state).unwrap();
    std::fs::create_dir(dir.path().join(".cortexkit")).unwrap();
    let file = dir.path().join(".cortexkit/magic-context.jsonc");
    let owner = Owner::new(|method, _| panic!("unexpected call {method}"));
    let module = Module::new(
        owner.with_personal_project(&project.id),
        Config::Files(Loader::with_user_path(dir.path().join("user.jsonc"))),
        Some(db),
        Some(store),
    );
    let preview = async || {
        let params = json!({"id":"dreamer_run_now","args":{"task":"classify-memories"},
            "caller":{"app":"desktop","admission":"operator_app"}});
        let id = Some(project.id.clone());
        run_window_command(
            &module,
            "commands.preview",
            params,
            route.session.clone(),
            id,
        )
        .await
    };
    rewrite_config(&file, r#"{"memory":{"enabled":false}}"#, 1);
    assert!(preview().await.is_err());
    rewrite_config(&file, "{}", 2);
    assert!(preview().await.unwrap()["effect"].is_string());
}
