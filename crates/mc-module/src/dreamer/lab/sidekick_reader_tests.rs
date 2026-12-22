use super::*;

const LIST: &str = "sidekick.module_requests";
const STOP: &str = "sidekick.module_stop";

fn sidekick_spec(fixture: &Fixture) -> Value {
    let mut spec = fixture.spec_value();
    spec["tools"] = json!(["sidekick"]);
    spec
}

fn task(num: u64, state: &str) -> Value {
    json!({"task":num, "state":state, "kind":"explore", "model":"fixture/model"})
}

fn request(session: &str, id: &str, tasks: &[Value]) -> Value {
    json!({"caller_session":session, "request_id":id, "title":"Read the code", "started_at_ms":100, "tasks":tasks})
}

async fn assert_end_cleanup(ends: Ends, expected_end: &str) {
    let fixture = Fixture::new();
    let mut spec = sidekick_spec(&fixture);
    spec["deadline_minutes"] = json!(1);
    let own_session = Arc::new(Mutex::new(None::<String>));
    let client = fixture
        .run_with(spec, ends, |client| {
            available_sidekick(client);
            if expected_end == "deadline" {
                client.cancel_delay = Some(Duration::from_secs(1));
            }
                let observed_session = own_session.clone();
                client.before_child_result = Some(Box::new(move |child| {
                    *observed_session.lock().unwrap() = Some(child.session.session.clone());
                }));
                client.core_handler = Some(Box::new(move |method, params| {
                    let observed = own_session.lock().unwrap();
                    let session = observed.as_deref().expect("the child run started");
                    let result = match method {
                        LIST => {
                            assert_eq!(params, &json!({"caller_session":session}));
                            let mut active = task(2, "running");
                            active["new_wire_field"] = json!({"ignored":true});
                            json!({"requests":[
                                request(session, "ours", &[task(1, "answered"), active, task(3, "stopped")]),
                                request("another-child", "theirs", &[task(1, "running")]),
                            ]})
                        }
                        STOP => {
                            assert_eq!(params, &json!({"request_id":"ours","tasks":[2]}));
                            request(session, "ours", &[task(1, "answered"), task(2, "stopped"), task(3, "stopped")])
                        }
                        other => panic!("unexpected call {other}"),
                    };
                    Box::pin(async move { Ok(json!({"result":result})) })
                }));
            })
            .await;
    let result = fixture.output("run.json");
    assert_eq!(result["stop"], expected_end);
    let session = result["child_session_id"].as_str().unwrap();
    let calls = client.core_calls.lock().unwrap();
    assert!(calls
        .iter()
        .filter(|(method, _)| method == LIST)
        .all(|(_, params)| params == &json!({"caller_session":session})));
    assert_eq!(
        calls.last(),
        Some(&(STOP.into(), json!({"request_id":"ours","tasks":[2]})))
    );
    let mut stopped = task(2, "stopped");
    stopped["caller_session"] = json!(session);
    stopped["request_id"] = json!("ours");
    stopped["reason"] = json!("review_ended");
    assert_eq!(
        result["sidekick_readers"],
        json!({"stopped":[stopped], "errors":[]})
    );
}

#[tokio::test]
async fn sidekick_reader_cleanup_after_finish() {
    assert_end_cleanup(Ends::Reply("done"), "model_finished").await;
}

#[tokio::test]
async fn sidekick_reader_cleanup_after_error() {
    assert_end_cleanup(Ends::Error("provider failed"), "error").await;
}

