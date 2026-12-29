//! Broca's capacity refusal bodies as seen by the shared child-run reader.

use super::*;
use crate::summary::account_wait::{DEFAULT_WAIT_MS, MAX_WAIT_MS, MIN_WAIT_MS};
use cortexkit_role_llm_runner::errors::MediaLimit;
use cortexkit_role_llm_runner::run::RunReason;
use cortexkit_role_llm_runner::wire::{read_reply, reply_body};
use serde::de::DeserializeOwned;

const CAPTURE_PAUSE_MS: i64 = 1_795_635_654_113;
const CAPTURE_WAKE_MS: i64 = 1_795_635_774_113;
const CAPTURE_CALLER_NEXT_MS: i64 = 1_796_240_574_113;

fn reply<T: DeserializeOwned>(name: &str) -> T {
    let path = format!(
        "{}/testdata/capacity-refusal-1201/{name}",
        env!("CARGO_MANIFEST_DIR"),
    );
    read_reply(&std::fs::read(&path).expect(&path)).expect(&path)
}

#[test]
fn run_status_wire_round_trips_account_selection_detail() {
    let response = serde_json::json!({"result": {
        "state": "error",
        "error": {
            "class": "transient",
            "message": "No account can admit the run yet.",
            "provider_code": "account_selection_refused",
            "detail": {"routing_detail": {"reason": "concurrency_full", "reset_at_ms": 1_795_635_687_456_u64}}
        }
    }});
    let status: RunStatus = read_reply(&serde_json::to_vec(&response).unwrap()).unwrap();
    let error = status.error.as_ref().unwrap();
    assert_eq!(error.provider_code, "account_selection_refused");
    assert_eq!(error.media_limit_detail(), None);
    let round_trip: Value = serde_json::from_slice(&reply_body(&status).unwrap()).unwrap();
    assert_eq!(round_trip, response);
}

#[test]
fn run_status_wire_exposes_the_typed_media_limit() {
    for (wire, limit) in [
        ("count", MediaLimit::Count),
        ("long_edge_above", MediaLimit::LongEdgeAbove),
        ("request_bytes", MediaLimit::RequestBytes),
    ] {
        let response = serde_json::json!({"result": {
            "state": "error",
            "error": {
                "class": "permanent",
                "message": "The request exceeds a media limit.",
                "provider_code": "media_limit_exceeded",
                "detail": {"limit": wire}
            }
        }});
        let status: RunStatus = read_reply(&serde_json::to_vec(&response).unwrap()).unwrap();
        let mut error = status.error.unwrap();
        assert_eq!(
            error.media_limit_detail().map(|detail| detail.limit),
            Some(limit)
        );
        error.provider_code = "account_selection_refused".into();
        assert_eq!(error.media_limit_detail(), None);
    }
}

fn without_alternate_route(mut client: Runner) -> Runner {
    // Keep the original wait visible after proving that routing was asked
    // again. A refusal with a new reset would supersede the original time.
    client.base = client.base.with_route_refusal_after(
        1,
        routing::RouteError {
            code: "no_route".into(),
            message: "no alternate route".into(),
            detail: None,
        },
    );
    client
}

async fn summary_wait(client: &Runner, code: &str, selects: usize) -> AccountWait {
    let refusal = wait(
        run(client, None, &account_wait_send_tests::job())
            .await
            .expect_err("the summary did not finish"),
    );
    assert_eq!(refusal.code, code);
    assert_eq!(*client.selects.lock().unwrap(), selects);
    assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
    refusal
}

fn assert_absolute_floor(refusal: &AccountWait, hint_ms: i64) {
    assert_eq!(
        refusal.until_ms,
        hint_ms.clamp(refusal.at_ms + MIN_WAIT_MS, refusal.at_ms + MAX_WAIT_MS),
    );
}

