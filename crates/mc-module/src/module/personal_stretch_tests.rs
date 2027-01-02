use super::*;
use serde_json::json;

#[derive(Clone, Copy, Default)]
enum Reply {
    #[default]
    Text,
    Refused,
    Overloaded,
    Closed,
    Invalid,
}

#[derive(Default)]
pub(super) struct App {
    calls: Mutex<Vec<(String, Value)>>,
    tasks: Mutex<HashMap<String, AppTask>>,
    changed: Notify,
    reply: Mutex<Reply>,
}

#[derive(Clone)]
struct AppTask {
    turn: Turn,
    text: String,
    model: String,
}

impl App {
    pub(super) async fn call(
        &self,
        runner: &MockRunner,
        method: &str,
        params: Value,
    ) -> Result<Value, ClientError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.into(), params.clone()));
        self.changed.notify_one();
        let task = || params["task_id"].as_str().unwrap();
        let reply = *self.reply.lock().unwrap();
        Ok(match method {
            "personal.task_model" => {
                assert_eq!(params["task"], crate::routing::SUMMARY_CONSUMER);
                if matches!(reply, Reply::Closed) {
                    return Err(ClientError::refused("app_closed", "the app is closed"));
                }
                let model = if matches!(reply, Reply::Refused) && self.count(method) > 1 {
                    "fallback"
                } else {
                    "model"
                };
                json!({"result":{"choice":{"provider":"test","model":model,"sign_in":"own-app-test",
                    "context":400_000,"output":32_000}}})
            }
            "personal.task_run" => {
                assert_eq!(params["task"], crate::routing::SUMMARY_CONSUMER);
                assert_eq!(params["entry"]["sign_in"], "own-app-test");
                let prompt = params["messages"].as_array().unwrap().last().unwrap()["text"]
                    .as_str()
                    .unwrap();
                let model = params["entry"]["model"].as_str().unwrap().to_owned();
                let (turn, text) = if params["system"]
                    == crate::summary::prompts::StretchPrompts::bundled().system
                {
                    (
                        Turn::Stretch,
                        if matches!(reply, Reply::Invalid) {
                            "No forms"
                        } else {
                            VALID
                        }
                        .into(),
                    )
                } else {
                    (
                        Turn::Ordinary,
                        mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(
                            prompt,
                        )),
                    )
                };
                assert!(self
                    .tasks
                    .lock()
                    .unwrap()
                    .insert(task().into(), AppTask { turn, text, model })
                    .is_none());
                json!({"result":{"task_id":task(),"state":"running"}})
            }
            "personal.task_result" => {
                let AppTask { turn, text, model } = self.tasks.lock().unwrap()[task()].clone();
                let hold = *runner.0.hold.lock().unwrap() == Some(turn);
                if hold {
                    runner.0.release.acquire().await.unwrap().forget();
                }
                match (turn, reply, model.as_str()) {
                    (Turn::Stretch, Reply::Refused, "model") => {
                        json!({"result":{"task_id":task(),"state":"failed","started":"no",
                            "code":"refused","message":"the app refused the question"}})
                    }
                    (Turn::Stretch, Reply::Overloaded, _) => {
                        json!({"result":{"task_id":task(),"state":"failed","started":"maybe",
                            "code":"overloaded","message":"the model is overloaded"}})
                    }
                    _ => {
                        json!({"result":{"task_id":task(),"state":"done","text":text,"cut":false}})
                    }
                }
            }
            "personal.task_end" => json!({"result":{"ended":true}}),
            other => panic!("unexpected app method {other}"),
        })
    }

    fn count(&self, method: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .count()
    }

    async fn wait_for(&self, method: &str, count: usize) {
        tokio::time::timeout(Duration::from_secs(120), async {
            while self.count(method) < count {
                self.changed.notified().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("wanted {count} {method} calls, saw {}", self.count(method)));
    }

    fn assert_ended(&self, count: usize) {
        let calls = self.calls.lock().unwrap();
        let conversations = |method: &str| {
            calls
                .iter()
                .filter(|(name, _)| name == method)
                .map(|(_, params)| params["conversation"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        let mut asked = conversations("personal.task_run");
        let mut ended = conversations("personal.task_end");
        assert_eq!(asked.len(), count);
        asked.sort_unstable();
        ended.sort_unstable();
        assert_eq!(ended, asked, "each dispatched conversation ends once");
    }
}

fn personal_route(f: &Fixture, chat: &str) -> Route {
    crate::personal::tests::route(
        f._dir.path(),
        chat,
        true,
        subc_protocol::scope::ScopeKind::Head,
    )
}

async fn publish(module: &Module<MockRunner>, owner: &SessionRef) {
    notice(module, owner, 2, 80_000);
    notice(module, owner, 3, 1_000);
    module.idle_foreground(owner).await.unwrap();
}

#[tokio::test]
async fn personal_stretch_waits_for_publication_while_the_agent_drains_its_backlog() {
    let f = Fixture::new(None);
    let module = f.module();
    let app = &f.runner.0.app;
    let personal = personal_route(&f, "own-chat");
    let agent = key("runner", "agent-chat");
    let db = module.inner.db.as_ref().unwrap();
    seed_history(db, &personal.session, 3);
    seed_history(db, &agent, 3);
    set_entries(&f.runner, 90, 30);
    setup_route(&module, personal.clone());
    setup(&module, &agent);
    f.runner
        .wait_for_stretch_update(|| {
            rows(&module, &agent)
                .iter()
                .filter(|r| r.has_text())
                .count()
                == 3
        })
        .await;
    assert_eq!(app.count("personal.task_model"), 0);
    assert_eq!(f.runner.sends(), [Turn::Stretch; 3]);

    publish(&module, &personal.session).await;
    app.wait_for("personal.task_end", 2).await;
    assert_eq!(
        rows(&module, &personal.session)
            .iter()
            .filter(|r| r.has_text())
            .count(),
        1
    );
    module.barrier(&personal.session).unwrap().await.unwrap();
    app.assert_ended(2);
    assert_eq!(f.runner.sends(), [Turn::Stretch; 3]);
}

#[tokio::test]
async fn personal_stretch_can_spend_a_wrapup_publication() {
    use cortexkit_role_user_commands as wire;

    let f = Fixture::new(None);
    let module = f.module();
    let route = personal_route(&f, "wrapup");
    let owner = route.session.clone();
    seed_history(module.inner.db.as_ref().unwrap(), &owner, 2);
    set_entries(&f.runner, 80, 30);
    setup_route(&module, route);
    module.idle_foreground(&owner).await.unwrap();
    let send = |body: Value| {
        let module = &module;
        async move {
            let body = serde_json::to_vec(&body).unwrap();
            module
                .command_on_personal_chat(crate::user_commands::decode(&body).unwrap().unwrap())
                .await
                .unwrap()
        }
    };
    let mut params = wire::ModulePreviewRequest::new(
        "wrapup",
        wire::Subject::session(wire::SessionRef::new(
            &owner.runner,
            &owner.harness,
            &owner.session,
        )),
        Default::default(),
        wire::Caller::new("desktop", "operator_app"),
    );
    params.args.insert("messages_to_keep".into(), json!(2));
    let preview = send(json!({"method":"commands.preview","params":&params})).await;
    assert_eq!(preview["available"], true, "{preview}");
    let preview: wire::Preview = serde_json::from_value(preview).unwrap();
    let run = wire::ModuleRunRequest::new(params, preview.version, "personal-stretch-wrapup");
    let answer = send(json!({"method":"commands.run","params":run})).await;
    assert_eq!(answer["outcome"], "scheduled", "{answer}");

    let app = &f.runner.0.app;
    app.wait_for("personal.task_end", 2).await;
    app.assert_ended(2);
    assert_eq!(
        rows(&module, &owner)
            .iter()
            .filter(|r| r.has_text())
            .count(),
        1
    );
    assert!(f.runner.sends().is_empty());
}

fn prepared(
    module: &Module<MockRunner>,
    session: &Session,
    result: Result<schedule::Checked, String>,
) -> stretch_worker::Event {
    let lease = ready(module.inner.stretch_queue.key(session.key()));
    stretch_worker::Event::prepared(lease, session.stretch_plan(&direct_settings()), result)
}

fn handle(
    worker: &mut stretch_worker::Worker,
    module: &Module<MockRunner>,
    session: &mut Session,
    event: stretch_worker::Event,
) {
    worker.handle(&module.inner, session, &direct_settings(), event);
}

fn send(worker: &mut stretch_worker::Worker, module: &Module<MockRunner>, session: &mut Session) {
    let event = prepared(module, session, due(module, session.key()));
    handle(worker, module, session, event);
}

async fn settle(
    worker: &mut stretch_worker::Worker,
    module: &Module<MockRunner>,
    session: &mut Session,
) {
    let app = &module.inner.client.0.app;
    let ended = app.count("personal.task_end");
    let event = tokio::time::timeout(Duration::from_secs(120), worker.next())
        .await
        .unwrap();
    assert!(matches!(event, stretch_worker::Event::Completed(_)));
    assert_eq!(
        app.count("personal.task_end"),
        ended,
        "the worker has not settled the result yet"
    );
    handle(worker, module, session, event);
    assert_eq!(worker.phase_name(), "idle");
}

#[tokio::test]
async fn personal_stretch_holds_only_one_permission_even_with_forty_owed() {
    let f = Fixture::new(None);
    let module = f.module();
    let mut session = direct_session_with_history(&module, &personal_route(&f, "forty"), true, 40);
    let mut worker = stretch_worker::Worker::default();
    let rows_before = rows(&module, session.key());
    assert_eq!(rows_before.len(), 40);
    assert!(rows_before.iter().all(|row| !row.has_text()));

    handle(
        &mut worker,
        &module,
        &mut session,
        stretch_worker::Event::Check(None),
    );
    assert_eq!(worker.phase_name(), "idle");
    worker.published();
    worker.published();
    send(&mut worker, &module, &mut session);
    settle(&mut worker, &module, &mut session).await;
    f.runner.0.app.wait_for("personal.task_end", 1).await;
    f.runner.0.app.assert_ended(1);
    assert_eq!(
        rows(&module, session.key())
            .iter()
            .filter(|r| r.has_text())
            .count(),
        1
    );
    handle(
        &mut worker,
        &module,
        &mut session,
        stretch_worker::Event::Check(None),
    );
    assert_eq!(worker.phase_name(), "idle");
    worker.published();
    assert_eq!(worker.phase_name(), "requested");
    let event = prepared(
        &module,
        &session,
        Ok(schedule::Checked::Due {
            stretch: Box::new(rows_before[1].clone()),
            input: "## 11-20 · importance 10 · Earlier changes\nWork.".into(),
            deletion_fence: module
                .inner
                .db
                .as_ref()
                .unwrap()
                .with_connection(|conn| mc_db::side_chats::Fence::capture(conn, &[]))
                .unwrap(),
        }),
    );
    handle(&mut worker, &module, &mut session, event);
    settle(&mut worker, &module, &mut session).await;
    f.runner.0.app.wait_for("personal.task_end", 2).await;
    f.runner.0.app.assert_ended(2);
    assert_eq!(
        rows(&module, session.key())
            .iter()
            .filter(|r| r.has_text())
            .count(),
        2
    );
}

#[tokio::test]
async fn personal_stretch_waits_and_read_failures_use_up_the_round_without_a_timer() {
    let f = Fixture::new(None);
    let module = f.module();
    let mut session = direct_session_with_history(&module, &personal_route(&f, "waits"), true, 2);
    let mut worker = stretch_worker::Worker::default();
    for (ending, result) in [
        ("stored wait", Ok(schedule::Checked::Wait(i64::MAX))),
        ("read failure", Err("input unavailable".into())),
    ] {
        worker.published();
        let event = prepared(&module, &session, result);
        handle(&mut worker, &module, &mut session, event);
        assert_eq!(worker.phase_name(), "idle");
        handle(
            &mut worker,
            &module,
            &mut session,
            stretch_worker::Event::Check(None),
        );
        assert_eq!(worker.phase_name(), "idle", "a check after {ending}");
    }
    assert_eq!(f.runner.0.app.count("personal.task_model"), 0);
}

#[tokio::test]
async fn personal_stretch_loses_an_unused_permission_when_the_chat_goes_quiet() {
    let f = Fixture::new(None);
    let module = f.module();
    let mut session =
        direct_session_with_history(&module, &personal_route(&f, "quiet-before-check"), true, 2);
    let mut worker = stretch_worker::Worker::default();
    worker.published();
    assert_eq!(worker.phase_name(), "requested");

    worker.go_quiet();
    worker.wake();
    handle(
        &mut worker,
        &module,
        &mut session,
        stretch_worker::Event::Check(None),
    );
    assert_eq!(worker.phase_name(), "idle");
    assert_eq!(f.runner.0.app.count("personal.task_model"), 0);
}

#[tokio::test]
async fn personal_stretch_gets_no_permission_from_an_empty_run_or_a_fold() {
    let f = Fixture::new(None);
    let module = f.module();
    let mut session = direct_session_with_history(&module, &personal_route(&f, "empty"), true, 2);
    session.note_stretch_check();
    assert!(!session.take_stretch_check());
    session
        .summary_finished(&f.runner, &direct_settings(), Ok(None), 1)
        .await;
    assert!(!session.take_stretch_check());

    session.take_management(crate::management::Management::HeadOnly);
    assert!(!session.supports_stretch_writes());
    assert!(!session.stretch_write_admitted(&direct_settings()));
}

#[tokio::test]
async fn personal_stretch_refusal_closed_app_and_invalid_reply_do_not_retry() {
    for reply in [Reply::Refused, Reply::Closed, Reply::Invalid] {
        let f = Fixture::new(None);
        let module = f.module();
        let mut session =
            direct_session_with_history(&module, &personal_route(&f, "failed"), true, 2);
        let app = &f.runner.0.app;
        *app.reply.lock().unwrap() = reply;
        let mut worker = stretch_worker::Worker::default();
        worker.published();
        send(&mut worker, &module, &mut session);
        settle(&mut worker, &module, &mut session).await;
        let ended = usize::from(!matches!(reply, Reply::Closed));
        assert_eq!(
            app.count("personal.task_model"),
            1,
            "never select the fallback model"
        );
        assert_eq!(app.count("personal.task_run"), ended);
        if ended != 0 {
            app.wait_for("personal.task_end", ended).await;
        }
        app.assert_ended(ended);
        assert!(rows(&module, session.key()).iter().all(|r| !r.has_text()));
        assert!(rows(&module, session.key())[0].next_attempt_at.is_some());
        handle(
            &mut worker,
            &module,
            &mut session,
            stretch_worker::Event::Check(None),
        );
        assert_eq!(worker.phase_name(), "idle");
        assert!(f.runner.sends().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn personal_stretch_does_not_retry_an_overloaded_model() {
    let f = Fixture::new(None);
    let module = f.module();
    let mut session =
        direct_session_with_history(&module, &personal_route(&f, "overloaded"), true, 2);
    let app = &f.runner.0.app;
    *app.reply.lock().unwrap() = Reply::Overloaded;
    let mut worker = stretch_worker::Worker::default();
    worker.published();
    send(&mut worker, &module, &mut session);

    let event = worker.next().await;
    assert!(matches!(event, stretch_worker::Event::Completed(_)));
    assert_eq!(
        app.count("personal.task_run"),
        1,
        "an overload must not resend the question after backoff"
    );
    assert_eq!(app.count("personal.task_model"), 1);
    handle(&mut worker, &module, &mut session, event);
    app.wait_for("personal.task_end", 1).await;
    app.assert_ended(1);
    assert!(!rows(&module, session.key())[0].has_text());
}

#[tokio::test]
async fn personal_stretch_quiet_time_finishes_the_write_without_starting_another() {
    let f = Fixture::new(Some(Turn::Stretch));
    let module = f.module();
    let mut session = direct_session_with_history(&module, &personal_route(&f, "quiet"), true, 2);
    let mut worker = stretch_worker::Worker::default();
    worker.published();
    send(&mut worker, &module, &mut session);
    let app = &f.runner.0.app;
    app.wait_for("personal.task_result", 1).await;
    worker.go_quiet();
    assert!(worker.in_flight());
    assert_eq!(app.count("personal.task_end"), 0);
    f.runner.0.release.add_permits(1);
    settle(&mut worker, &module, &mut session).await;
    app.wait_for("personal.task_end", 1).await;
    app.assert_ended(1);
    assert!(rows(&module, session.key())[0].has_text());
    worker.wake();
    assert_eq!(worker.phase_name(), "idle");
}

#[tokio::test]
async fn personal_stretch_saves_a_paid_text_again_but_never_asks_for_it_twice() {
    for store_recovers in [true, false] {
        let f = Fixture::new(None);
        let module = f.module();
        let mut session =
            direct_session_with_history(&module, &personal_route(&f, "store"), true, 2);
        let store = |sql: &str| {
            module
                .inner
                .db
                .as_ref()
                .unwrap()
                .with_connection(|conn| conn.execute_batch(sql))
                .unwrap();
        };
        store(
            "CREATE TRIGGER refuse_stretch_text BEFORE UPDATE OF p4 ON history_stretches
            BEGIN SELECT RAISE(FAIL, 'could not store stretch'); END;",
        );
        let mut worker = stretch_worker::Worker::default();
        worker.published();
        send(&mut worker, &module, &mut session);
        let app = &f.runner.0.app;
        let mut saves = 0;
        while worker.phase_name() != "idle" {
            let event = tokio::time::timeout(Duration::from_secs(120), worker.next())
                .await
                .unwrap();
            assert!(matches!(event, stretch_worker::Event::Completed(_)));
            assert_eq!(
                app.count("personal.task_end"),
                0,
                "the text isn't stored yet"
            );
            handle(&mut worker, &module, &mut session, event);
            saves += 1;
            if saves == 1 && store_recovers {
                store("DROP TRIGGER refuse_stretch_text");
            }
        }
        assert_eq!(saves, if store_recovers { 2 } else { 4 });
        app.wait_for("personal.task_end", 1).await;
        app.assert_ended(1);
        assert_eq!(rows(&module, session.key())[0].has_text(), store_recovers);
    }
}

#[tokio::test]
async fn personal_stretch_move_or_erasure_ends_an_unanswered_conversation() {
    for moving in [true, false] {
        let f = Fixture::new(Some(Turn::Stretch));
        let module = f.module();
        let mut session =
            direct_session_with_history(&module, &personal_route(&f, "leaving"), true, 2);
        let mut worker = stretch_worker::Worker::default();
        worker.published();
        send(&mut worker, &module, &mut session);
        let app = &f.runner.0.app;
        app.wait_for("personal.task_result", 1).await;
        if moving {
            worker.pause_for_move();
            worker.resume_from_move(true);
            assert_eq!(worker.phase_name(), "idle");
        }
        drop(worker);
        app.wait_for("personal.task_end", 1).await;
        app.assert_ended(1);
        let row = &rows(&module, session.key())[0];
        assert!(!row.has_text());
        assert_eq!(row.next_attempt_at, None);
    }
}

#[tokio::test]
async fn personal_stretch_restart_does_not_replace_an_unanswered_question() {
    let f = Fixture::new(Some(Turn::Stretch));
    let mut route = personal_route(&f, "restarted");
    route.session.harness = "pi".into();
    let app = &f.runner.0.app;
    let module = f.module();
    let mut session = direct_session_with_history(&module, &route, true, 2);
    let mut worker = stretch_worker::Worker::default();
    worker.published();
    send(&mut worker, &module, &mut session);
    app.wait_for("personal.task_result", 1).await;
    drop(module);
    let event = tokio::time::timeout(Duration::from_secs(120), worker.next())
        .await
        .unwrap();
    assert!(matches!(event, stretch_worker::Event::Abandoned));
    drop(worker);
    app.wait_for("personal.task_end", 1).await;
    app.assert_ended(1);

    let module = f.module();
    *f.runner.0.hold.lock().unwrap() = None;
    set_entries(&f.runner, 80, 30);
    setup_route(&module, route.clone());
    module.idle_foreground(&route.session).await.unwrap();
    assert_eq!(app.count("personal.task_model"), 1);
    assert!(rows(&module, &route.session).iter().all(|r| !r.has_text()));

    publish(&module, &route.session).await;
    app.wait_for("personal.task_end", 3).await;
    app.assert_ended(3);
    assert_eq!(
        rows(&module, &route.session)
            .iter()
            .filter(|r| r.has_text())
            .count(),
        1
    );
    assert!(f.runner.sends().is_empty());
}
