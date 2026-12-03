use super::*;
use cortexkit_role_compaction::read::Role;
use mc_module::move_in::{move_in, MoveRequest, Moved};
use rusqlite::Connection;
use serde_json::{json, Value};

const FORWARD: &str = include_str!("../../testdata/harness-change-move/forward.json");
const PROJECT: &str = "git:synthetic-move";

fn run(dir: &std::path::Path, request: &MoveRequest) -> Moved {
    let db = ContextDb::open_for_move(&dir.join("context.db")).unwrap();
    let store = Store::open_for_move(&dir.join("sessions.db")).unwrap();
    move_in(db, &store, &Settings::default().into(), request).unwrap()
}

#[tokio::test]
async fn translated_move_setup_keeps_the_newest_and_accepts_the_added_results_endpoint() {
    let dir = scratch("translated-move-setup");
    ContextDb::create_for_tests(&dir.join("context.db")).unwrap();
    Store::open(&dir.join("sessions.db")).unwrap();
    insert_summary(
        &dir,
        "oc-synthetic",
        1,
        (1, "oc-1"),
        (2, "oc-2"),
        "Summary of work and results",
    );
    insert_summary(
        &dir,
        "oc-synthetic",
        2,
        (3, "oc-3"),
        (6, "oc-6"),
        "Summary of later work",
    );
    let other = config("worker", Kind::OpenAi, free());
    let mut other = start_full(other, Settings::default(), Some(dir.clone())).await;
    other.play(&[user("Start the other chat."), answer()]).await;
    let mut move_config = config("head", Kind::OpenAi, free());
    let mut list: Value = serde_json::from_str(FORWARD).unwrap();
    list["source_harness"] = "mock".into();
    for row in list["messages"].as_array_mut().unwrap() {
        if let Some(ordinal) = row["entry"].as_u64() {
            row["mid"] = format!("msg{ordinal:05}").into();
        }
    }
    list["newest"]["mid"] = "msg00006".into();
    list["model"] = json!(move_config.model);
    list["rules"] = json!(move_config.rules);
    let request: MoveRequest = serde_json::from_value(list).unwrap();
    let moving = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || run(&dir, &request)
    });
    other
        .play(&[user("Continue the other chat."), answer()])
        .await;
    assert_clean(&other);
    let moved = moving.await.unwrap();
    let list: MoveRequest = serde_json::from_str(FORWARD).unwrap();
    move_config.session = list.session;
    move_config.tag_checkpoint = moved.tag_checkpoint;
    move_config.moved_in = Some(mc_mock_runner::runner::MovedIn {
        messages: (1..=6)
            .map(|i| {
                (
                    if i % 2 == 0 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    format!("Translated message {i}."),
                )
            })
            .collect(),
        view: moved.view.clone(),
    });
    let mut target = start_full(move_config, Settings::default(), Some(dir.clone())).await;
    let before = format!("{:?}", target.host().rendered());
    assert!(
        before.contains("Translated message 6.") && !before.contains("Translated message 5."),
        "{before}"
    );
    assert!(before.contains("Summary of work and results"), "{before}");
    assert_eq!(target.host().applied_version(), Some(moved.view.version));
    target.play(&[answer()]).await;
    assert_clean(&target);
    let conn = Connection::open(dir.join("context.db")).unwrap();
    let endpoints = conn.prepare("SELECT end_message,end_message_id FROM compartments WHERE session_id='cc-synthetic' ORDER BY sequence").unwrap()
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(endpoints, [(3, "msg00003".into()), (6, "msg00006".into())]);
    assert!(
        target.report.requests.len() == 1,
        "{:?}",
        target.report.requests
    );
}

fn app_config(session: &str, harness: &str) -> SessionConfig {
    let mut config = config("head", Kind::OpenAi, free());
    config.session = SessionRef::new("mock-runner", harness, session);
    config.project = Some(mc_mock_runner::runner::Project {
        id: PROJECT.into(),
        root: "/synthetic-move".into(),
    });
    config
}

