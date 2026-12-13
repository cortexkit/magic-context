use super::*;

fn how(model: &ModelRef, deadline: Instant) -> Model<'_> {
    Model {
        model,
        decision_id: "selection",
        output_tokens: 32,
        system: "system",
        deadline,
        continuation: false,
        creates_child: true,
        keep_child: false,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        plan: None,
        send: SendKind::Dream,
        attribution: None,
    }
}

fn completed() -> RunResult {
    serde_json::from_value(json!({
        "run_id": "r1", "state": "completed",
        "final_message": {"mid": "m1", "ordinal": 1, "text": "recovered answer"},
    }))
    .unwrap()
}

fn refusal_then_status(status: Option<Result<SendReply, ClientError>>) -> Runner {
    let mut runner = Runner::ended(completed());
    runner.queued = true;
    runner.send_status_answer = status;
    let refusal = crate::transport::send_refusal_from_wire_for_test(
        br#"{"code":"invalid_params","message":"unsupported parameter","detail":{"field":"cache"}}"#,
    );
    runner.send_answers.get_mut().unwrap().extend([
        Ok(SendReply::new(send_states::PENDING).with_submission_id("queued-1")),
        Err(refusal.clone()),
        Err(refusal),
    ]);
    runner
}

async fn wait_for_refused_retry(runner: &Runner) -> Result<Ended, SummaryError> {
    let start = Instant::now();
    let model = ModelRef::new("test", "model");
    let how = how(&model, start + Duration::from_secs(30));
    let (result, logs) = crate::test_log::logged_async(timeout_at(
        start + Duration::from_secs(2),
        send_and_wait_stepped(runner, &child(), "send", "prompt", &how, &mut None),
    ))
    .await;
    let result = result.expect("waited instead of handling the refusal");
    let sends = runner.sent_bodies.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1]);
    assert!(runner.withdrawn.lock().unwrap().is_empty());
    let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{logs}");
    assert!(
        warnings[0].contains("invalid_params") && warnings[0].contains("cache"),
        "{logs}"
    );
    result
}

#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_follows_a_run_named_by_send_status() {
    let runner = refusal_then_status(Some(Ok(
        SendReply::new(send_states::FINISHED).with_run_id("r1")
    )));
    let result = wait_for_refused_retry(&runner).await;
    let (reply, run_id) = result.unwrap().completed_with_id().unwrap();
    assert_eq!(reply.text, "recovered answer");
    assert_eq!(run_id, "r1");
    assert_eq!(*runner.queried_sends.lock().unwrap(), ["send"]);
    assert_eq!(*runner.polled_ids.lock().unwrap(), ["r1"]);
    assert!(runner.cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_ends_with_the_reason_without_send_status() {
    let runner = refusal_then_status(None);
    let result = wait_for_refused_retry(&runner).await;
    assert!(
        matches!(result, Err(SummaryError::Uncertain(reason)) if reason.contains("invalid_params") && reason.contains("cache"))
    );
    assert!(runner.queried_sends.lock().unwrap().is_empty());
    assert!(runner.polled_ids.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_does_not_restart_a_send_status_refusal() {
    let runner = refusal_then_status(Some(Ok(SendReply::new(send_states::NOT_DELIVERED)
        .with_reason(cortexkit_role_llm_runner::send::REASON_HOST_REFUSED)
        .with_run_id("r1"))));
    let result = wait_for_refused_retry(&runner).await;
    assert!(matches!(result, Err(SummaryError::Failed(reason)) if reason.contains("host_refused")));
    assert_eq!(*runner.queried_sends.lock().unwrap(), ["send"]);
    assert!(runner.polled_ids.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn queued_send_transient_refusal_still_retries_the_exact_send() {
    let mut runner = Runner::ended(completed());
    runner.send_status_answer = Some(Err(ClientError::new("status must not be used")));
    runner.send_answers.get_mut().unwrap().extend([
        Ok(SendReply::new(send_states::PENDING).with_submission_id("queued-1")),
        Err(ClientError::refused("busy", "try again")),
        Ok(SendReply::new(send_states::FINISHED).with_run_id("r1")),
    ]);
    let model = ModelRef::new("test", "model");
    let how = how(&model, Instant::now() + Duration::from_secs(30));
    let reply = send_and_wait_stepped(&runner, &child(), "send", "prompt", &how, &mut None)
        .await
        .unwrap()
        .completed()
        .unwrap();
    assert_eq!(reply.text, "recovered answer");
    let bodies = runner.sent_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(bodies.iter().all(|body| body == &bodies[0]));
    assert!(runner.queried_sends.lock().unwrap().is_empty());
}

fn withdrawal_race() -> Runner {
    let mut runner = Runner::ended(completed());
    runner.already_started = true;
    runner.send_answers.get_mut().unwrap().extend([
        Ok(SendReply::new(send_states::PENDING).with_submission_id("queued-1")),
        Ok(SendReply::new(send_states::FINISHED).with_run_id("r1")),
    ]);
    runner
}

#[tokio::test(start_paused = true)]
async fn queued_send_dreamer_cleanup_replays_once_when_status_is_not_declared() {
    let runner = withdrawal_race();
    let model = ModelRef::new("test", "model");
    let how = how(&model, Instant::now() + Duration::from_secs(5));
    let child = child();
    let mut observed = ObservedSend::for_keeper(None);
    let parked = timeout_at(
        Instant::now() + Duration::from_millis(100),
        send_and_wait_recorded(
            &runner,
            &child,
            "send",
            "prompt",
            &how,
            &mut None,
            &mut observed,
        ),
    )
    .await;
    assert!(parked.is_err());
    let ended = observed
        .withdraw_queued(&runner, &child, how.deadline, &mut None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.completed().unwrap().text, "recovered answer");
    assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
    assert_eq!(*runner.polled_ids.lock().unwrap(), ["r1"]);
    assert!(runner.cancel_calls.lock().unwrap().is_empty());
    assert!(observed.finished);
    let sends = runner.sent_bodies.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1]);
}

#[tokio::test(start_paused = true)]
async fn queued_send_withdrawal_follow_stops_at_the_cleanup_deadline() {
    let mut runner = withdrawal_race();
    runner.result_delay = Duration::from_secs(100);
    let model = ModelRef::new("test", "model");
    let how = how(&model, Instant::now() + Duration::from_millis(100));
    let (result, logs) = crate::test_log::logged_async(send_and_wait_stepped(
        &runner,
        &child(),
        "send",
        "prompt",
        &how,
        &mut None,
    ))
    .await;
    assert!(matches!(result, Err(SummaryError::Uncertain(reason)) if reason == TIMED_OUT));
    assert!(Instant::now() <= how.deadline + CLEANUP_GRACE);
    assert_eq!(*runner.polled_ids.lock().unwrap(), ["r1"]);
    assert!(
        logs.contains("queued send started before withdrawal"),
        "{logs}"
    );
}
