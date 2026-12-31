use super::*;
use cortexkit_role_llm_runner::send::REASON_HOST_REFUSED;

#[tokio::test(start_paused = true)]
async fn an_unknown_named_summary_run_is_not_sent_again() {
    let client = Client::new(vec![active()], vec![RunResult::new("run", "unknown")]);
    let result = run(&client, None, &account_wait_send_tests::job()).await;
    let sends = client.sends.lock().unwrap();
    assert_eq!(
        sends.len(),
        1,
        "an accepted run was lost; fresh decision/send IDs: {:?}; result: {result:?}",
        sends
            .iter()
            .map(|(_, send)| (&send.route_decision_id, &send.send_id))
            .collect::<Vec<_>>()
    );
    assert!(matches!(result, Err(SummaryError::OutcomeUnknown(_))));
}

#[tokio::test(start_paused = true)]
async fn a_completed_summary_without_a_final_message_is_not_sent_again() {
    let client = Client::new(
        vec![active()],
        vec![RunResult::new("run", states::COMPLETED)],
    );
    let result = run(&client, None, &account_wait_send_tests::job()).await;
    assert_eq!(
        client.sends.lock().unwrap().len(),
        1,
        "a completed run's reply could not be read: {result:?}"
    );
    assert!(matches!(result, Err(SummaryError::OutcomeUnknown(_))));
}

#[tokio::test(start_paused = true)]
async fn explicit_named_result_refusals_do_not_start_another_send() {
    for code in [
        crate::client::OUTCOME_UNKNOWN,
        "unknown_run",
        "unknown_session",
    ] {
        let mut client = Client::new(vec![active()], vec![]);
        client.first_result_refusal = Some(ClientError::refused(code, "the result is gone"));
        let result = run(&client, None, &account_wait_send_tests::job()).await;
        assert_eq!(client.sends.lock().unwrap().len(), 1, "{code}: {result:?}");
        assert!(
            matches!(result, Err(SummaryError::OutcomeUnknown(_))),
            "{code}: {result:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn empty_and_structured_replies_keep_the_known_reply_fallback() {
    let structured = serde_json::from_value(serde_json::json!({
        "mode": "json_schema", "enforcement": "enforced", "validation": "passed", "value": {"done": true}
    })).unwrap();
    for reply in [
        completed(""),
        RunResult::new("run", states::COMPLETED).with_structured_output(structured),
    ] {
        let client = Client::new(vec![active()], vec![reply]);
        let result = run(&client, None, &account_wait_send_tests::job()).await;
        assert!(result.unwrap().is_some());
        assert_eq!(client.sends.lock().unwrap().len(), 2);
    }
}

async fn direct(client: &Client, send: SendKind) -> Result<Reply, SummaryError> {
    send_and_wait(
        client,
        &child(),
        "first",
        "prompt",
        &direct_model(&ModelRef::new("provider", "model"), send),
        &mut None,
    )
    .await
}

async fn recorded(client: &Client, send: SendKind) -> (Result<String, SummaryError>, ObservedSend) {
    let mut observed = ObservedSend::default();
    let reply = send_and_wait_recorded(
        client,
        &child(),
        "first",
        "prompt",
        &direct_model(&ModelRef::new("provider", "model"), send),
        &mut None,
        &mut observed,
    )
    .await
    .and_then(Ended::completed)
    .map(|reply| reply.text);
    (reply, observed)
}

const SEND_KINDS: [SendKind; 4] = [
    SendKind::TurnOne,
    SendKind::TurnTwo,
    SendKind::FactCheck,
    SendKind::Dream,
];

fn one_send(client: &Client) -> String {
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].0, child());
    serde_json::to_string(&sends[0].1).unwrap()
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_paused_run_resumes_for_each_send_kind() {
    let mut results = Vec::new();
    for kind in SEND_KINDS {
        let client = Client::new(
            vec![restart_reply()],
            vec![restart_result(), completed("resumed")],
        );
        let (reply, observed) = recorded(&client, kind).await;
        results.push((kind, client, reply, observed));
    }
    assert_eq!(
        results
            .iter()
            .map(|(_, _, reply, _)| reply.as_deref())
            .collect::<Vec<_>>(),
        [Ok("resumed"); 4]
    );
    for (kind, client, _, observed) in results {
        let active = Client::new(vec![active()], vec![restart_result(), completed("resumed")]);
        assert_eq!(recorded(&active, kind).await.0.as_deref(), Ok("resumed"));
        assert_eq!(one_send(&client), one_send(&active));
        assert_eq!(*client.reads.lock().unwrap(), ["run", "run"], "{kind:?}");
        assert!(
            observed.accepted && observed.finished && !observed.never_delivered,
            "{kind:?}"
        );
        assert_eq!(observed.run_id.as_deref(), Some("run"));
    }
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_turn_one_follows_paused_run_after_a_lost_ack() {
    let client = Client {
        lose_ack_at: Some(1),
        ..Client::new(vec![restart_reply()], vec![restart_result()])
    };
    assert!(run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap()
        .is_some());
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].0, sends[1].0);
    assert_eq!(
        serde_json::to_vec(&sends[0].1).unwrap(),
        serde_json::to_vec(&sends[1].1).unwrap()
    );
    assert_eq!(*client.reads.lock().unwrap(), ["run", "run"]);
    assert_eq!(*client.reports.lock().unwrap(), [Outcome::Completed]);
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_pending_without_a_run_resends_and_follows_the_paused_run() {
    for kind in SEND_KINDS {
        let mut pending = SendReply::new("pending");
        pending.submission_id = Some("queued".into());
        let client = Client::new(
            vec![pending, restart_reply()],
            vec![restart_result(), completed("resumed")],
        );
        let (reply, observed) = recorded(&client, kind).await;
        assert_eq!(reply.as_deref(), Ok("resumed"), "{kind:?}");
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].0, sends[1].0);
        assert_eq!(
            serde_json::to_vec(&sends[0].1).unwrap(),
            serde_json::to_vec(&sends[1].1).unwrap()
        );
        assert_eq!(*client.reads.lock().unwrap(), ["run", "run"]);
        assert!(observed.accepted && !observed.never_delivered);
        assert_eq!(observed.run_id.as_deref(), Some("run"));
    }
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_non_run_states_are_refused() {
    let mut paused_with_submission = SendReply::new("paused").with_pause_reason("restart");
    paused_with_submission.submission_id = Some("queued".into());
    for (answer, message) in [
        (
            SendReply::new("paused").with_pause_reason("restart"),
            "the runner did not start a run: paused",
        ),
        (
            paused_with_submission,
            "the runner did not start a run: paused",
        ),
        (
            SendReply::new("future_state").with_run_id("run"),
            "the runner did not start a run: future_state",
        ),
        (
            SendReply::new("completed").with_run_id("run"),
            "the runner did not start a run: completed",
        ),
    ] {
        let client = Client::new(vec![answer], vec![]);
        let (reply, observed) = recorded(&client, SendKind::TurnOne).await;
        assert_eq!(reply, Err(SummaryError::Failed(message.into())));
        assert!(observed.never_delivered && !observed.accepted);
        assert!(observed.run_id.is_none() && observed.submission_id.is_none());
        assert!(client.reads.lock().unwrap().is_empty());
        assert_eq!(client.sends.lock().unwrap().len(), 1);
    }
}