fn app_request(
    from: &SessionRef,
    to: &SessionConfig,
    rows: Vec<Value>,
    newest: u64,
) -> MoveRequest {
    serde_json::from_value(json!({
        "session":to.session, "source_harness":from.harness, "source_session":from.session,
        "source_runner_entries":true, "messages":rows, "preset":to.preset,
        "rules":to.rules, "model":to.model, "context_window":to.context_window,
        "output_reserve":to.output_reserve, "now":to.start_ms,
        "newest": {"mid": format!("msg{newest:05}"), "ordinal":newest,"digest":"synthetic"},
    }))
    .unwrap()
}

fn app_rows(total: u64, translate: bool, split: bool) -> Vec<Value> {
    let mut rows = Vec::new();
    for from in 1..=total {
        let entry = if split && from > 1 { from + 1 } else { from };
        let mut row = json!({"entry":entry, "mid":format!("msg{entry:05}"), "source_entry":from});
        if translate {
            row["source_mid"] = format!("msg{from:05}").into();
        }
        rows.push(row);
        if split && from == 1 {
            rows.push(json!({"entry":2,"mid":"msg00002","source_entry":null,"added":true}));
        }
    }
    rows
}

async fn app_read(module: &Module<HostClient>, method: &str, params: Value) -> Value {
    match module.app_request(method, params).await {
        Ok(mut body) => {
            // This clock is sampled when the app reply is read. Keep the
            // field's shape without pinning the time the test happened to run.
            if let Some(at) = body.get_mut("as_of_ms") {
                *at = 0.into();
            }
            body
        }
        Err(refusal) => serde_json::to_value(refusal).unwrap(),
    }
}

async fn app_surfaces(
    module: &Module<HostClient>,
    from: &SessionRef,
    to: &SessionRef,
    total: u64,
) -> Value {
    let reads = |session: SessionRef| async move {
        json!({
            "context.states": app_read(module, "context.states", json!({"session": session,"message_ids":["msg00001",format!("msg{total:05}")]})).await,
            "context.head": app_read(module, "context.head", json!({"session": session})).await,
            "notes.page": app_read(module, "notes.page", json!({"project":PROJECT,"session":session})).await,
        })
    };
    json!({
        "source": reads(from.clone()).await,
        "destination": reads(to.clone()).await,
        "sessions.page": app_read(module, "sessions.page", json!({"project":PROJECT})).await,
        "memories.get": app_read(module, "memories.get", json!({"id":1})).await,
    })
}

fn seed_app_rows(dir: &std::path::Path) {
    let conn = Connection::open(dir.join("context.db")).unwrap();
    insert_summary(
        dir,
        "app-source",
        1,
        (1, "msg00001"),
        (3, "msg00003"),
        "App sample history",
    );
    conn.execute_batch(
        "INSERT INTO notes(session_id,harness,project_path,type,content,created_at,updated_at) VALUES ('app-source','mock','git:synthetic-move','session','Sample note',1,1);
         INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,source_session_id,first_seen_at,created_at,updated_at,last_seen_at,status)
           VALUES (1,'project','git:synthetic-move','swe:project-rules','PROJECT_RULES','Sample memory','sample','app-source',1,1,1,1,'active');
         INSERT INTO memory_history(memory_id,revision,previous_text,applied_at,reason,evidence_json,source_ids_json,decision_key,after_text)
           VALUES (1,1,'Old sample memory',1,'revised','[]','[\"app-source\"]','app-sample-history','Sample memory');",
    ).unwrap();
}

fn persist_app_project(dir: &std::path::Path, session: &SessionRef) {
    // The test runner doesn't serve Entorhinal's memory-context lookup.
    // Record the project attachment the app reader reloads on startup.
    Connection::open(dir.join("sessions.db")).unwrap().execute(
        "INSERT OR REPLACE INTO memory_contexts(runner,harness,session,context) VALUES (?1,?2,?3,?4)",
        rusqlite::params![session.runner, session.harness, session.session, json!({"project_id":PROJECT}).to_string()],
    ).unwrap();
}