#[tokio::test(start_paused = true)]
async fn direct_admission_refusal_reselects_then_waits_one_minute() {
    let error = crate::transport::send_refusal_from_wire_for_test(include_bytes!(
        "../../testdata/capacity-refusal-1201/admission-direct.session.send.json"
    ));
    assert_eq!(
        error.detail.as_ref().unwrap()["routing_detail"]["reason"],
        "concurrency_full"
    );
    let client = without_alternate_route(Runner::ended(RunResult::new("r1", states::ACTIVE)));
    client.send_answers.lock().unwrap().push_back(Err(error));
    let refusal = summary_wait(&client, "account_selection_refused", 2).await;
    assert_eq!(refusal.until_ms, refusal.at_ms + 60_000);
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.reads.lock().unwrap(), 0);
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn tracker_unavailable_and_placement_change_do_not_restrict_cost() {
    let tracker = ClientError::refused("spend_check_unavailable", "tracker unavailable");
    let mut placement = ClientError::refused("account_selection_final", "placement changed");
    placement.detail = Some(serde_json::json!({"cause": "spending_placement_changed"}));
    for (error, code) in [
        (tracker, "spend_check_unavailable"),
        (placement, "spending_placement_changed"),
    ] {
        let mut client =
            without_alternate_route(Runner::ended(RunResult::new("r1", states::ACTIVE)));
        client.base.covered_router = true;
        client.base.covered_runner = true;
        client.refuses_at_limit = true;
        client.send_answers.get_mut().unwrap().push_back(Err(error));
        let result = run(&client, None, &account_wait_send_tests::job()).await;
        assert!(
            matches!(result, Err(SummaryError::NeverRan(wait) | SummaryError::AccountWait(wait)) if wait.code == code)
        );
        let requests = client.base.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].cost.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn ordered_admission_pending_replays_the_same_send_until_named() {
    let pending: SendReply = reply("admission-ordered.session.send.json");
    assert_eq!(pending.state, send_states::PENDING);
    assert_eq!(
        pending.submission_id.as_deref(),
        Some("sub-run-sid-Example00000000000001")
    );
    assert!(pending.run_id.is_none());
    let client = Runner::ended(
        RunResult::new("r1", states::ERROR).with_error(RunError::new(
            "transient",
            "routing refused the run",
            "account_selection_refused",
        )),
    );
    client.send_answers.lock().unwrap().push_back(Ok(pending));
    let start = tokio::time::Instant::now();
    let refusal = wait(send_error(&client, SendKind::TurnOne).await);
    assert!(start.elapsed() > Duration::ZERO);
    assert_eq!(refusal.code, "account_selection_refused");
    assert_eq!(*client.sent_ids.lock().unwrap(), ["send", "send"]);
    assert_eq!(*client.polled_ids.lock().unwrap(), ["r1"]);
    assert!(client.withdrawn.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn ordered_admission_finished_shape_follows_the_named_run() {
    // The child-run reader does not call session.send_status. The receipt has
    // a SendReply shape; when replaying session.send gives a finished receipt,
    // the named run's result determines the outcome.
    let finished: SendReply = reply("admission-ordered.session.send_status.json");
    assert_eq!(finished.state, send_states::FINISHED);
    assert_eq!(finished.reason.as_deref(), Some("error"));
    let id = finished.run_id.clone().expect("a run-shaped refusal id");
    let result = RunResult::new(&id, states::ERROR).with_error(
        RunError::new(
            "transient",
            "routing refused the run",
            "account_selection_refused",
        )
        .with_retry_after_secs(30.0),
    );
    let client = without_alternate_route(Runner::ended(result));
    client.send_answers.lock().unwrap().push_back(Ok(finished));
    let refusal = summary_wait(&client, "account_selection_refused", 2).await;
    assert_eq!(refusal.until_ms, refusal.at_ms + 60_000);
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.polled_ids.lock().unwrap(), [id]);
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn ordered_admission_status_alone_cannot_replace_a_missing_result() {
    let status: RunStatus = reply("admission-ordered.run.status.json");
    assert_eq!(status.state, states::ERROR);
    assert_eq!(status.usage.as_ref().unwrap().steps, 0);
    assert!(status.awaits.is_none());

    // No admission run.result was captured. The same error in a result is a
    // wait, but status supplies no caller-owned wait for cleanup to adopt.
    let result_shaped = without_alternate_route(Runner::waiting(status.clone()));
    let refusal = summary_wait(&result_shaped, "account_selection_refused", 2).await;
    assert_eq!(refusal.until_ms, refusal.at_ms + 60_000);
    assert_eq!(*result_shaped.cancelled.lock().unwrap(), 0);

    let status_only = Runner {
        status: Some(status),
        failed_reads: usize::MAX,
        ..Runner::ended(RunResult::new("r1", states::ACTIVE))
    };
    let failure = run(&status_only, None, &account_wait_send_tests::job())
        .await
        .unwrap_err();
    assert!(matches!(failure, SummaryError::Failed(message) if message.contains(TIMED_OUT)));
    assert_eq!(*status_only.reports.lock().unwrap(), [Outcome::Failed]);
    assert_eq!(*status_only.cancelled.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn paused_continuation_cancels_now_and_reselects_as_an_account_limit() {
    let status: RunStatus = reply("continuation-paused.run.status.json");
    assert_eq!(status.state, states::PAUSED);
    assert_eq!(status.reason, Some(RunReason::AccountLimit));
    let awaits = status.awaits.as_ref().unwrap();
    assert_eq!(awaits.party, AwaitParty::Runner);
    assert_eq!(awaits.next_ms, Some(CAPTURE_WAKE_MS as u64));
    let resume = status.resume_not_before_ms;
    assert_eq!(resume, Some(CAPTURE_WAKE_MS as u64));
    assert_eq!(status.usage.as_ref().unwrap().steps, 0);

    // As on older Broca runs, the result stub carries the pause and provider
    // error; only the captured status carries the runner-owned wake.
    let client = without_alternate_route(Runner::waiting(status));
    let start = tokio::time::Instant::now();
    let refusal = summary_wait(&client, "account_limit_exhausted", 2).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(*client.cancelled.lock().unwrap(), 1);
    assert_eq!(*client.reads.lock().unwrap(), 1);
    assert_absolute_floor(&refusal, CAPTURE_WAKE_MS);
    let results = client.results.lock().unwrap();
    let fixed = AccountWait::of_paused_run(
        results.front().unwrap(),
        resume,
        SendKind::TurnOne,
        CAPTURE_PAUSE_MS,
    )
    .unwrap();
    assert_eq!(fixed.until_ms, CAPTURE_WAKE_MS);
}

#[tokio::test(start_paused = true)]
async fn terminal_continuation_result_supplies_the_caller_floor_at_cleanup() {
    let status: RunStatus = reply("continuation.run.status.json");
    assert_eq!(status.state, states::ERROR);
    assert_eq!(status.usage.as_ref().unwrap().steps, 0);
    let awaits = status.awaits.as_ref().unwrap();
    assert_eq!(awaits.party, AwaitParty::Caller);
    assert_eq!(awaits.next_ms, Some(CAPTURE_CALLER_NEXT_MS as u64));

    let client = Runner {
        status: Some(status),
        result_after_status: Mutex::new(Some(reply("continuation.run.result.json"))),
        ..Runner::ended(RunResult::new("r1", states::ACTIVE))
    };
    let start = tokio::time::Instant::now();
    let refusal = summary_wait(&client, "account_limit_exhausted", 1).await;
    assert_eq!(start.elapsed(), RUN_TIMEOUT);
    assert!(*client.reads.lock().unwrap() > 1);
    assert!(client.result_after_status.lock().unwrap().is_none());
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
    assert_absolute_floor(&refusal, CAPTURE_CALLER_NEXT_MS);
}

#[tokio::test(start_paused = true)]
async fn terminal_continuation_result_reselects_then_uses_the_caller_floor() {
    let result: RunResult = reply("continuation.run.result.json");
    assert_eq!(result.state, states::ERROR);
    assert_eq!(result.usage.as_ref().unwrap().steps, 0);
    assert!(result.final_message.is_none());

    // At capture the caller's hint is seven days away. Near that hint, it
    // still wins over the provider's relative delay and distant reset.
    let at_capture =
        AccountWait::of_ended_run(&result, SendKind::TurnOne, CAPTURE_WAKE_MS).unwrap();
    assert_eq!(at_capture.until_ms, CAPTURE_WAKE_MS + 6 * 60 * 60 * 1_000);
    let near_floor =
        AccountWait::of_ended_run(&result, SendKind::TurnOne, CAPTURE_CALLER_NEXT_MS - 120_000)
            .unwrap();
    assert_eq!(near_floor.until_ms, CAPTURE_CALLER_NEXT_MS);

    let id = result.run_id.clone();
    let mut send_reply = SendReply::new(states::ACTIVE);
    send_reply.run_id = Some(id.clone());
    let client = without_alternate_route(Runner::ended(result));
    client
        .send_answers
        .lock()
        .unwrap()
        .push_back(Ok(send_reply));
    let start = tokio::time::Instant::now();
    let refusal = summary_wait(&client, "account_limit_exhausted", 2).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_eq!(*client.polled_ids.lock().unwrap(), [id]);
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
    assert_absolute_floor(&refusal, CAPTURE_CALLER_NEXT_MS);
}

/// Model Runner 0.4.293 gives two of these refusals another code. Where all
/// places were taken the summary waits as before. Where routing didn't answer
/// it failed under the old code and waits under the new one.
#[tokio::test(start_paused = true)]
async fn a_renamed_account_refusal_waits() {
    let read = |set: &str, case: &str, method: &str| {
        let path = format!(
            "{}/testdata/broca-account-refusals-v1/{set}/{case}.{method}.json",
            env!("CARGO_MANIFEST_DIR"),
        );
        std::fs::read(&path).expect(&path)
    };
    for case in ["silent", "timeout", "busy"] {
        for queued in [false, true] {
            let mut waits = Vec::new();
            for set in ["old", "new"] {
                let client = without_alternate_route(if queued {
                    let status: RunStatus = read_reply(&read(set, case, "run.status")).unwrap();
                    Runner::ended(
                        RunResult::new("r1", states::ERROR).with_error(status.error.unwrap()),
                    )
                } else {
                    let client = Runner::ended(RunResult::new("r1", states::ACTIVE));
                    // Refused each time, so a short retry doesn't get through.
                    client.send_answers.lock().unwrap().extend((0..8).map(|_| {
                        Err(crate::transport::send_refusal_from_wire_for_test(&read(
                            set,
                            case,
                            "session.send",
                        )))
                    }));
                    client
                });
                let label = format!("{case} queued={queued} {set}");
                let error = run(&client, None, &account_wait_send_tests::job())
                    .await
                    .expect_err("the summary did not finish");
                waits.push(match error {
                    SummaryError::AccountWait(wait) => {
                        assert_eq!(
                            *client.reports.lock().unwrap(),
                            [Outcome::Cancelled],
                            "{label}"
                        );
                        assert_eq!(*client.sends.lock().unwrap(), 1, "{label}");
                        Some(wait.until_ms - wait.at_ms)
                    }
                    SummaryError::Failed(_) => None,
                    other => panic!("{label}: {other:?}"),
                });
            }
            println!("REPLAY {case} queued={queued}: {waits:?}");
            assert!(waits[1].is_some(), "{case} queued={queued}");
            if case == "busy" {
                assert_eq!(waits[0], waits[1], "queued={queued}");
            } else {
                assert_eq!(waits[0], None, "{case} queued={queued}");
            }
        }
    }
}

/// Routing's own time for asking again and a delay can both arrive. The runner
/// turns them into one delay, and a summary waits exactly that long, on a send
/// refused at once and on one that waited behind a running turn. A time to ask
/// again isn't a date on which the account's quota comes back.
#[test]
fn a_summary_waits_the_one_delay_that_the_runner_names() {
    let read = |set: &str, case: &str, name: &str| {
        let path = format!(
            "{}/testdata/broca-clocked-rechecks-v1/{set}/{case}/{name}.json",
            env!("CARGO_MANIFEST_DIR"),
        );
        std::fs::read(&path).expect(&path)
    };
    // When the runner received routing's answer, by the set's README.
    let now = 1_784_721_600_000_i64;
    for (case, seconds) in [
        ("exhausted", Some(120)),
        ("round-up", Some(120)),
        ("reserve", Some(90)),
        ("later", Some(121)),
        ("hold", Some(90)),
        // Five seconds, raised to the shortest wait of a summary.
        ("capacity", Some(MIN_WAIT_MS / 1000)),
        ("delay", Some(150)),
        ("unknown", None),
    ] {
        let expected = seconds.map_or(DEFAULT_WAIT_MS, |seconds| seconds * 1000);
        for direct in ["direct-true", "direct-false"] {
            let refusal: Value = serde_json::from_slice(&read("new", case, direct)).unwrap();
            let wait = AccountWait::of_refusal(
                refusal["code"].as_str().unwrap(),
                Some(&refusal["detail"]),
                SendKind::TurnOne,
                now,
            )
            .expect(case);
            assert_eq!(wait.until_ms - now, expected, "{case} {direct}");
        }
        for queued in ["run.status", "run.result"] {
            let answer: Value = serde_json::from_slice(&read("new", case, queued)).unwrap();
            let error = serde_json::from_value(answer["result"]["error"].clone()).expect(case);
            let wait = AccountWait::of_run_error(&error, SendKind::TurnOne, now).expect(case);
            assert_eq!(wait.until_ms - now, expected, "{case} {queued}");
        }
    }
}