#[tokio::test]
async fn sidekick_reader_cleanup_after_cancellation() {
    let cancelled = serde_json::from_value(json!({"run_id":"run", "state":"cancelled"})).unwrap();
    assert_end_cleanup(Ends::Result(Box::new(cancelled)), "error").await;
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_cleanup_after_deadline() {
    assert_end_cleanup(Ends::NoResult, "deadline").await;
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_token_limit_counts_all_three_inputs_and_stops_once() {
    let fixture = Fixture::new();
    let mut spec = sidekick_spec(&fixture);
    spec["reader_input_tokens_max"] = json!(200);
    let stops = Arc::new(Mutex::new(Vec::new()));
    let client = fixture
        .run_with(spec, Ends::DelayedReply(Duration::from_secs(35)), |client| {
            available_sidekick(client);
            let stops = stops.clone();
            let session = Arc::new(Mutex::new(String::new()));
            client.core_handler = Some(Box::new(move |method, params| {
                let mut session = session.lock().unwrap();
                let mut stops = stops.lock().unwrap();
                let result = match method {
                    LIST => {
                        *session = params["caller_session"].as_str().unwrap().into();
                        let mut over = task(1, if stops.is_empty() { "running" } else { "stopped" });
                        over["input_tokens"] = json!(80);
                        over["cached_input_tokens"] = json!(60);
                        over["cache_write_tokens"] = json!(61);
                        over["steps"] = json!(3);
                        over["last_progress_at_ms"] = json!(15_000);
                        let mut equal = task(2, "running");
                        equal["input_tokens"] = json!(200);
                        json!({"requests":[request(&session, "ours", &[over, equal, task(3, "running")])]})
                    }
                    STOP => {
                        let tasks = params["tasks"].as_array().unwrap();
                        stops.push(tasks.clone());
                        let stopped = (1..=3).map(|id| {
                            task(id, if stops.iter().flatten().any(|stopped| stopped == &json!(id)) {
                                "stopped"
                            } else {
                                "running"
                            })
                        }).collect::<Vec<_>>();
                        request(&session, "ours", &stopped)
                    }
                    other => panic!("unexpected call {other}"),
                };
                Box::pin(async move { Ok(json!({"result":result})) })
            }));
        })
        .await;
    let calls = client.core_calls.lock().unwrap();
    assert_eq!(
        *stops.lock().unwrap(),
        vec![vec![json!(1)], vec![json!(2), json!(3)]]
    );
    assert_eq!(
        calls
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        [LIST, STOP, LIST, LIST, STOP]
    );
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "model_finished");
    assert_eq!(run["sidekick_readers"]["errors"], json!([]));
    let stopped = &run["sidekick_readers"]["stopped"];
    assert_eq!(
        stopped[0],
        json!({
            "caller_session":run["child_session_id"], "request_id":"ours", "reason":"token_limit",
            "task":1, "state":"stopped", "kind":"explore", "model":"fixture/model", "steps":3,
            "input_tokens":80, "cached_input_tokens":60, "cache_write_tokens":61, "last_progress_at_ms":15_000,
        })
    );
    assert_eq!(stopped[1]["reason"], "review_ended");
    assert_eq!(stopped[1]["task"], 2);
    assert_eq!(stopped[1]["input_tokens"], 200);
    assert!(stopped[1].get("cached_input_tokens").is_none());
    assert!(stopped[1].get("cache_write_tokens").is_none());
    assert_eq!(stopped[2]["reason"], "review_ended");
    assert_eq!(stopped[2]["task"], 3);
    assert!(stopped[2].get("input_tokens").is_none());
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_cleanup_budget_covers_both_list_and_stop() {
    let fixture = Fixture::new();
    let registry = Arc::new(Registry::default());
    let mut client = review_client(&registry, &[Ends::Reply("done")]);
    available_sidekick(&mut client);
    client.core_handler = Some(Box::new(|method, params| match method {
        LIST => {
            let session = params["caller_session"].as_str().unwrap().to_owned();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(7)).await;
                Ok(
                    json!({"result":{"requests":[request(&session, "ours", &[task(1, "running")])]}}),
                )
            })
        }
        STOP => Box::pin(std::future::pending()),
        other => panic!("unexpected call {other}"),
    }));
    let client = Arc::new(client);
    let start = fixture.start(&sidekick_spec(&fixture)).await.unwrap();
    let now = tokio::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(11),
        start.execute(client.clone(), registry, None),
    )
    .await
    .expect("an unresponsive Prefrontal must not hold the lab past the total cleanup budget");
    assert!(now.elapsed() <= Duration::from_secs(10));
    assert_eq!(client.core_calls.lock().unwrap().last().unwrap().0, STOP);
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "model_finished");
    assert_eq!(
        run["sidekick_readers"],
        json!({"stopped":[], "errors":["Sidekick cleanup timed out"]})
    );
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_no_poll_or_cleanup_if_tool_was_not_offered() {
    let fixture = Fixture::new();
    let client = fixture
        .run(
            fixture.spec_value(),
            Ends::DelayedReply(Duration::from_secs(35)),
        )
        .await;
    assert!(client.core_calls.lock().unwrap().is_empty());
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "model_finished");
    assert!(run.get("sidekick_readers").is_none());
}

#[tokio::test]
async fn sidekick_reader_records_refusals_except_not_found() {
    for (code, error_count) in [
        ("not_found", 0),
        ("not_permitted", 1),
        ("invalid_request", 1),
    ] {
        let fixture = Fixture::new();
        let client = fixture
            .run_with(sidekick_spec(&fixture), Ends::Reply("done"), |client| {
                available_sidekick(client);
                client.core_handler = Some(Box::new(move |method, params| {
                    let reply = match method {
                        LIST => {
                            let session = params["caller_session"].as_str().unwrap();
                            let open = request(session, "ours", &[task(1, "running")]);
                            json!({"result":{"requests":[open]}})
                        }
                        STOP => json!({"error":{"code":code,"message":"Prefrontal refused to stop this reader"}}),
                        other => panic!("unexpected call {other}"),
                    };
                    Box::pin(async move { Ok(reply) })
                }));
            })
            .await;
        let calls = client.core_calls.lock().unwrap();
        assert_eq!(calls.last().unwrap().0, STOP);
        let report = &fixture.output("run.json")["sidekick_readers"];
        assert_eq!(report["stopped"], json!([]));
        let errors = report["errors"].as_array().unwrap();
        assert_eq!(errors.len(), error_count, "{code}: {errors:?}");
        for error in errors {
            assert!(error
                .as_str()
                .unwrap()
                .contains("Prefrontal refused to stop this reader"));
        }
    }
}

