use super::*;
use crate::{context_db::ContextDb, module::Module, store};
use mc_ports::own_app::test_support::Owner;

#[tokio::test]
async fn app_window_nightly_preview_is_read_only_and_confirmed_run_uses_the_bound_chat() {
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
                assert_eq!(params["task"], "magic-context.dream.curate");
                json!({"result":{"choice":{"provider":"test","model":"model","sign_in":"fixture", "context":400_000,"output":4_000,"source":"configured"}}})
            }
            "personal.task_run" => {
                json!({"result":{"task_id":params["task_id"],"state":"running"}})
            }
            "personal.task_result" => {
                json!({"result":{"task_id":params["task_id"],"state":"done","text":"<curate></curate>","cut":false}})
            }
            "personal.task_end" => json!({"result":{"ended":true}}),
            other => panic!("unexpected call {other}"),
        })
    });
    // A project that no Fonso works in: the registry names it only when the
    // read asks for such folders.
    let module = Module::new(
        owner.with_personal_project(&project.id),
        crate::pass::Settings::default(),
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
    let mut run = args("curate");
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
    run["request_id"] = json!("confirm-curate");
    let answer = call("commands.run", run).await.unwrap();
    assert_eq!(answer["outcome"], "started", "{answer}");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while methods.lock().unwrap().last().map(String::as_str) != Some("personal.task_end") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        methods.lock().unwrap().as_slice(),
        [
            "personal.task_model",
            "personal.task_run",
            "personal.task_result",
            "personal.task_end"
        ]
    );
    assert!(module.config().personal_dreamer().is_none());
}
