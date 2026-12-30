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
    wait_for_refused_retry_of(runner, SendKind::Dream, Duration::from_secs(2)).await
}

async fn wait_for_refused_retry_of(
    runner: &Runner,
    send: SendKind,
    within: Duration,
) -> Result<Ended, SummaryError> {
    let start = Instant::now();
    let model = ModelRef::new("test", "model");
    let mut how = how(&model, start + Duration::from_secs(30));
    how.send = send;
    let (result, logs) = crate::test_log::logged_async(timeout_at(
        start + within,
        send_and_wait_stepped(runner, &child(), "send", "prompt", &how, &mut None),
    ))
    .await;
    let result = result.expect("waited instead of handling the refusal");
    let sends = runner.sent_bodies.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0], sends[1]);
    let warnings: Vec<_> = logs.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{logs}");
    assert!(
        warnings[0].contains("invalid_params")
            && warnings[0].contains("cache")
            && warnings[0].contains(&child().session.session),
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
    assert!(runner.withdrawn.lock().unwrap().is_empty());
}

/// Without a status that settles the first send, its submission would stay
/// queued and could run beside the next attempt at the same work.
#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_withdraws_the_send_when_its_status_is_unsettled() {
    for status in [
        None,
        Some(Err(ClientError::new("status unavailable"))),
        Some(Ok(
            SendReply::new(send_states::PENDING).with_submission_id("queued-1")
        )),
    ] {
        let runner = refusal_then_status(status);
        let result = wait_for_refused_retry(&runner).await;
        // `Failed` is counted and backed off. `NeverRan` would ask again
        // within seconds, against a refusal that doesn't change.
        assert!(
            matches!(&result, Err(SummaryError::Failed(reason)) if reason.contains("invalid_params") && reason.contains("cache")),
            "{:?}",
            result.err()
        );
        assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
        assert!(runner.polled_ids.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_is_uncertain_when_the_withdrawal_is_not_confirmed() {
    let mut runner = refusal_then_status(None);
    runner.withdrawal_refused = true;
    let result = wait_for_refused_retry(&runner).await;
    assert!(
        matches!(&result, Err(SummaryError::Uncertain(reason)) if reason.contains("invalid_params") && reason.contains("not confirmed")),
        "{:?}",
        result.err()
    );
    assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
}

/// The send's status can name no run just before the runner starts it; the
/// withdrawal then finds it started, and its run is followed, not repeated.
#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_follows_a_run_that_started_before_the_withdrawal() {
    let mut runner = refusal_then_status(Some(Ok(
        SendReply::new(send_states::FINISHED).with_run_id("r1")
    )));
    runner.already_started = true;
    runner
        .status_answers
        .get_mut()
        .unwrap()
        .push_back(SendReply::new(send_states::PENDING).with_submission_id("queued-1"));
    let result = wait_for_refused_retry(&runner).await;
    assert_eq!(
        result.unwrap().completed().unwrap().text,
        "recovered answer"
    );
    assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
    assert_eq!(*runner.queried_sends.lock().unwrap(), ["send", "send"]);
    assert_eq!(*runner.polled_ids.lock().unwrap(), ["r1"]);
}

/// The withdrawal can find that the runner gave the send up because the
/// provider's list was withdrawn. That says when to ask again, so it stays a
/// wait and isn't counted as the refusal's failure.
#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_keeps_the_wait_for_a_withdrawn_catalog() {
    let vectors = catalog_withdrawn_tests::vectors();
    let vector = &vectors["runs"][4];
    let mut runner = refusal_then_status(Some(Ok(serde_json::from_value(
        vector["send_status"].clone(),
    )
    .unwrap())));
    *runner.results.get_mut().unwrap() =
        [serde_json::from_value(vector["result"].clone()).unwrap()].into();
    runner.already_started = true;
    runner
        .status_answers
        .get_mut()
        .unwrap()
        .push_back(SendReply::new(send_states::PENDING).with_submission_id("queued-1"));
    match wait_for_refused_retry(&runner).await {
        Err(SummaryError::NeverRan(wait)) => assert_eq!(wait.code, "catalog_withdrawn"),
        Err(error) => panic!("expected a wait, got {error:?}"),
        Ok(_) => panic!("the refused send unexpectedly finished"),
    }
}