fn one_reader(session: &str, reader: Value) -> Value {
    json!({"result":{"requests":[request(session, "ours", &[reader])]}})
}

fn assert_one_stop(client: &Client, methods: &[&str]) {
    let calls = client.core_calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|(method, _)| method.as_str())
            .collect::<Vec<_>>(),
        methods,
    );
    let (_, params) = calls.iter().find(|(method, _)| method == STOP).unwrap();
    assert_eq!(params, &json!({"request_id":"ours","tasks":[1]}));
}

async fn run_with_stop_reply(reply: impl Fn(&str) -> Value + Send + Sync + 'static) -> Value {
    let fixture = Fixture::new();
    let client = fixture
        .run_with(sidekick_spec(&fixture), Ends::Reply("done"), |client| {
            available_sidekick(client);
            let session = Mutex::new(String::new());
            client.core_handler = Some(Box::new(move |method, params| {
                let mut session = session.lock().unwrap();
                let value = match method {
                    LIST => {
                        *session = params["caller_session"].as_str().unwrap().into();
                        one_reader(&session, task(1, "running"))
                    }
                    STOP => json!({"result":reply(&session)}),
                    other => panic!("unexpected call {other}"),
                };
                Box::pin(async move { Ok(value) })
            }));
        })
        .await;
    assert_one_stop(&client, &[LIST, STOP]);
    fixture.output("run.json")
}

#[tokio::test]
async fn sidekick_reader_answered_during_stop_is_neither_stopped_nor_an_error() {
    let run = run_with_stop_reply(|session| request(session, "ours", &[task(1, "answered")])).await;
    assert_eq!(run["sidekick_readers"], json!({"stopped":[], "errors":[]}));
}

