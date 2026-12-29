use std::collections::VecDeque;

use super::{test_support::Owner, *};
use cortexkit_role_llm_runner::run::{states, Finish};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/own-tasks-v1-preview");
const CHAT: &str = "own-7c1f0a52d9e84b36-ses_00000000000000000000000000000001";

fn fixture(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(format!("{FIXTURES}/{name}.json")).unwrap()).unwrap()
}

fn child() -> Child {
    Child {
        session: SessionRef::new(OWNER, "opencode2", "fixture-child"),
        project_root: None,
        payer: crate::client::Payer::Unnamed,
    }
}

fn adapter(owner: Arc<Owner>) -> OwnApp<Owner> {
    OwnApp::new(
        owner,
        Target::Chat(SessionRef::new(OWNER, "opencode2", CHAT)),
        crate::routing::SUMMARY_CONSUMER,
    )
}

fn select() -> SelectRequest {
    crate::routing::summary_select(OWNER, "opencode2", &[])
}

fn request(answer: &SelectAnswer, send: &str, question: &str) -> SendRequest {
    let mut request = SendRequest::new(question, send);
    request.route_decision_id = Some(answer.decision_id.clone());
    let mut model = json!({"provider": answer.route.provider, "model": answer.route.model});
    if let Some(effort) = &answer.route.variant {
        model["variant"] = json!(effort);
    }
    request.runner_params.insert("model".into(), model);
    request
        .runner_params
        .insert("system".into(), json!("You write summaries."));
    request
        .runner_params
        .insert("generation".into(), json!({"max_output_tokens": 32_000}));
    request
}

#[test]
fn preview_sums_match_every_copied_file() {
    let sumfile = std::fs::read(format!("{FIXTURES}/SHA256SUMS")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&sumfile)),
        "3d7308e04ce31fed33a1c27006fac1c55a5ca1614072ad4a66598feb24985801"
    );
    for line in std::str::from_utf8(&sumfile).unwrap().lines() {
        let (expected, path) = line.split_once("  ").unwrap();
        let contents = std::fs::read(format!("{FIXTURES}/{path}")).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(contents)),
            expected,
            "{path}"
        );
    }
}

#[tokio::test]
async fn preview_replays_all_four_calls_with_the_same_conversation() {
    let mut replay: VecDeque<_> = [
        ("1-model-summary", "1-model-summary"),
        ("2-model-second-try", "2-model-second-try"),
        ("3-model-nightly", "3-model-nightly"),
        ("4-model-app-closed", "4-model-app-closed"),
        ("5-run-first-question", "5-run-first-question"),
        ("6-result-still-running", "6-result-still-running"),
        ("7-result-done", "7-result-done"),
        ("8-run-second-question", "8-run-second-question"),
        ("7-result-done", "9-result-second-question"),
        ("10-end", "10-end"),
    ]
    .into();
    let owner = Arc::new(Owner::new(move |method, params| {
        let (request, reply) = replay.pop_front().unwrap();
        let mut expected = fixture(&format!("{request}.request"));
        assert_eq!(expected["method"], method);
        for field in ["task_id", "conversation"] {
            if expected["params"].get(field).is_some() {
                expected["params"][field] = params[field].clone();
            }
        }
        if expected["params"].get("timeout_ms").is_some() {
            assert_eq!(params["timeout_ms"], 20 * 60 * 1_000);
            expected["params"]["timeout_ms"] = params["timeout_ms"].clone();
        }
        assert_eq!(&expected["params"], params);
        let mut reply = fixture(&format!("{reply}.reply"));
        if reply["result"].get("task_id").is_some() {
            reply["result"]["task_id"] = params["task_id"].clone();
        }
        Ok(reply)
    }));
    let app = adapter(owner.clone());
    let choice = app.select(select()).await.unwrap();
    assert_eq!(choice.context_window, 200_000);
    assert_eq!(choice.max_output_tokens, 64_000);
    let second = app
        .select(select().with_exclude(vec![exclusion_key(&choice)]))
        .await
        .unwrap();
    assert_eq!(second.route.variant.as_deref(), Some("low"));
    let mut nightly_select = select();
    nightly_select.consumer = "magic-context.dream.importance".into();
    let nightly = OwnApp::new(
        owner.clone(),
        Target::Project {
            harness: "pi".into(),
            profile_id: "prof-f2a96b30417de58c".into(),
            project_id: "pj-0000000000000001".into(),
        },
        &nightly_select.consumer,
    );
    assert_eq!(
        nightly.select(nightly_select).await.unwrap_err().code,
        "cost_unknown"
    );
    let mut closed_select = select();
    closed_select.consumer = "magic-context.dream.importance".into();
    let closed = OwnApp::new(
        owner.clone(),
        Target::Project {
            harness: "opencode2".into(),
            profile_id: "prof-7c1e0a52d9b34f16".into(),
            project_id: "pj-0000000000000001".into(),
        },
        &closed_select.consumer,
    );
    assert_eq!(
        closed.select(closed_select).await.unwrap_err().code,
        "app_closed"
    );

    let child = child();
    let first = app
        .send_child(&child, request(&choice, "one", "Sum this up: …"))
        .await
        .unwrap()
        .run_id
        .unwrap();
    let res = RunResultRequest::new(&first);
    assert_eq!(
        app.child_result(&child, res.clone()).await.unwrap().state,
        states::ACTIVE
    );
    let result = app.child_result(&child, res).await.unwrap();
    assert_eq!(result.finish, Some(Finish::Stop));
    assert_eq!(result.usage.unwrap().cache_write_tokens, Some(48_210));
    let turn_two = request(&choice, "two", "Compare it with these memories: …");
    let second = app
        .send_child_task(&child, turn_two, false, None)
        .await
        .unwrap()
        .run_id
        .unwrap();
    assert_ne!(second, first);
    app.child_result(&child, RunResultRequest::new(second))
        .await
        .unwrap();
    app.child_done(&child).await;
    app.child_done(&child).await;
    let all = owner.calls();
    assert_eq!(all.len(), 10);
    assert_eq!(all[4].1["conversation"], all[7].1["conversation"]);
    assert_eq!(all[7].1["conversation"], all[9].1["conversation"]);
}