/// The first send's answer was lost, so the runner may hold it. A permanent
/// refusal of its replay ends the wait at once, with one warning.
#[tokio::test(start_paused = true)]
async fn lost_send_answer_then_a_permanent_refusal_ends_without_another_replay() {
    for (status, follows) in [
        (
            Some(Ok(SendReply::new(send_states::FINISHED).with_run_id("r1"))),
            true,
        ),
        (None, false),
    ] {
        let mut runner = refusal_then_status(status);
        runner.send_answers.get_mut().unwrap()[0] = Err(ClientError::unanswered("lost answer"));
        let result = wait_for_refused_retry_of(
            &runner,
            SendKind::TurnOne,
            // The first replay waits up to three seconds, a second one at least six more.
            Duration::from_secs(4),
        )
        .await;
        if follows {
            assert_eq!(
                result.unwrap().completed().unwrap().text,
                "recovered answer"
            );
        } else {
            assert!(
                matches!(&result, Err(SummaryError::Uncertain(reason)) if reason.contains("invalid_params") && !reason.contains("withdrawal")),
                "{:?}",
                result.err()
            );
        }
        // The lost answer carried the only submission ID there was.
        assert!(runner.withdrawn.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn queued_send_permanent_refusal_does_not_restart_a_send_status_refusal() {
    let runner = refusal_then_status(Some(Ok(SendReply::new(send_states::NOT_DELIVERED)
        .with_reason(cortexkit_role_llm_runner::send::REASON_HOST_REFUSED)
        .with_run_id("r1"))));
    let result = wait_for_refused_retry(&runner).await;
    assert!(matches!(result, Err(SummaryError::Failed(reason)) if reason.contains("host_refused")));
    assert!(runner.withdrawn.lock().unwrap().is_empty());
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

#[tokio::test(start_paused = true)]
async fn a_refusal_with_a_newer_code_is_permanent_by_its_class() {
    for (class, sends) in [("permanent", 2), ("transient", 3)] {
        let mut runner = refusal_then_status(Some(Ok(SendReply::new(send_states::NOT_DELIVERED))));
        let refusal = crate::transport::send_refusal_from_wire_for_test(
            json!({"code": "a_newer_code", "message": "no", "detail": {"class": class}})
                .to_string()
                .as_bytes(),
        );
        *runner.send_answers.get_mut().unwrap() = [
            Ok(SendReply::new(send_states::PENDING).with_submission_id("queued-1")),
            Err(refusal),
            Ok(SendReply::new(send_states::FINISHED).with_run_id("r1")),
        ]
        .into();
        let model = ModelRef::new("test", "model");
        let how = how(&model, Instant::now() + Duration::from_secs(30));
        let result =
            send_and_wait_stepped(&runner, &child(), "send", "prompt", &how, &mut None).await;
        assert_eq!(runner.sent_bodies.lock().unwrap().len(), sends, "{class}");
        assert_eq!(
            matches!(&result, Err(SummaryError::Failed(reason)) if reason.contains("a_newer_code")),
            class == "permanent"
        );
    }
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
async fn withdrawing_a_queued_send_reports_the_lost_receipt_instead_of_a_timeout() {
    let mut runner = withdrawal_race();
    runner.send_status_answer = Some(Err(crate::replaced_outcome_tests::of_a_status()));
    let model = ModelRef::new("test", "model");
    let how = how(&model, Instant::now() + Duration::from_millis(100));
    let result = send_and_wait_recorded(
        &runner,
        &child(),
        "send",
        "prompt",
        &how,
        &mut None,
        &mut ObservedSend::default(),
    )
    .await;
    assert!(
        matches!(&result, Err(SummaryError::OutcomeUnknown(_))),
        "unexpected error: {:?}",
        result.err()
    );
    assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
    assert_eq!(*runner.queried_sends.lock().unwrap(), ["send"]);
    assert_eq!(*runner.sent_ids.lock().unwrap(), ["send"]);
    assert!(runner.polled_ids.lock().unwrap().is_empty());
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
async fn a_withdrawal_race_does_not_replay_a_send_after_its_authority_ends() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let runner = withdrawal_race();
    let model = ModelRef::new("test", "model");
    let how = how(&model, Instant::now() + Duration::from_secs(5));
    let child = child();
    let admitted = Arc::new(AtomicBool::new(true));
    let fence = SendFence::new(Arc::new({
        let admitted = admitted.clone();
        move || admitted.load(Ordering::SeqCst)
    }));
    let mut observed = ObservedSend::for_keeper(None);
    let parked = timeout_at(
        Instant::now() + Duration::from_millis(100),
        send_and_wait_guarded(
            &runner,
            &child,
            "send",
            "prompt",
            &how,
            &mut None,
            Some(&mut observed),
            Some(fence.clone()),
        ),
    )
    .await;
    assert!(parked.is_err());
    admitted.store(false, Ordering::SeqCst);
    let result = observed
        .withdraw_queued_guarded(&runner, &child, how.deadline, &mut None, Some(&fence), None)
        .await;

    assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
    assert_eq!(runner.sent_bodies.lock().unwrap().len(), 1);
    assert!(result.is_none());
}

#[tokio::test(start_paused = true)]
async fn withdrawal_does_not_replay_a_send_with_deleted_input() {
    use crate::attribution::{Attribution, Purpose};
    use mc_db::side_chats::{self, Fence, Scope};

    let dir = tempfile::tempdir().unwrap();
    let db =
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let scope = Scope::Project("pj-deleted");
    let deletion_fence = db
        .with_connection(|conn| Fence::capture(conn, &[scope]))
        .unwrap();
    let purpose = Purpose::dream("task", Some("pj-deleted"));
    let runner = withdrawal_race();
    let model = ModelRef::new("test", "model");
    let mut how = how(&model, Instant::now() + Duration::from_secs(5));
    let attribution = Attribution {
        db: &db,
        purpose: &purpose,
        deletion_fence: Some(&deletion_fence),
    };
    how.attribution = Some(attribution);
    let mut child = child();
    child.session.session = "mc-dream:deleted:0.0".into();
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
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        side_chats::deleted(&tx, &[scope], crate::memory_writes::now_ms()).unwrap();
        tx.commit().unwrap();
    });
    let result = observed
        .withdraw_queued_guarded(
            &runner,
            &child,
            how.deadline,
            &mut None,
            None,
            Some(&attribution),
        )
        .await;
    assert!(matches!(result, Some(Err(SummaryError::InputDeleted))));
    assert_eq!(*runner.withdrawn.lock().unwrap(), ["queued-1"]);
    assert_eq!(runner.sent_bodies.lock().unwrap().len(), 1);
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

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_queued_timeout_uses_the_receipt_and_paired_cause() {
    check_catalog_withdrawn_after_retract(false).await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_observed_nightly_send_uses_the_receipt_and_paired_cause() {
    check_catalog_withdrawn_after_retract(true).await;
}

async fn check_catalog_withdrawn_after_retract(nightly: bool) {
    let vectors = catalog_withdrawn_tests::vectors();
    let vector = &vectors["runs"][4];
    let end: RunResult = serde_json::from_value(vector["result"].clone()).unwrap();
    let run_id = end.run_id.clone();
    let mut runner = Runner::ended(end);
    runner.queued = true;
    runner.already_started = true;
    let receipt: SendReply = serde_json::from_value(vector["send_status"].clone()).unwrap();
    let submission = receipt.submission_id.clone().unwrap();
    runner.send_answers.get_mut().unwrap().push_back(Ok(
        SendReply::new(send_states::PENDING).with_submission_id(&submission)
    ));
    runner.send_status_answer = Some(Ok(receipt));
    let child = child();
    let model = ModelRef::new("test", "model");
    let park_deadline = Instant::now() + Duration::from_millis(100);
    let mut usage = None;
    let result = if nightly {
        let how = how(&model, Instant::now() + Duration::from_secs(5));
        let mut observed = ObservedSend::default();
        assert!(timeout_at(
            park_deadline,
            send_and_wait_recorded(
                &runner,
                &child,
                "send",
                "prompt",
                &how,
                &mut usage,
                &mut observed,
            )
        )
        .await
        .is_err());
        let result = observed
            .withdraw_queued(&runner, &child, how.deadline, &mut usage)
            .await
            .expect("the nightly cleanup must return the wait");
        if matches!(result, Err(SummaryError::NeverRan(_))) {
            assert!(observed.never_delivered);
        }
        result
    } else {
        let mut how = how(&model, park_deadline);
        how.send = SendKind::TurnTwo;
        send_and_wait_stepped(&runner, &child, "send", "prompt", &how, &mut usage).await
    };
    let wait = match result {
        Err(SummaryError::NeverRan(wait)) => wait,
        Err(error) => panic!("expected a never-ran wait, got {error:?}"),
        Ok(_) => panic!("the queued run unexpectedly finished"),
    };
    assert_eq!(wait.code, "catalog_withdrawn");
    assert!((6_000..=8_000).contains(&(wait.until_ms - wait.at_ms)));
    assert_eq!(
        wait.send,
        if nightly {
            SendKind::Dream
        } else {
            SendKind::TurnTwo
        }
    );
    assert!(usage.is_none());
    assert_eq!(*runner.withdrawn.lock().unwrap(), [submission]);
    assert_eq!(*runner.queried_sends.lock().unwrap(), ["send"]);
    assert_eq!(*runner.polled_ids.lock().unwrap(), [run_id]);
    assert_eq!(*runner.sent_ids.lock().unwrap(), ["send"]);
    assert!(runner.cancel_calls.lock().unwrap().is_empty());
}

/// The runner's store was exchanged since the send, so nobody can tell any
/// more whether it ran.
#[tokio::test(start_paused = true)]
async fn a_send_that_the_runner_only_knows_from_its_list_stays_uncertain() {
    use crate::replaced_outcome_tests::{of_a_send, of_a_status};

    for send in [SendKind::TurnOne, SendKind::TurnTwo, SendKind::Stretch] {
        // A process that sent it before asks once more under the same ID.
        for earlier in [
            None,
            Some(Err(ClientError::unanswered("timeout"))),
            Some(Ok(
                SendReply::new(send_states::PENDING).with_submission_id("queued-1")
            )),
        ] {
            if send == SendKind::TurnTwo && matches!(earlier, Some(Err(_))) {
                // A second turn waits for its next visit after a lost answer.
                continue;
            }
            let mut runner = Runner::ended(completed());
            runner.queued = true;
            runner.withdrawal_refused = true;
            runner.send_status_answer = Some(Err(of_a_status()));
            let expected = 1 + usize::from(earlier.is_some());
            runner
                .send_answers
                .get_mut()
                .unwrap()
                .extend(earlier.clone().into_iter().chain([Err(of_a_send())]));
            let start = Instant::now();
            let model = ModelRef::new("test", "model");
            let mut how = how(&model, start + Duration::from_secs(60));
            how.send = send;
            let mut observed = ObservedSend::default();
            let result = send_and_wait_recorded(
                &runner,
                &child(),
                "send",
                "prompt",
                &how,
                &mut None,
                &mut observed,
            )
            .await;
            assert!(
                matches!(&result, Err(SummaryError::OutcomeUnknown(_))),
                "{send:?} after {earlier:?}: {:?}",
                result.err()
            );
            assert!(!observed.never_delivered, "{send:?} after {earlier:?}");
            let sends = runner.sent_bodies.lock().unwrap();
            assert_eq!(sends.len(), expected, "{send:?} after {earlier:?}");
            assert!(sends.iter().all(|body| body == &sends[0]));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_receipt_refused_outcome_unknown_cannot_clear_a_previously_unanswered_send() {
    use crate::replaced_outcome_tests::of_a_status;

    let mut runner = Runner::ended(completed());
    runner.send_status_answer = Some(Err(of_a_status()));
    runner.send_answers.get_mut().unwrap().extend([
        Err(ClientError::unanswered("timeout")),
        Err(ClientError::refused(
            "invalid_request",
            "cannot resend to the child",
        )),
    ]);
    let model = ModelRef::new("test", "model");
    let mut how = how(&model, Instant::now() + Duration::from_secs(60));
    how.send = SendKind::TurnOne;
    let result = send_and_wait_recorded(
        &runner,
        &child(),
        "send",
        "prompt",
        &how,
        &mut None,
        &mut ObservedSend::default(),
    )
    .await;
    assert!(
        matches!(&result, Err(SummaryError::OutcomeUnknown(_))),
        "unexpected error: {:?}",
        result.err()
    );
    assert_eq!(*runner.queried_sends.lock().unwrap(), ["send"]);
    assert_eq!(*runner.sent_ids.lock().unwrap(), ["send", "send"]);
}