/// What Model Runner answers for a message that still waited in a backup which
/// was brought back: it may have run after the backup was made.
#[tokio::test(start_paused = true)]
async fn a_send_that_a_restored_runner_cannot_account_for_may_have_run() {
    const ANSWER: &str = r#"{"state":"finished","submission_id":"sub-run-sid-Q7M5YJjJvBpcNWJzdDppX4","delivered":{"as":"unknown"}}"#;
    for kind in [
        SendKind::TurnOne,
        SendKind::TurnTwo,
        SendKind::FactCheck,
        SendKind::Dream,
    ] {
        let client = Client::new(vec![serde_json::from_str(ANSWER).unwrap()], vec![]);
        let (reply, observed) = recorded(&client, kind).await;
        assert!(
            matches!(reply, Err(SummaryError::Uncertain(_))),
            "{kind:?}: {reply:?}"
        );
        assert!(observed.accepted && !observed.never_delivered, "{kind:?}");
        assert!(observed.run_id.is_none() && observed.queued_request.is_none());
        assert_eq!(client.sends.lock().unwrap().len(), 1, "{kind:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_existing_run_states_keep_their_request_and_reads() {
    // Pin the wire bytes so reply handling cannot change the identity of a
    // send. Only dream sends carry the restart policy.
    let expected_request = [
        concat!(
            r#"{"prompt":"prompt","send_id":"first","session_class":"summary","cache":{"ttl":"short","keep_warm":"off"},"#,
            r#""retention_policy":{"keep":"none","archive_after_days":0,"backup":false,"request_dumps":false},"#,
            r#""route_decision_id":"decision","generation":{"max_output_tokens":1000},"#,
            r#""model":{"model":"model","provider":"provider"},"stop_when":{"max_steps":1},"system":"system","tools":[]}"#
        ),
        concat!(
            r#"{"prompt":"prompt","send_id":"first","route_decision_id":"decision","generation":{"max_output_tokens":1000},"#,
            r#""model":{"model":"model","provider":"provider"},"stop_when":{"max_steps":1},"system":"system"}"#
        ),
        concat!(
            r#"{"prompt":"prompt","send_id":"first","session_class":"summary","#,
            r#""retention_policy":{"keep":"none","archive_after_days":0,"backup":false,"request_dumps":false},"#,
            r#""route_decision_id":"decision","generation":{"max_output_tokens":1000},"#,
            r#""model":{"model":"model","provider":"provider"},"stop_when":{"max_steps":1},"system":"system"}"#
        ),
        concat!(
            r#"{"prompt":"prompt","send_id":"first","session_class":"dream","#,
            r#""retention_policy":{"keep":"none","archive_after_days":0,"backup":false,"request_dumps":false},"#,
            r#""route_decision_id":"decision","generation":{"max_output_tokens":1000},"#,
            r#""model":{"model":"model","provider":"provider"},"on_restart":"resume","stop_when":{"max_steps":1},"system":"system"}"#
        ),
    ];
    for (kind, expected) in SEND_KINDS.into_iter().zip(expected_request) {
        for state in ["active", "pending", "finished"] {
            let client = Client::new(
                vec![SendReply::new(state).with_run_id("run")],
                vec![completed("already finished")],
            );
            let (reply, observed) = recorded(&client, kind).await;
            assert_eq!(reply.as_deref(), Ok("already finished"), "{kind:?} {state}");
            assert!(observed.accepted && observed.finished && !observed.never_delivered);
            assert_eq!(observed.run_id.as_deref(), Some("run"));
            assert_eq!(*client.reads.lock().unwrap(), ["run"]);
            assert_eq!(one_send(&client), expected, "{kind:?} {state}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_run_reason_reaches_the_summarizer_error() {
    for (answer, expected) in [
        (
            r#"{"run_id":"run","state":"interrupted","reason":"runner_shutdown"}"#,
            "runner_shutdown",
        ),
        (
            r#"{"run_id":"run","state":"interrupted"}"#,
            "no reason given",
        ),
    ] {
        let result = serde_json::from_str(answer).unwrap();
        let client = Client::new(vec![active()], vec![result]);
        let (result, log) = crate::test_log::logged_async(direct(&client, SendKind::TurnOne)).await;
        let Err(error) = result else {
            panic!("interrupted run unexpectedly replied")
        };
        assert!(
            matches!(error, SummaryError::Failed(ref message) if *message == format!("the run ended interrupted: {expected}")),
            "{error}"
        );
        assert!(
            log.lines()
                .any(|line| line.contains("a child run ended without completing")
                    && line.contains(expected)),
            "{log}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn run_reason_does_not_change_summarizer_retry() {
    for reason in [
        None,
        Some("timeout"),
        Some("rate_limit_429"),
        Some("runner_shutdown"),
    ] {
        let mut result = RunResult::new("run", states::ERROR);
        result.reason = reason.map(str::to_owned);
        let client = Client::new(
            vec![active()],
            vec![
                result,
                handover("nothing_written"),
                handover("nothing_written"),
                handover("nothing_written"),
            ],
        );
        let Err(error) = run(&client, None, &account_wait_send_tests::job()).await else {
            panic!("the first route should fail without a same-route retry");
        };
        assert_eq!(
            *client.reports.lock().unwrap(),
            [Outcome::Failed, Outcome::Cancelled]
        );
        let sends = client.sends.lock().unwrap();
        assert_ne!(sends[0].1.route_decision_id, sends[1].1.route_decision_id);
        assert!(
            error.to_string().contains(&format!(
                "the run ended error: {}",
                reason.unwrap_or("no reason given")
            )),
            "{error}"
        );
    }
}

#[test]
fn never_ran_published_vector_bytes_match_the_pinned_hash() {
    use sha2::{Digest, Sha256};
    let bytes = include_bytes!("../../../mc-module/testdata/llm-runner-0.8.54/send.json");
    let hash = format!("{:x}", Sha256::digest(bytes));
    assert_eq!(
        hash,
        "6aaf7d7ff28f0f12589a47e630c281537f1afceb5a0681aa6e9b0bb235240cc9"
    );
    assert_eq!(
        include_str!("../../../mc-module/testdata/llm-runner-0.8.54/SHA256SUMS"),
        format!("{hash}  send.json\n")
    );
}

#[tokio::test(start_paused = true)]
async fn never_ran_not_delivered_reasons_resend_once_with_a_new_id() {
    for reply in not_delivered() {
        for send in [SendKind::TurnOne, SendKind::TurnTwo, SendKind::FactCheck] {
            let client = Client::new(vec![reply.clone(), active()], vec![]);
            let before = tokio::time::Instant::now();
            direct(&client, send).await.unwrap();
            assert!(before.elapsed() >= Duration::from_secs(2));
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), 2);
            assert_ne!(sends[0].1.send_id, sends[1].1.send_id);
            assert_eq!(sends[0].0.session, sends[1].0.session);
            let mut expected = sends[0].1.clone();
            expected.send_id = sends[1].1.send_id.clone();
            expected.session_class = None;
            expected.cache = None;
            expected.retention_policy = None;
            expected.plan = None;
            expected.runner_params.remove("tools");
            assert!(sends[1].1.session_class.is_none());
            assert!(sends[1].1.cache.is_none());
            assert!(sends[1].1.retention_policy.is_none());
            assert!(sends[1].1.plan.is_none());
            assert!(!sends[1].1.runner_params.contains_key("tools"));
            assert_eq!(
                serde_json::to_value(&sends[1].1).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
            assert_eq!(
                *client.reads.lock().unwrap(),
                ["run"],
                "never follow the retired run"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn never_ran_planned_retained_child_resends_without_creation_fields() {
    let client = Client::new(vec![not_delivered().remove(0), active()], vec![]);
    let model = ModelRef::new("provider", "model");
    let plan = PlanRun {
        plan: json!({"items": [{"kind": "system", "text": "reader system"}]})
            .as_object()
            .unwrap()
            .clone(),
        max_steps: 4,
    };
    let how = Model {
        model: &model,
        decision_id: "decision",
        output_tokens: 1_000,
        system: "system",
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
        continuation: false,
        creates_child: true,
        attribution: None,
        keep_child: true,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        send: SendKind::Dream,
        plan: Some(&plan),
    };
    send_and_wait(&client, &child(), "first", "prompt", &how, &mut None)
        .await
        .unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].1.plan, Some(plan.plan));
    assert_eq!(
        serde_json::to_value(sends[0].1.retention_policy.as_ref().unwrap()).unwrap(),
        json!({"keep": {"days": 7}, "archive_after_days": 0, "backup": false, "request_dumps": false})
    );
    assert_eq!(sends[0].1.session_class.as_deref(), Some("dream"));
    assert_eq!(sends[1].1.plan, None);
    assert_eq!(sends[1].1.retention_policy, None);
    assert_eq!(sends[1].1.session_class, None);
    assert_eq!(sends[1].1.cache, None);
    assert!(!sends[1].1.runner_params.contains_key("tools"));
    assert!(!sends[1].1.runner_params.contains_key("system"));
    assert_eq!(sends[1].1.runner_params["stop_when"]["max_steps"], 4);
    assert_eq!(sends[1].0.session, sends[0].0.session);
    assert_eq!(sends[1].1.prompt, sends[0].1.prompt);
    assert_ne!(sends[1].1.send_id, sends[0].1.send_id);
}

#[tokio::test(start_paused = true)]
async fn never_ran_not_delivered_exhaustion_is_cancelled_not_failed() {
    for reply in not_delivered() {
        let client = Client::new(vec![reply], vec![]);
        let error = run(&client, None, &account_wait_send_tests::job())
            .await
            .err()
            .unwrap();
        let SummaryError::NeverRan(wait) = error else {
            panic!("not a never-run wait: {error:?}")
        };
        assert_eq!(wait.code, send_states::NOT_DELIVERED);
        assert!((6_000..=8_000).contains(&(wait.until_ms - wait.at_ms)));
        assert_eq!(client.sends.lock().unwrap().len(), 2);
        assert!(client.reads.lock().unwrap().is_empty());
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
    }
}

#[tokio::test(start_paused = true)]
async fn never_ran_handover_causes_are_typed_waits_and_logged_once() {
    for cause in [
        "host_unreachable",
        "nothing_written",
        "no_stdin",
        "host_exited",
        "future_cause",
    ] {
        for send in [SendKind::TurnOne, SendKind::TurnTwo, SendKind::FactCheck] {
            let client = Client::new(vec![active()], vec![handover(cause)]);
            let (result, log) = crate::test_log::logged_async(direct(&client, send)).await;
            let error = result.err().unwrap();
            let SummaryError::NeverRan(wait) = error else {
                panic!("not a never-run wait: {error:?}")
            };
            assert_eq!(wait.code, "handover_failed");
            assert_eq!(wait.send, send);
            assert!((6_000..=8_000).contains(&(wait.until_ms - wait.at_ms)));
            assert_eq!(log.lines().count(), 1, "{log}");
            assert!(
                log.contains("INFO") && log.contains(&format!("cause={cause}")),
                "{log}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn never_ran_handover_retries_use_transient_backoff_and_fresh_children() {
    let client = Client::new(vec![active()], vec![handover("nothing_written")]);
    let start = tokio::time::Instant::now();
    let result = run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap();
    assert!(result.is_some());
    assert!((Duration::from_secs(2)..=Duration::from_secs(3)).contains(&start.elapsed()));
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_ne!(sends[0].0.session, sends[1].0.session);
    assert_ne!(sends[0].1.send_id, sends[1].1.send_id);
    assert_eq!(sends[0].1.route_decision_id, sends[1].1.route_decision_id);
    assert_eq!(*client.reports.lock().unwrap(), [Outcome::Completed]);
}

#[tokio::test(start_paused = true)]
async fn audit_fallback_never_ran_cannot_erase_a_paid_failure() {
    let bad = RunResult::new("run", states::ERROR).with_error(RunError::new(
        "provider",
        "first model failed",
        "provider_error",
    ));
    let mut results = vec![bad];
    results.extend(vec![handover("nothing_written"); 3]);
    let client = Client::new(vec![active()], results);
    let log = crate::test_log::capture();
    let error = run(&client, None, &account_wait_send_tests::job())
        .await
        .err()
        .unwrap();
    let log = log.text();
    let left: Vec<_> = log
        .lines()
        .filter(|line| line.contains("gave no summary"))
        .collect();
    assert_eq!(left.len(), 1, "{log}");
    assert!(left[0].contains("first model failed"), "{}", left[0]);
    assert_eq!(
        *client.reports.lock().unwrap(),
        [Outcome::Failed, Outcome::Cancelled]
    );
    assert!(
        matches!(&error, SummaryError::Failed(reason) if reason.contains("first model failed")),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_hold_of_all_models_keeps_the_paid_failure_of_a_summary_and_waits() {
    for refusal in [
        super::catalog_withdrawn_tests::refusal(0),
        ClientError::refused(cortexkit_role_budget::SPEND_CHECK_UNAVAILABLE, "away"),
    ] {
        let code = refusal.code.clone().unwrap();
        let mut bad = RunResult::new("run", states::ERROR).with_error(RunError::new(
            "provider",
            "first model failed",
            "provider_error",
        ));
        let mut usage = cortexkit_role_llm_runner::run::RunUsage::new();
        usage.steps = 1;
        usage.input_tokens = Some(640);
        bad.usage = Some(usage);
        let mut client = Client::new(vec![active()], vec![bad]);
        client.refuse_second = Some(refusal);
        let error = run(&client, None, &account_wait_send_tests::job())
            .await
            .unwrap_err();
        let SummaryError::PaidThenWait { error, wait } = error else {
            panic!("expected a paid failure and a wait, got {error:?}");
        };
        assert!(error.contains("first model failed"));
        assert_eq!(wait.code, code);
        assert_eq!(wait.until_ms - wait.at_ms, 60_000);
        assert_eq!(
            *client.reports.lock().unwrap(),
            [Outcome::Failed, Outcome::Cancelled]
        );
        let reports = client.report_bodies.lock().unwrap();
        assert_eq!(reports[0]["usage"]["input_tokens"], 640);
        assert!(reports[1]["usage"].is_null());
        let sent = client.sends.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0].1.route_decision_id, sent[1].1.route_decision_id);
        assert_eq!(client.selections.lock().unwrap().len(), 2);
    }
}

/// The words are in the child's chat, but no model saw them.
#[tokio::test(start_paused = true)]
async fn a_summary_whose_limits_nobody_could_check_asks_no_second_model() {
    let ended = RunResult::new("run", states::ERROR).with_error(RunError::new(
        "transient",
        "spending limits can't be checked at the moment",
        cortexkit_role_budget::SPEND_CHECK_UNAVAILABLE,
    ));
    let client = Client::new(vec![active()], vec![ended]);
    let error = run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap_err();
    let SummaryError::AccountWait(wait) = &error else {
        panic!("expected a wait, got {error:?}");
    };
    assert_eq!(wait.until_ms - wait.at_ms, 60_000);
    assert_eq!(client.selections.lock().unwrap().len(), 1);
    assert_eq!(client.sends.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn never_ran_handover_exhaustion_is_cancelled_without_fallback() {
    let client = Client::new(vec![active()], vec![handover("no_stdin"); 3]);
    let start = tokio::time::Instant::now();
    let error = run(&client, None, &account_wait_send_tests::job())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, SummaryError::NeverRan(_)), "{error:?}");
    assert!((Duration::from_secs(8)..=Duration::from_secs(11)).contains(&start.elapsed()));
    assert_eq!(client.sends.lock().unwrap().len(), 3);
    assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
}

#[tokio::test(start_paused = true)]
async fn lost_turn_one_ack_reattaches_to_the_same_child_and_send() {
    let client = Client {
        lose_ack_at: Some(1),
        ..Client::new(vec![active()], vec![])
    };
    assert!(run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap()
        .is_some());
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].0, sends[1].0);
    assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
    assert_eq!(*client.reports.lock().unwrap(), [Outcome::Completed]);
}

#[tokio::test(start_paused = true)]
async fn host_refusal_does_not_fall_back_to_another_model() {
    for (replies, results) in [
        (
            vec![
                SendReply::new(send_states::NOT_DELIVERED).with_reason(REASON_HOST_REFUSED),
                active(),
            ],
            vec![],
        ),
        (
            vec![active()],
            vec![
                RunResult::new("run", states::ERROR).with_error(RunError::new(
                    "host_refused",
                    "the host refused the prompt",
                    "provider_error",
                )),
            ],
        ),
    ] {
        let client = Client::new(replies, results);
        assert!(matches!(
            run(&client, None, &account_wait_send_tests::job()).await,
            Err(SummaryError::Failed(_))
        ));
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_same_route_retry_wait_does_not_erase_a_paid_attempt() {
    let mut usage = cortexkit_role_llm_runner::run::RunUsage::new();
    usage.input_tokens = Some(10_000);
    let mut failed = RunResult::new("run", states::ERROR).with_error(RunError::new(
        "transient",
        "503 overloaded",
        "provider_error",
    ));
    failed.usage = Some(usage);
    let wait = account_wait_send_tests::refused_run(
        "5_queued_account_limit_exhausted.new.run_status.json",
    );
    let reset = now_ms() + 600_000;
    let mut client = Client::new(vec![active()], vec![failed, wait]);
    // Routing has no alternate. If it had one, that model could finish the
    // summary; this test covers the wait after the paid retry failed.
    client.base = client.base.with_route_refusal_after(
        1,
        routing::RouteError {
            code: "no_route".into(),
            message: "all routes are on cooldown".into(),
            detail: Some(serde_json::json!({"reason": "quota_or_cooldown", "reset_at_ms": reset})),
        },
    );
    let error = run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap_err();
    assert_eq!(client.sends.lock().unwrap().len(), 2);
    assert!(error.to_string().contains("503 overloaded"), "{error:?}");
    assert_eq!(*client.reports.lock().unwrap(), [Outcome::Failed]);
    assert!(matches!(&error, SummaryError::PaidThenWait { wait, .. } if wait.until_ms == reset));
    let selects = client.base.requests.lock().unwrap();
    assert_eq!(selects.len(), 2);
    assert_eq!(selects[0], selects[1]);
    let reports = client.report_bodies.lock().unwrap();
    assert_eq!(reports[0]["decision_id"], "decision-1");
    assert_eq!(reports[0]["usage"]["input_tokens"], 10_000);
}

#[tokio::test(start_paused = true)]
async fn never_ran_host_refused_is_a_counted_failure_and_never_resent() {
    // The send itself: refused by the host, retired by the runner.
    for send in [SendKind::TurnOne, SendKind::TurnTwo, SendKind::FactCheck] {
        let reply = SendReply::new(send_states::NOT_DELIVERED)
            .with_reason(REASON_HOST_REFUSED)
            .with_run_id("refused-run");
        let client = Client::new(vec![reply, active()], vec![]);
        let result = direct(&client, send).await;
        assert!(matches!(result, Err(SummaryError::Failed(_))));
        assert_eq!(client.sends.lock().unwrap().len(), 1, "never resent");
        assert!(client.reads.lock().unwrap().is_empty(), "never followed");
    }
    // The run a queued send started, ended by the same refusal.
    for (cause, code) in [
        ("host_configuration_invalid", "provider_error"),
        ("host_policy_refused", "host_policy_refused"),
    ] {
        let client = Client::new(
            vec![active()],
            vec![RunResult::new("run", states::ERROR).with_error(
                RunError::new("host_refused", "the host refused the prompt", code)
                    .with_cause(cause),
            )],
        );
        let result = direct(&client, SendKind::TurnOne).await;
        assert!(matches!(result, Err(SummaryError::Failed(_))));
        assert_eq!(client.sends.lock().unwrap().len(), 1, "never resent");
    }
}

#[tokio::test(start_paused = true)]
async fn never_ran_unknown_outcomes_and_other_error_classes_are_not_resent() {
    for class in ["host_relaunch_failed", "future_error"] {
        let client = Client::new(
            vec![active()],
            vec![RunResult::new("run", states::ERROR).with_error(
                RunError::new(class, "prompt hand-over failed", "provider_error")
                    .with_cause("host_unreachable"),
            )],
        );
        let (result, log) = crate::test_log::logged_async(direct(&client, SendKind::TurnOne)).await;
        assert!(matches!(result, Err(SummaryError::Failed(_))));
        assert!(log.is_empty(), "{log}");
        assert_eq!(client.sends.lock().unwrap().len(), 1);
    }
    let client = Client::new(vec![SendReply::new("future_state")], vec![]);
    assert!(matches!(
        direct(&client, SendKind::TurnOne).await,
        Err(SummaryError::Failed(_))
    ));
    assert_eq!(client.sends.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn never_ran_queued_send_and_its_pending_run_are_waited_not_resent() {
    let replies = vectors()["replies"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["reply"]["state"] == send_states::PENDING)
        .map(|case| serde_json::from_value::<SendReply>(case["reply"].clone()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 2);
    // An interrupt or cancellation ends only the earlier turn. The
    // queued receipt remains pending, first without and then with its id.
    let client = Client::new(
        vec![replies[0].clone(), replies[0].clone(), replies[1].clone()],
        vec![RunResult::new("run-8", send_states::PENDING); 2],
    );
    direct(&client, SendKind::TurnTwo).await.unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 3);
    for (_, request) in sends.iter().skip(1) {
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::to_value(&sends[0].1).unwrap()
        );
    }
    assert_eq!(*client.reads.lock().unwrap(), ["run-8", "run-8", "run-8"]);
}

#[tokio::test(start_paused = true)]
async fn never_ran_queued_pending_keeps_the_overall_deadline() {
    let client = Client::new(
        vec![SendReply::new(send_states::PENDING).with_submission_id("queued")],
        vec![],
    );
    let start = tokio::time::Instant::now();
    let error = direct(&client, SendKind::TurnTwo).await.err().unwrap();
    assert_eq!(
        error,
        SummaryError::Uncertain("the run did not finish in time".into())
    );
    assert_eq!(start.elapsed(), Duration::from_secs(60));
    assert!(client.reads.lock().unwrap().is_empty());
    assert!(client
        .sends
        .lock()
        .unwrap()
        .iter()
        .all(|(_, send)| send.send_id == "first"));
}

#[tokio::test(start_paused = true)]
async fn never_ran_queued_send_can_finish_between_receipt_polls() {
    let file = vectors();
    let pending = file["replies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| {
            case["reply"]["state"] == send_states::PENDING && case["reply"].get("run_id").is_none()
        })
        .unwrap();
    let finished = file["replies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["reply"]["state"] == send_states::FINISHED)
        .unwrap();
    let client = Client::new(
        vec![
            serde_json::from_value(pending["reply"].clone()).unwrap(),
            serde_json::from_value(finished["reply"].clone()).unwrap(),
        ],
        vec![],
    );
    direct(&client, SendKind::TurnTwo).await.unwrap();
    assert_eq!(*client.reads.lock().unwrap(), ["run-7"]);
    assert_eq!(client.sends.lock().unwrap().len(), 2);
}

/// Thalamus's samples for a prompt it proved it never handed to
/// a host (`send-not-delivered-v1`), kept byte for byte with their sums.
mod thalamus_not_delivered {
    use super::*;
    use cortexkit_role_llm_runner::run::RunStatus;

    const SAMPLES: [(&str, &[u8]); 7] = [
        (
            "01-send-reply-pending.json",
            include_bytes!("../../../mc-module/testdata/send-not-delivered-v1/01-send-reply-pending.json"),
        ),
        (
            "02-send-status-not-delivered-handover-failed.json",
            include_bytes!(
                "../../../mc-module/testdata/send-not-delivered-v1/02-send-status-not-delivered-handover-failed.json"
            ),
        ),
        (
            "03-send-resend-same-id-not-delivered.json",
            include_bytes!(
                "../../../mc-module/testdata/send-not-delivered-v1/03-send-resend-same-id-not-delivered.json"
            ),
        ),
        (
            "04-run-status-handover-failed.json",
            include_bytes!("../../../mc-module/testdata/send-not-delivered-v1/04-run-status-handover-failed.json"),
        ),
        (
            "05-run-result-handover-failed.json",
            include_bytes!("../../../mc-module/testdata/send-not-delivered-v1/05-run-result-handover-failed.json"),
        ),
        (
            "06-run-ended-event-handover-failed.json",
            include_bytes!(
                "../../../mc-module/testdata/send-not-delivered-v1/06-run-ended-event-handover-failed.json"
            ),
        ),
        (
            "07-send-status-not-delivered-withdrawn.json",
            include_bytes!(
                "../../../mc-module/testdata/send-not-delivered-v1/07-send-status-not-delivered-withdrawn.json"
            ),
        ),
    ];

    fn sample<T: serde::de::DeserializeOwned>(index: usize) -> T {
        serde_json::from_slice(SAMPLES[index].1).unwrap()
    }

    #[test]
    fn the_samples_match_their_sums() {
        use sha2::{Digest, Sha256};
        let sums = include_str!("../../../mc-module/testdata/send-not-delivered-v1/SHA256SUMS");
        for (name, bytes) in SAMPLES {
            let line = format!("{:x}  {name}", Sha256::digest(bytes));
            assert!(sums.lines().any(|sum| sum == line), "{name}");
        }
    }

    /// An inline `pending` without a run id is replayed under the same id;
    /// a `not_delivered` hand-over failure is sent once more under a new id;
    /// a second one ends the summary as a send that never ran.
    #[tokio::test(start_paused = true)]
    async fn pending_then_not_delivered_twice_never_ran() {
        let client = Client::new(vec![sample(0), sample(1), sample(2)], vec![]);
        let error = direct(&client, SendKind::TurnOne).await.err().unwrap();
        let SummaryError::NeverRan(wait) = error else {
            panic!("not a never-run wait: {error:?}")
        };
        assert_eq!(wait.code, send_states::NOT_DELIVERED);
        let sends = client.sends.lock().unwrap();
        let ids: Vec<&str> = sends
            .iter()
            .map(|(_, request)| request.send_id.as_str())
            .collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(
            ids[0], ids[1],
            "the pending send is replayed under its own id"
        );
        assert_ne!(
            ids[1], ids[2],
            "a not_delivered send is resent under a new id"
        );
        assert!(client.reads.lock().unwrap().is_empty());
    }

    /// The `withdrawn` reason proves non-delivery like any other.
    #[tokio::test(start_paused = true)]
    async fn withdrawn_is_resent_once() {
        let client = Client::new(vec![sample(6), active()], vec![]);
        direct(&client, SendKind::TurnTwo).await.unwrap();
        assert_eq!(client.sends.lock().unwrap().len(), 2);
    }

    /// A run that ends `handover_failed` never ran; its status reads the same.
    #[tokio::test(start_paused = true)]
    async fn a_run_ended_handover_failed_never_ran() {
        let status: RunStatus = sample(3);
        let class = status.error.as_ref().map(|error| error.class.as_str());
        assert_eq!(class, Some("handover_failed"));
        let result: RunResult = sample(4);
        let started = SendReply::new(states::ACTIVE).with_run_id(result.run_id.clone());
        let client = Client::new(vec![started], vec![result]);
        let error = direct(&client, SendKind::FactCheck).await.err().unwrap();
        let SummaryError::NeverRan(wait) = error else {
            panic!("not a never-run wait: {error:?}")
        };
        assert_eq!(wait.code, "handover_failed");
    }
}

/// Thalamus's samples from the change that answers a
/// run-starting send as soon as it is stored: `pending` with the run's id,
/// before the prompt reaches the host (`send-answers-early-v1`,
/// `send-unknown-v2`, `send-not-delivered-v2`), kept byte for byte with their
/// sums. Such a `pending` is neither delivery nor a run already under way: the
/// summary follows the named run to its end, and a hand-over that fails still
/// ends it as a send that never ran.
mod thalamus_send_answers_early {
    use super::*;
    use cortexkit_role_llm_runner::run::RunStatus;

    macro_rules! samples {
        ($dir:literal: $($name:literal),+ $(,)?) => {
            [$(($name, include_bytes!(concat!("../../../mc-module/testdata/", $dir, "/", $name)) as &[u8])),+]
        };
    }

    const EARLY: [(&str, &[u8]); 3] = samples!("send-answers-early-v1":
        "01-opencode2-send-reply.json",
        "02-pi-send-reply.json",
        "03-claude-code-send-reply.json",
    );
    const UNKNOWN: [(&str, &[u8]); 8] = samples!("send-unknown-v2":
        "01-head-send-reply.json",
        "02-head-send-status-unknown.json",
        "03-head-send-resend-same-id.json",
        "04-steer-send-reply.json",
        "05-steer-send-status-unknown.json",
        "06-steer-send-resend-same-id.json",
        "07-head-send-status-pending.json",
        "08-head-send-status-delivered.json",
    );
    const NOT_DELIVERED: [(&str, &[u8]); 7] = samples!("send-not-delivered-v2":
        "01-send-reply-pending.json",
        "02-send-status-not-delivered-handover-failed.json",
        "03-send-resend-same-id-not-delivered.json",
        "04-run-status-handover-failed.json",
        "05-run-result-handover-failed.json",
        "06-run-ended-event-handover-failed.json",
        "07-send-status-not-delivered-withdrawn.json",
    );

    fn reply(sample: (&str, &[u8])) -> SendReply {
        serde_json::from_slice(sample.1).unwrap_or_else(|error| panic!("{}: {error}", sample.0))
    }

    #[test]
    fn the_samples_match_their_sums() {
        use sha2::{Digest, Sha256};
        type Set<'a> = (&'a [(&'a str, &'a [u8])], &'a str);
        let sets: [Set; 3] = [
            (
                &EARLY,
                include_str!("../../../mc-module/testdata/send-answers-early-v1/SHA256SUMS"),
            ),
            (
                &UNKNOWN,
                include_str!("../../../mc-module/testdata/send-unknown-v2/SHA256SUMS"),
            ),
            (
                &NOT_DELIVERED,
                include_str!("../../../mc-module/testdata/send-not-delivered-v2/SHA256SUMS"),
            ),
        ];
        for (samples, sums) in sets {
            for (name, bytes) in samples {
                let line = format!("{:x}  {name}", Sha256::digest(bytes));
                assert!(sums.lines().any(|sum| sum == line), "{name}");
            }
        }
    }

    /// A first reply of `pending` that names its run, from every host, is
    /// followed as that run: one send, never replayed or resent, and the
    /// summary reads the named run's result.
    #[tokio::test(start_paused = true)]
    async fn a_pending_reply_with_a_run_id_is_followed_as_that_run() {
        for sample in [EARLY[0], EARLY[1], EARLY[2], UNKNOWN[0], NOT_DELIVERED[0]] {
            let early = reply(sample);
            assert_eq!(early.state, send_states::PENDING, "{}", sample.0);
            let run_id = early.run_id.clone().unwrap();
            let client = Client::new(vec![early], vec![]);
            direct(&client, SendKind::TurnOne)
                .await
                .unwrap_or_else(|error| panic!("{}: {error:?}", sample.0));
            assert_eq!(client.sends.lock().unwrap().len(), 1, "{}", sample.0);
            assert_eq!(*client.reads.lock().unwrap(), [run_id], "{}", sample.0);
        }
    }

    /// The run a `pending` reply named ends `handover_failed` when its prompt
    /// never reached the host: the summary never ran, and is not a failure.
    #[tokio::test(start_paused = true)]
    async fn a_named_run_whose_handover_failed_never_ran() {
        let status: RunStatus = serde_json::from_slice(NOT_DELIVERED[3].1).unwrap();
        assert_eq!(status.error.unwrap().class, "handover_failed");
        let result: RunResult = serde_json::from_slice(NOT_DELIVERED[4].1).unwrap();
        let client = Client::new(vec![reply(NOT_DELIVERED[0])], vec![result]);
        let error = direct(&client, SendKind::TurnOne).await.err().unwrap();
        let SummaryError::NeverRan(wait) = error else {
            panic!("not a never-run wait: {error:?}")
        };
        assert_eq!(wait.code, "handover_failed");
        assert_eq!(client.sends.lock().unwrap().len(), 1);
    }

    /// A `not_delivered` answer that names the run it recorded proves the
    /// prompt never ran: the send goes once more under a new id, and the
    /// retired run is never followed.
    #[tokio::test(start_paused = true)]
    async fn a_not_delivered_answer_naming_its_run_is_resent_once() {
        for sample in [NOT_DELIVERED[1], NOT_DELIVERED[2], NOT_DELIVERED[6]] {
            let client = Client::new(vec![reply(sample), active()], vec![]);
            direct(&client, SendKind::TurnOne)
                .await
                .unwrap_or_else(|error| panic!("{}: {error:?}", sample.0));
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), 2, "{}", sample.0);
            assert_ne!(sends[0].1.send_id, sends[1].1.send_id, "{}", sample.0);
            assert_eq!(*client.reads.lock().unwrap(), ["run"], "{}", sample.0);
        }
    }

    /// An answer whose delivery is unknown, or a replayed id's stored receipt,
    /// is followed as the run it names. A `pending` without a run id is
    /// replayed under the same id until the runner names one.
    #[tokio::test(start_paused = true)]
    async fn unknown_delivery_follows_the_named_run() {
        for sample in &UNKNOWN[1..6] {
            let named = reply(*sample);
            let run_id = named.run_id.clone().unwrap();
            let client = Client::new(vec![named], vec![]);
            direct(&client, SendKind::TurnOne)
                .await
                .unwrap_or_else(|error| panic!("{}: {error:?}", sample.0));
            assert_eq!(*client.reads.lock().unwrap(), [run_id], "{}", sample.0);
        }
        let client = Client::new(vec![reply(UNKNOWN[6]), reply(UNKNOWN[7])], vec![]);
        direct(&client, SendKind::TurnOne).await.unwrap();
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
        assert_eq!(
            *client.reads.lock().unwrap(),
            ["run_b373e590c9cb0c2c2645ebee"]
        );
    }
}

/// A runner holds an accepted send while the credential vault is unreachable
/// and gives up after five minutes. No model was asked, so the summary waits
/// and tries again without counting a failure.
mod vault_wait {
    use super::*;
    use cortexkit_role_llm_runner::send_status::SendStatusReply;

    fn sample<T: serde::de::DeserializeOwned>(name: &str) -> T {
        let path = format!(
            "{}/testdata/runner-vault-wait-v1/{name}.json",
            env!("MC_MODULE_MANIFEST_DIR")
        );
        serde_json::from_slice(&std::fs::read(&path).expect(&path)).expect(&path)
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_without_a_credential_never_ran() {
        let pending: SendReply = sample("01-send-pending");
        let result: RunResult = sample("05-run-result");
        assert_eq!(pending.run_id.as_deref(), Some(result.run_id.as_str()));
        let client = Client::new(vec![pending], vec![result]);
        let error = direct(&client, SendKind::TurnOne).await.err().unwrap();
        let SummaryError::NeverRan(wait) = error else {
            panic!("not a never-run wait: {error:?}")
        };
        assert_eq!(wait.code, "credential_vault_unavailable");
        assert_eq!(client.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_undelivered_send_goes_once_more_under_a_new_id() {
        let client = Client::new(vec![sample("02-send-not-delivered"), active()], vec![]);
        direct(&client, SendKind::TurnOne).await.unwrap();
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 2);
        assert_ne!(sends[0].1.send_id, sends[1].1.send_id);
    }

    #[test]
    fn status_replies_name_the_run_only_while_the_send_waits() {
        let pending: SendStatusReply = sample("03-send-status-pending");
        assert_eq!(named_send_run(&pending), Some("run-vault-1"));
        let ended: SendStatusReply = sample("04-send-status-not-delivered");
        assert_eq!(ended.state, send_states::NOT_DELIVERED);
        assert_eq!(named_send_run(&ended), None);
    }
}

/// Every answer that Model Runner recorded after a restore, after its undo and
/// after a second restore of the same backup
/// (`testdata/broca-restore-outcomes-v2`), taken as the answer to a request of
/// ours: none of them leads to the same work being sent a second time, and none
/// counts as proof that nothing ran.
#[tokio::test(start_paused = true)]
async fn no_answer_recorded_after_a_restore_or_its_undo_sends_the_work_again() {
    type Steps = serde_json::Map<String, serde_json::Value>;
    let recorded_steps = [
        include_str!("../../testdata/broca-restore-outcomes-v2/once/outcomes.json"),
        include_str!("../../testdata/broca-restore-outcomes-v2/again/outcomes.json"),
    ]
    .map(|text| serde_json::from_str::<Steps>(text).unwrap());
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    for row in recorded_steps
        .iter()
        .flat_map(Steps::values)
        .flat_map(|chats| chats.as_object().unwrap().values())
        .flat_map(|rows| rows.as_array().unwrap())
        .filter(|row| row["caller"] == "owner")
    {
        let body: serde_json::Value = serde_json::from_str(row["body"].as_str().unwrap()).unwrap();
        let refused = row["frame"] == "error";
        let refusal = || {
            let text = |member: &str| body[member].as_str().unwrap().to_owned();
            let mut error = ClientError::refused(text("code"), text("message"));
            error.detail = body.get("detail").cloned();
            error
        };
        let client = || match (row["method"].as_str().unwrap(), refused) {
            ("session.send", true) => {
                let mut client = Client::new(vec![active()], vec![]);
                client.refuse_first = Some(refusal());
                Some(client)
            }
            ("run.result", true) => {
                let mut client = Client::new(vec![active()], vec![]);
                client.first_result_refusal = Some(refusal());
                Some(client)
            }
            ("session.send" | "session.send_status" | "send.status", false) => {
                let reply: SendReply = serde_json::from_value(body["result"].clone()).unwrap();
                let run = reply.run_id.clone().unwrap_or_default();
                Some(Client::new(
                    vec![reply],
                    vec![RunResult::new(run, states::COMPLETED)],
                ))
            }
            ("run.result", false) => {
                let result = serde_json::from_value(body["result"].clone()).unwrap();
                Some(Client::new(vec![active()], vec![result]))
            }
            _ => None,
        };
        // The runner says so itself when a chat is being moved: nothing was taken.
        let moving = body["code"]
            .as_str()
            .is_some_and(|code| code.starts_with("session_"));
        for kind in SEND_KINDS {
            let Some(client) = client() else { break };
            let (reply, observed) = recorded(&client, kind).await;
            assert_eq!(client.sends.lock().unwrap().len(), 1, "{kind:?} {row}");
            assert!(reply.is_err(), "{kind:?} {row}: {reply:?}");
            assert!(moving || !observed.never_delivered, "{kind:?} {row}");
        }
        if client().is_some() {
            let word = |member: &str| body.pointer(member).and_then(|word| word.as_str());
            let end = word("/code").or(word("/result/state")).unwrap();
            *seen
                .entry(format!("{} {end}", row["method"].as_str().unwrap()))
                .or_default() += 1;
        }
    }
    let count = |answer: &str| seen.get(answer).copied().unwrap_or_default();
    assert_eq!(count("session.send_status finished"), 74, "{seen:?}");
    assert_eq!(count("session.send outcome_unknown"), 84, "{seen:?}");
    assert_eq!(count("run.result interrupted"), 18, "{seen:?}");
    assert_eq!(count("run.result unknown_run"), 70, "{seen:?}");
}