#[test]
fn preview_failure_and_refusal_rows_keep_their_meanings() {
    let expected = [
        ("model_unavailable_now", NEVER_STARTED),
        ("limit", NEVER_STARTED),
        ("sign_in", NEVER_STARTED),
        ("too_long", NEVER_STARTED),
        ("content_refused", FAILED_CLASS),
        ("refused", NEVER_STARTED),
        ("offline", NEVER_STARTED),
        ("overloaded", NEVER_STARTED),
        ("timed_out", FAILED_CLASS),
        ("app_closed", NEVER_STARTED),
        ("interrupted", FAILED_CLASS),
        ("ended", "cancelled"),
        ("failed", FAILED_CLASS),
    ];
    let cases = fixture("failures");
    assert_eq!(cases.as_array().unwrap().len(), expected.len());
    for (row, (code, class)) in cases.as_array().unwrap().iter().zip(expected) {
        let result = wire::answer::<TaskReply>(wire::RESULT, row["reply"].clone())
            .unwrap()
            .result()
            .unwrap();
        if code == "ended" {
            assert_eq!(result.state, class);
        } else {
            let error = result.error.unwrap();
            assert_eq!(error.provider_code, code);
            assert_eq!(error.class, class);
            if code == "limit" {
                assert_eq!(error.retry_after_secs, Some(5_400.0));
            }
        }
    }
    let refusals = fixture("refusals");
    let expected = [
        "tools_unsupported",
        "unknown_chat",
        "task_id_reuse",
        "conversation_busy",
        "outcome_unknown",
    ];
    assert_eq!(refusals.as_array().unwrap().len(), expected.len());
    for (row, code) in refusals.as_array().unwrap().iter().zip(expected) {
        let error = wire::task_refusal(
            wire::answer::<Value>(row["method"].as_str().unwrap(), row["reply"].clone())
                .unwrap_err(),
        );
        assert_eq!(error.code.as_deref(), Some(code));
        assert_eq!(error.outcome_unknown, code == "outcome_unknown");
    }
}

#[test]
fn unknown_failure_is_failed_and_unknown_members_are_ignored() {
    let mut body = fixture("failures")[0]["reply"].clone();
    body["result"]["code"] = json!("future_failure");
    body["result"]["future_field"] = json!(true);
    let result = wire::answer::<TaskReply>(wire::RESULT, body.clone())
        .unwrap()
        .result()
        .unwrap();
    assert_eq!(result.error.unwrap().provider_code, "failed");
    body["result"].as_object_mut().unwrap().remove("started");
    assert!(wire::answer::<TaskReply>(wire::RESULT, body).is_err());
}