#[tokio::test]
async fn sidekick_reader_rejects_stop_replies_for_another_request_or_session() {
    for (other_request, other_session) in [(true, false), (false, true)] {
        let run = run_with_stop_reply(move |session| {
            request(
                if other_session { "other-chat" } else { session },
                if other_request {
                    "another-request"
                } else {
                    "ours"
                },
                &[task(1, "stopped")],
            )
        })
        .await;
        let error = format!(
            "{}, ours: Sidekick stop replied for a different request",
            run["child_session_id"].as_str().unwrap(),
        );
        assert_eq!(
            run["sidekick_readers"],
            json!({"stopped":[], "errors":[error]})
        );
    }
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_reconciles_pending_token_stop_when_review_ends() {
    let fixture = Fixture::new();
    let mut spec = sidekick_spec(&fixture);
    spec["reader_input_tokens_max"] = json!(200);
    let client = fixture
        .run_with(spec, Ends::DelayedReply(Duration::from_secs(16)), |client| {
            available_sidekick(client);
            let stop_started = Arc::new(AtomicBool::new(false));
            client.core_handler = Some(Box::new(move |method, params| match method {
                LIST => {
                    let session = params["caller_session"].as_str().unwrap();
                    let reader = if stop_started.load(Ordering::Relaxed) {
                        task(1, "stopped")
                    } else {
                        json!({
                            "task":1, "kind":"explore", "model":"fixture/model", "state":"running",
                            "steps":4, "input_tokens":150, "cached_input_tokens":30,
                            "cache_write_tokens":21, "last_progress_at_ms":14_000,
                        })
                    };
                    let reply = one_reader(session, reader);
                    Box::pin(async move { Ok(reply) })
                }
                STOP => {
                    let stop_started = stop_started.clone();
                    Box::pin(async move {
                        stop_started.store(true, Ordering::Relaxed);
                        std::future::pending().await
                    })
                }
                other => panic!("unexpected call {other}"),
            }));
        })
        .await;
    assert_one_stop(&client, &[LIST, STOP, LIST]);
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "model_finished");
    assert_eq!(
        run["sidekick_readers"],
        json!({"errors":[], "stopped":[{
            "caller_session":run["child_session_id"], "request_id":"ours", "reason":"token_limit",
            "task":1, "kind":"explore", "model":"fixture/model", "state":"stopped",
            "steps":4, "input_tokens":150, "cached_input_tokens":30,
            "cache_write_tokens":21, "last_progress_at_ms":14_000,
        }]}),
    );
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_does_not_stop_again_when_list_still_says_running() {
    let fixture = Fixture::new();
    let mut spec = sidekick_spec(&fixture);
    spec["reader_input_tokens_max"] = json!(200);
    let client = fixture
        .run_with(
            spec,
            Ends::DelayedReply(Duration::from_secs(35)),
            |client| {
                available_sidekick(client);
                let session = Mutex::new(String::new());
                client.core_handler = Some(Box::new(move |method, params| {
                    let mut session = session.lock().unwrap();
                    let reply = match method {
                        LIST => {
                            *session = params["caller_session"].as_str().unwrap().into();
                            let mut reader = task(1, "running");
                            reader["input_tokens"] = json!(201);
                            one_reader(&session, reader)
                        }
                        STOP => json!({"result":request(&session, "ours", &[task(1, "stopped")])}),
                        other => panic!("unexpected call {other}"),
                    };
                    Box::pin(async move { Ok(reply) })
                }));
            },
        )
        .await;
    assert_one_stop(&client, &[LIST, STOP, LIST, LIST]);
    let run = fixture.output("run.json");
    assert_eq!(
        run["sidekick_readers"],
        json!({"errors":[], "stopped":[{
            "caller_session":run["child_session_id"], "request_id":"ours", "reason":"token_limit",
            "task":1, "kind":"explore", "model":"fixture/model", "state":"stopped", "input_tokens":201,
        }]}),
    );
}

#[tokio::test(start_paused = true)]
async fn sidekick_reader_cleanup_does_not_consume_the_result_deadline() {
    let fixture = Fixture::new();
    let mut spec = sidekick_spec(&fixture);
    spec["deadline_minutes"] = json!(1);
    let began = tokio::time::Instant::now();
    let client = fixture
        .run_with(
            spec,
            Ends::DelayedReply(Duration::from_secs(55)),
            |client| {
                available_sidekick(client);
                let lists = AtomicU64::new(0);
                let session = Mutex::new(String::new());
                client.core_handler = Some(Box::new(move |method, params| match method {
                    LIST => {
                        let caller = params["caller_session"].as_str().unwrap();
                        *session.lock().unwrap() = caller.to_owned();
                        // The polls at 15, 30 and 45 seconds see no readers. The
                        // review finishes with five seconds until its deadline.
                        let reply = if lists.fetch_add(1, Ordering::Relaxed) < 3 {
                            json!({"result":{"requests":[]}})
                        } else {
                            one_reader(caller, task(1, "running"))
                        };
                        Box::pin(async move { Ok(reply) })
                    }
                    STOP => {
                        let session = session.lock().unwrap().clone();
                        Box::pin(async move {
                            tokio::time::sleep(Duration::from_secs(9)).await;
                            Ok(json!({"result":request(&session, "ours", &[task(1, "stopped")])}))
                        })
                    }
                    other => panic!("unexpected call {other}"),
                }));
            },
        )
        .await;
    assert_one_stop(&client, &[LIST, LIST, LIST, LIST, STOP]);
    assert!(began.elapsed() >= Duration::from_secs(64));
    let run = fixture.output("run.json");
    assert_eq!(run["stop"], "model_finished");
    assert_eq!(run["error"], Value::Null);
    assert_eq!(
        run["sidekick_readers"]["stopped"][0]["reason"],
        "review_ended"
    );
    assert_eq!(run["sidekick_readers"]["errors"], json!([]));
}

#[tokio::test]
async fn sidekick_reader_stops_queued_but_not_failed_or_unknown_states() {
    let fixture = Fixture::new();
    let client = fixture
        .run_with(sidekick_spec(&fixture), Ends::Reply("done"), |client| {
            available_sidekick(client);
            let session = Mutex::new(String::new());
            client.core_handler = Some(Box::new(move |method, params| {
                let mut session = session.lock().unwrap();
                let reply = match method {
                    LIST => {
                        *session = params["caller_session"].as_str().unwrap().into();
                        json!({"result":{"requests":[request(&session, "ours", &[
                            task(1, "queued"), task(2, "failed"), task(3, "future_terminal_state"),
                        ])]}})
                    }
                    STOP => json!({"result":request(&session, "ours", &[
                        task(1, "stopped"), task(2, "failed"), task(3, "future_terminal_state"),
                    ])}),
                    other => panic!("unexpected call {other}"),
                };
                Box::pin(async move { Ok(reply) })
            }));
        })
        .await;
    assert_one_stop(&client, &[LIST, STOP]);
    let run = fixture.output("run.json");
    assert_eq!(
        run["sidekick_readers"],
        json!({"errors":[], "stopped":[{
            "caller_session":run["child_session_id"], "request_id":"ours", "reason":"review_ended",
            "task":1, "kind":"explore", "model":"fixture/model", "state":"stopped",
        }]}),
    );
}
