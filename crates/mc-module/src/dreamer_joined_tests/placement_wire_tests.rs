use crate::summary::account_wait::{SendKind, TEST_NOW_MS};
use crate::summary::placement;
use crate::summary::placement_tests::{
    direct_refusal, run_result as broca_result, run_status as broca_status, send_status_reply,
    stream_error, thalamus_run_result, thalamus_run_status, thalamus_send_status, PlacementRunner,
};
use cortexkit_role_llm_runner::run::{states, RunResult};
use cortexkit_role_llm_runner::send::SendReply;
use mc_dreamer::dreamer::run::tests::{job, Client, Ends, Task};
use mc_dreamer::dreamer::run::{run, TaskError};

fn pending_receipt() -> SendReply {
    let mut reply = SendReply::new(send_states::PENDING);
    reply.submission_id = Some("dream-queued-1".into());
    reply
}

fn task_error_placement(error: &TaskError) -> AccountWait {
    let TaskError::AccountWait {
        wait,
        usage,
        pre_admission_no_model,
        ..
    } = error
    else {
        panic!("expected TaskError::AccountWait, got {error:?}");
    };
    assert!(wait.is_placement_changed(), "{wait:?}");
    assert_eq!(wait.send, SendKind::Dream);
    assert_eq!(wait.until_ms - wait.at_ms, placement::HOLD_MS);
    assert!(usage.is_none(), "no model steps were spent");
    assert!(!pre_admission_no_model);
    wait.clone()
}

#[tokio::test(start_paused = true)]
async fn nightly_task_replays_stop_on_one_request_as_cancelled_and_run_later_fresh() {
    let now = 1_800_000_000_000_i64;
    TEST_NOW_MS
        .scope(now, async {
            let mut native_cases: Vec<(&str, Client, bool)> = Vec::new();

            // Direct refusal of session.send (detail.cause).
            let mut direct = Client::new(&["p/a", "p/b"], &[Ends::Reply("ok")]);
            direct
                .send_errors
                .get_mut()
                .unwrap()
                .push_back(direct_refusal());
            native_cases.push(("broca direct", direct, false));

            // Broca queued: pending receipt, then finished send status naming the run.
            let mut broca_queued = Client::new(
                &["p/a", "p/b"],
                &[
                    Ends::Result(Box::new(broca_result("placement"))),
                    Ends::Reply("ok"),
                ],
            );
            broca_queued
                .send_replies
                .get_mut()
                .unwrap()
                .extend([pending_receipt(), send_status_reply()]);
            native_cases.push(("broca queued poll", broca_queued, true));

            // Same queued case when the send names its run at once: one send call.
            let mut broca_named = Client::new(
                &["p/a", "p/b"],
                &[
                    Ends::Result(Box::new(broca_result("placement"))),
                    Ends::Reply("ok"),
                ],
            );
            broca_named
                .send_replies
                .get_mut()
                .unwrap()
                .push_back(send_status_reply());
            native_cases.push(("broca send_status finished", broca_named, false));

            // Resumed after restart (run.result) and stream error payload.
            let mut resumed = Client::new(
                &["p/a", "p/b"],
                &[
                    Ends::Result(Box::new(broca_result("resumed"))),
                    Ends::Reply("ok"),
                ],
            );
            resumed.status = Some(broca_status("resumed"));
            native_cases.push(("broca resumed", resumed, false));

            let mut from_stream = Client::new(
                &["p/a", "p/b"],
                &[
                    Ends::Result(Box::new(
                        RunResult::new("stream-run", states::ERROR).with_error(stream_error()),
                    )),
                    Ends::Reply("ok"),
                ],
            );
            from_stream
                .send_replies
                .get_mut()
                .unwrap()
                .push_back(SendReply::new(states::ACTIVE).with_run_id("stream-run"));
            native_cases.push(("stream error", from_stream, false));

            // Thalamus first-question and after-a-pause, via run.result and run.status errors.
            for case in ["first-question", "after-a-pause"] {
                let mut via_result = Client::new(
                    &["p/a", "p/b"],
                    &[
                        Ends::Result(Box::new(thalamus_run_result(case))),
                        Ends::Reply("ok"),
                    ],
                );
                via_result.status = Some(thalamus_run_status(case));
                via_result
                    .send_replies
                    .get_mut()
                    .unwrap()
                    .push_back(thalamus_send_status(case));
                native_cases.push((
                    if case == "first-question" {
                        "thalamus first-question result"
                    } else {
                        "thalamus after-a-pause result"
                    },
                    via_result,
                    false,
                ));
            }

            let mut expected: Option<TaskError> = None;
            for (name, client, poll_twice) in native_cases {
                let error = run(&client, &job(), &Task { fits: true })
                    .await
                    .expect_err("placement refusal never completes a nightly batch");
                task_error_placement(&error);
                if let Some(first) = &expected {
                    assert_eq!(
                        &error, first,
                        "{name}: all recordings end in the same TaskError"
                    );
                } else {
                    expected = Some(error);
                }
                assert_eq!(
                    client.selects.lock().unwrap().len(),
                    1,
                    "{name}: only one model selected"
                );
                assert_eq!(
                    *client.reports.lock().unwrap(),
                    ["decision-a cancelled"],
                    "{name}: cancelled, never failed"
                );
                assert!(
                    client.cancels.lock().unwrap().is_empty(),
                    "{name}: nothing cancelled"
                );
                {
                    let sends = client.sends.lock().unwrap();
                    if poll_twice {
                        assert_eq!(sends.len(), 2, "{name}: {sends:?}");
                        assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
                        assert_eq!(sends[0].1.prompt, sends[1].1.prompt);
                    } else {
                        assert_eq!(sends.len(), 1, "{name}: one request only");
                    }
                }

                // A later new run is a new request with a new send id and a fresh select.
                let mut later_job = job();
                later_job.run_id = "next-night-18";
                let reply = run(&client, &later_job, &Task { fits: true })
                    .await
                    .expect("a later new nightly run is not refused");
                assert_eq!(reply.text, "ok");
                let sends = client.sends.lock().unwrap();
                let last = &sends.last().unwrap().1;
                assert_ne!(last.send_id, sends[0].1.send_id, "{name}: fresh send id");
                assert_eq!(
                    client.selects.lock().unwrap().len(),
                    2,
                    "{name}: fresh spending check select"
                );
            }

            // `run.status` carrying the cause while `run.result` is unreadable.
            for status in [
                broca_status("resumed"),
                broca_status("placement"),
                thalamus_run_status("first-question"),
                thalamus_run_status("after-a-pause"),
            ] {
                let client = PlacementRunner::status_only(status);
                let error = run(&client, &job(), &Task { fits: true })
                    .await
                    .expect_err("status error must end dreamer run as hold");
                let TaskError::AccountWait { wait, usage, .. } = &error else {
                    panic!("expected TaskError::AccountWait, got {error:?}");
                };
                assert!(wait.is_placement_changed(), "{wait:?}");
                assert_eq!(wait.send, SendKind::Dream);
                assert_eq!(wait.until_ms - wait.at_ms, placement::HOLD_MS);
                assert!(usage.is_none());
                assert_eq!(client.select_count(), 1);
                assert_eq!(client.sends.lock().unwrap().len(), 1);
                assert!(client.cancels.lock().unwrap().is_empty());
                assert!(*client.status_reads.lock().unwrap() >= 1);
            }
        })
        .await;
}