#[tokio::test]
async fn exclusions_keep_two_sign_ins_of_the_same_model_separate() {
    let mut index = 0;
    let owner = Arc::new(Owner::new(move |method, params| {
        assert_eq!(method, wire::MODEL);
        let first =
            json!({"provider":"anthropic","model":"claude-haiku-5-5","sign_in":"user/one:id"});
        let second =
            json!({"provider":"anthropic","model":"claude-haiku-5-5","sign_in":"user/two:id"});
        let (tried, picked) = match index {
            0 => (json!([]), first.clone()),
            1 => (json!([first.clone()]), second.clone()),
            _ => (json!([first, second]), json!(null)),
        };
        assert_eq!(params["tried"], tried);
        index += 1;
        if picked.is_null() {
            Ok(
                json!({"result":{"none":{"code":"tried_out","message":"no more sign-ins","retryable":false}}}),
            )
        } else {
            let mut answer = fixture("1-model-summary.reply");
            answer["result"]["choice"]["sign_in"] = picked["sign_in"].clone();
            Ok(answer)
        }
    }));
    let app = adapter(owner);
    let first = app.select(select()).await.unwrap();
    let second = app
        .select(select().with_exclude(vec![exclusion_key(&first)]))
        .await
        .unwrap();
    assert_eq!(first.route, second.route);
    let error = app
        .select(select().with_exclude(vec![
            exclusion_key(&first),
            exclusion_key(&second),
            "managed/model".into(),
        ]))
        .await
        .unwrap_err();
    assert_eq!(error.code, "tried_out");
}

#[tokio::test]
async fn restart_reads_the_same_task_and_never_resends_an_unremembered_prefix() {
    let owner = Arc::new(Owner::new(|method, params| match method {
        wire::MODEL => Ok(fixture("1-model-summary.reply")),
        wire::RUN => Ok(json!({"result":{"task_id":params["task_id"],"state":"running"}})),
        wire::RESULT => Ok(
            json!({"result":{"task_id":params["task_id"],"state":"done","text":"reply\n","cut":false}}),
        ),
        wire::END => Ok(json!({"result":{"ended":true}})),
        _ => panic!("{method}"),
    }));
    let child = child();
    let app = adapter(owner.clone());
    let choice = app.select(select()).await.unwrap();
    let first = app
        .send_child(&child, request(&choice, "one", "summary"))
        .await
        .unwrap()
        .run_id
        .unwrap();
    drop(app);
    let app = adapter(owner.clone());
    let send = app
        .child_send_status(&child, SendStatusRequest::new("one"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(send.run_id.as_deref(), Some(first.as_str()));
    let result = app
        .child_result(&child, RunResultRequest::new(&first))
        .await
        .unwrap();
    assert_eq!(result.final_message.unwrap().text, "reply\n");
    let error = app
        .send_child_task(&child, request(&choice, "two", "compare"), false, None)
        .await
        .unwrap_err();
    assert_eq!(error.code.as_deref(), Some(NEVER_STARTED));
    app.child_done(&child).await;
    let calls = owner.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|(method, _)| method == wire::RUN)
            .count(),
        1
    );
    assert_eq!(calls[2].1["task_id"], first);
    assert_eq!(calls[3].1["task_id"], first);
}

#[tokio::test]
async fn a_request_with_tools_does_not_leave_and_an_entry_survives_restart() {
    let owner = Arc::new(Owner::new(|method, params| match method {
        wire::MODEL => Ok(fixture("2-model-second-try.reply")),
        wire::RUN => {
            assert_eq!(
                params["entry"],
                json!({"provider":"openai","model":"gpt-6.3-astra","effort":"low","sign_in":"si-9be07f3312ac65d4"})
            );
            Ok(json!({"result":{"task_id":params["task_id"],"state":"running"}}))
        }
        _ => panic!("{method}"),
    }));
    let app = adapter(owner.clone());
    let choice = app.select(select()).await.unwrap();
    let mut with_tools = request(&choice, "one", "text");
    with_tools
        .runner_params
        .insert("tools".into(), json!([{"name":"read"}]));
    let child = child();
    assert_eq!(
        app.send_child(&child, with_tools)
            .await
            .unwrap_err()
            .code
            .as_deref(),
        Some("tools_unsupported")
    );
    assert_eq!(owner.calls().len(), 1);
    drop(app);
    let fresh = adapter(owner.clone());
    fresh
        .send_child(&child, request(&choice, "one", "text"))
        .await
        .unwrap();
    assert_eq!(owner.calls().len(), 2);
}