fn remember_sample(mut value: Value, name: &str) {
    // The watch cursor names this process's hub, not the session or move.
    for phase in ["forward", "reverse"] {
        if value[phase]["watch_at_subscribe"]["cursor"].is_string() {
            value[phase]["watch_at_subscribe"]["cursor"] = "<watch cursor>".into();
        }
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/harness-change-move")
        .join(name);
    if std::env::var_os("MC_WRITE_MOVE_APP_SAMPLES").is_some() {
        std::fs::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&value).unwrap()),
        )
        .unwrap();
    } else {
        let expected: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(value, expected);
    }
}

#[tokio::test]
async fn runner_move_app_reads_and_watches_record_the_retained_source() {
    for translated in [false, true] {
        let dir = scratch(if translated {
            "apps-translated-move"
        } else {
            "apps-same-id-move"
        });
        let source_key = app_config("app-source", "mock").session;
        let mut source = start_full(
            app_config("app-source", "mock"),
            Settings::default(),
            Some(dir.clone()),
        )
        .await;
        source
            .play(&[
                user("Start the chat."),
                answer(),
                user("Continue the chat."),
                answer(),
            ])
            .await;
        assert_clean(&source);
        let serving = source.provider().module();
        serving.flush_app_snapshots().await;
        seed_app_rows(&dir);
        persist_app_project(&dir, &source_key);
        let mut target_config = app_config("app-target", "claude-code");
        let target_key = target_config.session.clone();
        let total = if translated { 5 } else { 4 };
        let mut watch = serving
            .app_watch("synthetic-app".into(), json!({"sessions":[source_key]}))
            .await
            .unwrap();
        let subscribed = watch.recv().await.unwrap().unwrap();
        let request = app_request(
            &source_key,
            &target_config,
            app_rows(4, translated, translated),
            total,
        );
        let moved = run(&dir, &request);
        let offline = app_surfaces(&serving, &source_key, &target_key, total).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), watch.recv())
                .await
                .is_err(),
            "offline move unexpectedly sent a watch event"
        );
        target_config.moved_in = Some(mc_mock_runner::runner::MovedIn {
            messages: (1..=total)
                .map(|i| {
                    (
                        if i % 2 == 0 {
                            Role::Assistant
                        } else {
                            Role::User
                        },
                        format!("Imported app message {i}."),
                    )
                })
                .collect(),
            view: moved.view,
        });
        target_config.tag_checkpoint = moved.tag_checkpoint;
        let target = start_full(target_config, Settings::default(), Some(dir.clone())).await;
        let serving_target = target.provider().module();
        serving_target.flush_app_snapshots().await;
        persist_app_project(&dir, &target_key);
        let after_setup = app_surfaces(&serving_target, &source_key, &target_key, total).await;
        let mut reverse_watch = serving_target
            .app_watch("synthetic-app".into(), json!({"sessions":[target_key]}))
            .await
            .unwrap();
        let reverse_subscribed = reverse_watch.recv().await.unwrap().unwrap();
        let fresh = app_config("app-return", "opencode2");
        let req = app_request(
            &target_key,
            &fresh,
            app_rows(total, translated, false),
            total,
        );
        run(&dir, &req);
        let reversed = app_surfaces(&serving_target, &target_key, &fresh.session, total).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), reverse_watch.recv())
                .await
                .is_err(),
            "offline reverse move unexpectedly sent a watch event"
        );
        let reopened =
            InProcess::new_module(HostClient::default(), Settings::default(), Some(&dir));
        let restarted = app_surfaces(&reopened, &target_key, &fresh.session, total).await;
        remember_sample(
            json!({
                "forward": {"watch_at_subscribe":subscribed,"watch_after_move":null,"offline":offline,"after_destination_setup":after_setup},
                "reverse": {"watch_at_subscribe":reverse_subscribed,"watch_after_move":null,"offline":reversed,"after_restart":restarted},
            }),
            if translated {
                "apps-translated-id.json"
            } else {
                "apps-same-id.json"
            },
        );
    }
}