use crate::summary::account_wait::AccountWait;
use cortexkit_role_llm_runner::send::states as send_states;

#[tokio::test]
async fn a_keepers_long_reads_leave_the_shared_connection_free() {
    mc_dreamer::dreamer::engine::keeper::tests::a_keepers_long_reads_leave_the_shared_connection_free(direct_refusal()).await;
}

#[tokio::test(start_paused = true)]
async fn a_keeper_whose_spending_approval_changed_waits_for_its_next_night() {
    mc_dreamer::dreamer::engine::keeper::tests::a_keeper_whose_spending_approval_changed_waits_for_its_next_night(direct_refusal()).await;
}

#[tokio::test(start_paused = true)]
async fn a_spending_placement_change_ends_the_night_as_a_wait_with_sentence_and_next_slot() {
    let cases = vec![
        ("broca direct", PlacementRunner::direct()),
        ("broca queued", PlacementRunner::queued("placement")),
        (
            "broca placement",
            PlacementRunner::ended(broca_result("placement")),
        ),
        (
            "broca resumed",
            PlacementRunner::ended(broca_result("resumed")),
        ),
        (
            "thalamus first-question",
            PlacementRunner::thalamus_delivery("first-question"),
        ),
        (
            "thalamus after-a-pause",
            PlacementRunner::thalamus_delivery("after-a-pause"),
        ),
    ];
    mc_dreamer::dreamer::engine::tests::a_spending_placement_change_ends_the_night_as_a_wait_with_sentence_and_next_slot(cases, |client| {
        let no_cancels = client.cancels.lock().unwrap().is_empty();
        let only_cancelled = client.reports.lock().unwrap().iter().all(|report| {
            report.outcome == cortexkit_role_routing::report::Outcome::Cancelled
        });
        (client.select_count(), no_cancels, only_cancelled)
    }).await;
}

#[tokio::test(start_paused = true)]
async fn a_spending_placement_wait_for_a_nightly_task_runs_at_its_next_scheduled_slot() {
    mc_dreamer::dreamer::engine::tests::a_spending_placement_wait_for_a_nightly_task_runs_at_its_next_scheduled_slot(|| {
        let client = PlacementRunner::new();
        client.results.lock().unwrap().extend([
            Ok(broca_result("placement")),
            Ok(crate::summary::placement_tests::completed_text_result("ok")),
        ]);
        client
    }, |client| {
        client.sends.lock().unwrap().iter().map(|(_, send)| send.send_id.clone()).collect()
    }).await;
}