#[tokio::test]
async fn a_busy_conversation_reads_the_earlier_task_then_retries_the_same_request_once() {
    let mut sends = 0;
    let owner = Arc::new(Owner::new(move |method, params| match method {
        wire::MODEL => Ok(fixture("1-model-summary.reply")),
        wire::RUN => {
            sends += 1;
            if sends == 2 {
                Err(ClientError::refused(
                    "conversation_busy",
                    "the earlier question is still open",
                ))
            } else {
                Ok(json!({"result":{"task_id":params["task_id"],"state":"running"}}))
            }
        }
        wire::RESULT => Ok(
            json!({"result":{"task_id":params["task_id"],"state":"done","text":"reply\n","cut":false}}),
        ),
        _ => panic!("{method}"),
    }));
    let app = adapter(owner.clone());
    let choice = app.select(select()).await.unwrap();
    let child = child();
    let first = app
        .send_child(&child, request(&choice, "one", "summary"))
        .await
        .unwrap()
        .run_id
        .unwrap();
    app.child_result(&child, RunResultRequest::new(&first))
        .await
        .unwrap();
    app.send_child_task(&child, request(&choice, "two", "compare"), false, None)
        .await
        .unwrap();
    let calls = owner.calls();
    assert_eq!(calls[4].0, wire::RESULT);
    assert_eq!(calls[4].1["task_id"], first);
    assert_eq!(calls[3], calls[5]);
}

#[tokio::test]
async fn finish_work_ends_read_answers_once_and_leaves_running_questions_for_follow() {
    let owner = Arc::new(Owner::new(|method, params| match method {
        wire::MODEL => Ok(fixture("1-model-summary.reply")),
        wire::RUN => Ok(json!({"result":{"task_id":params["task_id"],"state":"running"}})),
        wire::RESULT => Ok(
            json!({"result":{"task_id":params["task_id"],"state":"done","text":"reply","cut":false}}),
        ),
        wire::END => Ok(json!({"result":{"ended":true}})),
        _ => panic!("{method}"),
    }));
    let app = adapter(owner.clone());
    let choice = app.select(select()).await.unwrap();
    let first = child();
    let first_run = app
        .send_child(&first, request(&choice, "one", "first"))
        .await
        .unwrap()
        .run_id
        .unwrap();
    let mut second = child();
    second.session.session = "other-child".into();
    app.send_child(&second, request(&choice, "one", "second"))
        .await
        .unwrap();
    app.child_result(&first, RunResultRequest::new(first_run))
        .await
        .unwrap();
    app.finish_work().await;
    app.finish_work().await;
    let calls = owner.calls();
    let ends: Vec<_> = calls
        .iter()
        .filter(|(method, _)| method == wire::END)
        .collect();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].1["conversation"], calls[1].1["conversation"]);
    assert_ne!(ends[0].1["conversation"], calls[2].1["conversation"]);
}

#[tokio::test]
async fn app_send_rechecks_input_authority_at_the_transport_boundary() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let owner = Arc::new(Owner::new(|method, _| {
        assert_eq!(
            method,
            wire::MODEL,
            "changed input authority let a send leave"
        );
        Ok(fixture("1-model-summary.reply"))
    }));
    let app = adapter(owner.clone());
    let selection = app.select(select()).await.unwrap();
    let visits = Arc::new(AtomicUsize::new(0));
    let check = {
        let visits = visits.clone();
        Arc::new(move || visits.fetch_add(1, Ordering::Relaxed) == 0)
    };
    let error = app
        .send_child_task(
            &child(),
            request(&selection, "one", "question"),
            true,
            Some(check),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code.as_deref(), Some(INPUT_NOT_ADMITTED));
    assert_eq!(visits.load(Ordering::Relaxed), 2);
    assert_eq!(owner.calls().len(), 1);
}

#[tokio::test]
async fn app_accepts_a_model_choice_with_an_unfamiliar_or_missing_source() {
    let mut replies = [
        Some(json!("future_source")),
        None,
        Some(json!({"future": true})),
    ]
    .into_iter();
    let owner = Arc::new(Owner::new(move |method, _| {
        assert_eq!(method, wire::MODEL);
        let mut reply = fixture("1-model-summary.reply");
        let choice = reply["result"]["choice"].as_object_mut().unwrap();
        if let Some(source) = replies.next().unwrap() {
            choice.insert("source".into(), source);
        } else {
            choice.remove("source");
        }
        Ok(reply)
    }));
    let app = adapter(owner);
    for _ in 0..3 {
        assert_eq!(
            app.select(select()).await.unwrap().route.model,
            "claude-haiku-5-5"
        );
    }
}
