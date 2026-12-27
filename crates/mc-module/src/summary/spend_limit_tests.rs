//! A run the runner starts paused because a spending limit is reached.

use super::super::never_ran_tests::{child, completed, direct_model};
use super::*;
use crate::summary::account_wait::{SpendHold, TEST_NOW_MS};
use cortexkit_role_budget::{Period, RefuseReason, Scope, SpendLimit, SpendLimitReached};
use cortexkit_role_llm_runner::run::{RunReason, RunStatus};

const NOW: i64 = SAME_SEND_WAIT_NOW;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

/// The limit that starts anew at `resets_at_ms`, as every answer names it.
fn reached(resets_at_ms: i64, reason: Option<RefuseReason>) -> SpendLimitReached {
    let mut limit = SpendLimit::new(
        Scope::Overall,
        Period::Day,
        1_000_000_000,
        1_000_000_000,
        resets_at_ms as u64,
    );
    limit.reason = reason;
    SpendLimitReached::new(limit)
}

/// `run.result` while the limit, which starts anew at `resets_at_ms`, holds.
pub(crate) fn paused(resets_at_ms: i64, reason: Option<RefuseReason>) -> RunResult {
    let mut paused = RunResult::new("r1", states::PAUSED);
    paused.reason = Some(RunReason::SpendLimit.into());
    paused.with_spend_limit(reached(resets_at_ms, reason).with_card_id("example-card"))
}

/// The refusal of a send that asked not to wait.
pub(crate) fn refused(resets_at_ms: i64) -> ClientError {
    let mut error = ClientError::refused(SPEND_LIMIT_REACHED, "the limit is reached");
    error.detail = Some(serde_json::to_value(reached(resets_at_ms, None)).unwrap());
    error
}

/// The end of a run whose send asked not to wait.
fn ended_at(resets_at_ms: i64) -> RunResult {
    let mut error = RunError::new("permanent", "the limit is reached", SPEND_LIMIT_REACHED);
    error.detail = refused(resets_at_ms).detail;
    let mut ended = RunResult::new("r1", states::ERROR);
    ended.error = Some(error);
    ended
}

fn never_delivered() -> SendReply {
    SendReply::new(send_states::NOT_DELIVERED)
        .with_run_id("r1")
        .with_reason(REASON_SPEND_LIMIT_REACHED)
}

/// A runner with this answer, and routing without another route.
fn runner(result: RunResult) -> Runner {
    Runner {
        selection_limit: 1,
        ..Runner::ended(result)
    }
}

async fn waited(client: &Runner) -> AccountWait {
    let result = TEST_NOW_MS
        .scope(NOW, run(client, None, &account_wait_send_tests::job()))
        .await;
    assert_eq!(
        *client.reads.lock().unwrap(),
        1,
        "the pause was waited through"
    );
    match result {
        Err(SummaryError::AccountWait(wait)) => wait,
        other => panic!("no wait: {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn a_reached_limit_cancels_the_run_at_once_and_is_asked_again_every_hour() {
    for (reset, next_try) in [
        (NOW + 30 * MINUTE, NOW + 30 * MINUTE),
        (NOW + 9 * HOUR, NOW + HOUR),
    ] {
        let client = runner(paused(reset, None));
        let wait = waited(&client).await;
        assert_eq!(wait.code, "spend_limit");
        assert_eq!(wait.until_ms, next_try);
        assert_eq!(
            wait.spend_limit(),
            Some(SpendHold {
                ends_ms: reset,
                totals_unsynced: false
            })
        );
        assert_eq!(client.cancel_calls.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
    }
}

#[tokio::test(start_paused = true)]
async fn unreadable_totals_wait_five_minutes_and_not_for_the_limits_reset() {
    let client = runner(paused(NOW + 9 * HOUR, Some(RefuseReason::TotalsUnsynced)));
    let wait = waited(&client).await;
    assert_eq!(wait.until_ms, NOW + 5 * MINUTE);
    assert_eq!(
        wait.spend_limit(),
        Some(SpendHold {
            ends_ms: NOW + 5 * MINUTE,
            totals_unsynced: true
        })
    );
}

#[tokio::test(start_paused = true)]
async fn a_limit_without_a_reset_time_waits_until_the_hourly_try() {
    let mut result = paused(NOW, None);
    result.spend_limit = None;
    let wait = waited(&runner(result)).await;
    assert_eq!(wait.until_ms, NOW + HOUR);
    assert_eq!(wait.spend_limit().unwrap().ends_ms, NOW + HOUR);
}

/// The runner goes on with a paused run by itself, so work that starts again
/// beside one whose cancel is in doubt could be paid for twice.
#[tokio::test(start_paused = true)]
async fn a_lost_cancel_ends_the_summary_without_a_second_run() {
    let client = Runner {
        cancels: false,
        ..Runner::ended(paused(NOW + HOUR, None))
    };
    let result = run(&client, None, &account_wait_send_tests::job()).await;
    let Err(SummaryError::Failed(error)) = result else {
        panic!("not handled as a lost cancel: {result:?}");
    };
    assert!(error.contains(LIMITED_RUN_LEFT), "{error}");
    assert_eq!(client.cancel_calls.lock().unwrap().len(), 1);
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.selects.lock().unwrap(), 1);
}

async fn sent(client: &Runner) -> Result<Reply, SummaryError> {
    send_and_wait(
        client,
        &child(),
        "send",
        "prompt",
        &direct_model(&ModelRef::new("provider", "model"), SendKind::TurnOne),
        &mut None,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn a_run_that_ended_after_the_limit_was_raised_keeps_its_answer() {
    let results = || {
        Mutex::new(VecDeque::from([
            paused(NOW + HOUR, None),
            completed("summary"),
        ]))
    };
    // The cancel finds no run left.
    let ended = Runner {
        results: results(),
        cancel_finds_no_run: true,
        ..Runner::ended(completed("summary"))
    };
    assert_eq!(sent(&ended).await.unwrap().text, "summary");
    assert_eq!(ended.cancel_calls.lock().unwrap().len(), 1);
    // The status before the cancel already says so.
    let known = Runner {
        results: results(),
        status: Some(RunStatus::new(states::COMPLETED)),
        ..Runner::ended(completed("summary"))
    };
    assert_eq!(sent(&known).await.unwrap().text, "summary");
    assert!(known.cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_pause_for_an_unknown_reason_is_waited_through() {
    let mut unknown = paused(NOW + HOUR, None);
    unknown.reason = Some("a_newer_reason".into());
    let client = Runner {
        results: Mutex::new(VecDeque::from([
            unknown.clone(),
            unknown,
            completed("summary"),
        ])),
        ..Runner::ended(completed("summary"))
    };
    assert_eq!(sent(&client).await.unwrap().text, "summary");
    assert!(client.cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_persons_history_shows_no_failed_run() {
    let (_, observed) = observe_wait_run(runner(paused(NOW + HOUR, None))).await;
    assert_eq!(
        observed["run_record"],
        serde_json::json!(["noop", "account_wait", 0, 1, null])
    );
    assert_eq!(observed["invocations"], serde_json::json!([]));
}

/// Runs the summary on the stand-in whose routes answer in this order.
async fn on_routes(
    answers: Vec<account_wait_send_tests::Answer>,
) -> (Result<bool, SummaryError>, account_wait_send_tests::Client) {
    let mut client = account_wait_send_tests::Client::new(*answers.last().unwrap());
    client.scripted_answers = answers;
    let result = TEST_NOW_MS
        .scope(NOW, run(&client, None, &account_wait_send_tests::job()))
        .await
        .map(|summary| summary.is_some());
    (result, client)
}

#[tokio::test(start_paused = true)]
async fn another_route_writes_the_summary_and_only_the_limited_one_is_left_out() {
    use account_wait_send_tests::Answer;

    let (result, client) = on_routes(vec![
        Answer::PausedForSpendLimit(NOW + HOUR),
        Answer::Completed,
    ])
    .await;
    assert_eq!(result, Ok(true));
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].exclude, None);
    // The route key alone: the same model of another provider stays allowed.
    assert_eq!(requests[1].exclude, Some(vec!["test/model-1".to_owned()]));
    assert_eq!(requests[1].exclude_providers, None);
}

#[tokio::test(start_paused = true)]
async fn limited_routes_stay_inside_the_ordinary_number_of_fallbacks() {
    use account_wait_send_tests::Answer;

    let (result, client) = on_routes(vec![
        Answer::PausedForSpendLimit(NOW + 9 * HOUR),
        Answer::PausedForSpendLimit(NOW + 30 * MINUTE),
        Answer::PausedForSpendLimit(NOW + 5 * HOUR),
        Answer::Completed,
    ])
    .await;
    let Err(SummaryError::AccountWait(wait)) = result else {
        panic!("no wait: {result:?}");
    };
    assert_eq!(client.requests.lock().unwrap().len(), 1 + MAX_FALLBACKS);
    // The first of the limits to start anew frees a route.
    assert_eq!(wait.spend_limit().unwrap().ends_ms, NOW + 30 * MINUTE);
    assert_eq!(wait.until_ms, NOW + 30 * MINUTE);
}

#[tokio::test(start_paused = true)]
async fn an_account_that_frees_up_sooner_moves_only_the_next_try() {
    use account_wait_send_tests::Answer;

    let client = account_wait_send_tests::Client::new(Answer::PausedForSpendLimit(NOW + 9 * HOUR))
        .with_route_refusal_after(
            1,
            routing::RouteError {
                code: "no_route".into(),
                message: "the other accounts are out".into(),
                detail: Some(serde_json::json!({
                    "reason": "quota_or_cooldown", "reset_at_ms": NOW + 20 * MINUTE,
                })),
            },
        );
    let result = TEST_NOW_MS
        .scope(NOW, run(&client, None, &account_wait_send_tests::job()))
        .await;
    let Err(SummaryError::AccountWait(wait)) = result else {
        panic!("no wait: {result:?}");
    };
    assert_eq!(wait.code, "spend_limit");
    assert_eq!(wait.spend_limit().unwrap().ends_ms, NOW + 9 * HOUR);
    assert_eq!(wait.until_ms, NOW + 20 * MINUTE);
}

#[tokio::test(start_paused = true)]
async fn another_models_failure_is_still_a_failure() {
    use account_wait_send_tests::Answer;

    let (result, _) = on_routes(vec![
        Answer::PausedForSpendLimit(NOW + HOUR),
        Answer::InvalidSummary,
        Answer::PausedForSpendLimit(NOW + HOUR),
    ])
    .await;
    let Err(SummaryError::Failed(error)) = result else {
        panic!("the failure was hidden: {result:?}");
    };
    assert!(error.contains("invalid turn-one reply"), "{error}");
}

/// A stop charges the summary with a failure only when a model was paid for
/// it, and never with the limit.
#[test]
fn a_stop_after_a_limited_route_is_charged_with_no_failure() {
    let wait = || AccountWait::of_spend_limit(None, SendKind::TurnOne, NOW);
    let held = Some("the route is held back".to_owned());
    let stopped = stopped_before_next_route(None, held.clone(), None, Some(wait()));
    let (error, stopped) = stopped.split_stop();
    assert!(stopped);
    assert!(matches!(error, SummaryError::AccountWait(_)), "{error:?}");
    let paid = Some("the model gave no usable summary".to_owned());
    let error = stopped_before_next_route(paid, held, None, Some(wait()));
    assert!(matches!(error, SummaryError::Failed(_)), "{error:?}");
}

#[tokio::test(start_paused = true)]
async fn a_send_asks_to_refuse_only_where_the_runner_can() {
    for (declared, word) in [(true, Some("refuse")), (false, None)] {
        let client = Runner {
            refuses_at_limit: declared,
            ..Runner::ended(completed("summary"))
        };
        assert_eq!(sent(&client).await.unwrap().text, "summary");
        let body: Value = serde_json::from_slice(&client.sent_bodies.lock().unwrap()[0]).unwrap();
        assert_eq!(body.get("on_spend_limit").and_then(Value::as_str), word);
    }
}

/// However the runner refuses, the work waits as it does for a paused run,
/// and there is no run to cancel.
#[tokio::test(start_paused = true)]
async fn a_refusal_at_the_limit_holds_the_summary_as_a_pause_does() {
    let reset = NOW + 9 * HOUR;
    let base = || runner(ended_at(reset));
    let answers = |answer| Mutex::new(VecDeque::from([answer]));
    let mut awaits_person = ended_at(reset);
    awaits_person.awaits = Some(RunAwaits::new(AwaitParty::Person, 0));
    for (case, client) in [
        (
            "the send",
            Runner {
                send_answers: answers(Err(refused(reset))),
                ..base()
            },
        ),
        (
            "a send that waited",
            Runner {
                send_answers: answers(Ok(never_delivered())),
                ..base()
            },
        ),
        ("in the middle of the run", base()),
        ("a run that names the person", runner(awaits_person)),
        (
            "a withdrawn send that had ended by itself",
            Runner {
                queued: true,
                already_started: true,
                send_status_answer: Some(Ok(never_delivered())),
                ..base()
            },
        ),
        (
            "a repeated send whose first answer was lost",
            Runner {
                send_answers: Mutex::new(VecDeque::from([
                    Err(ClientError::unanswered("lost")),
                    Err(refused(reset)),
                ])),
                send_status_answer: Some(Ok(never_delivered())),
                ..base()
            },
        ),
    ] {
        let result = TEST_NOW_MS
            .scope(NOW, run(&client, None, &account_wait_send_tests::job()))
            .await;
        let Err(SummaryError::AccountWait(wait)) = result else {
            panic!("{case}: no wait: {result:?}");
        };
        assert_eq!(wait.code, "spend_limit", "{case}");
        assert_eq!(wait.until_ms, NOW + HOUR, "{case}");
        assert_eq!(wait.spend_limit().unwrap().ends_ms, reset, "{case}");
        assert!(client.cancel_calls.lock().unwrap().is_empty(), "{case}");
        assert_eq!(
            *client.reports.lock().unwrap(),
            [Outcome::Cancelled],
            "{case}"
        );
    }
}

/// The answers that Third-Party Harnesses recorded for its runner
/// (`testdata/thalamus-refused-spend-limit-v1`).
#[tokio::test(start_paused = true)]
async fn recorded_refusals_at_the_limit_hold_the_summary() {
    fn recorded<T: serde::de::DeserializeOwned>(name: &str) -> T {
        let path = format!(
            "{}/testdata/thalamus-refused-spend-limit-v1/{name}.reply.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let body = std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
        serde_json::from_slice(&body).unwrap_or_else(|error| panic!("{path}: {error}"))
    }
    // The clock of the recording, and when its limit starts anew.
    let (now, reset) = (1_000_000, 2_000_000);
    for (case, send) in [
        (
            "before-the-start",
            Some(recorded::<SendReply>("before-the-start.send")),
        ),
        ("during-the-turn", None),
    ] {
        let status: RunStatus = recorded(&format!("{case}.run-status"));
        let ended = RunResult::new("r1", &status.state).with_error(status.error.unwrap());
        let client = runner(ended);
        client.send_answers.lock().unwrap().extend(send.map(Ok));
        let result = TEST_NOW_MS
            .scope(now, run(&client, None, &account_wait_send_tests::job()))
            .await;
        let Err(SummaryError::AccountWait(wait)) = result else {
            panic!("{case}: no wait: {result:?}");
        };
        assert_eq!(wait.until_ms, reset, "{case}");
        assert_eq!(wait.spend_limit().unwrap().ends_ms, reset, "{case}");
    }
}

/// The same for Model Runner (`testdata/broca-refused-spend-limit-v1`): the
/// send refused at once, given back from the queue, and the run ended after
/// a paid step. Unreadable totals are over long before the limit's reset.
#[tokio::test(start_paused = true)]
async fn model_runners_recorded_refusals_at_the_limit_hold_the_summary() {
    fn recorded(name: &str) -> Value {
        let path = format!(
            "{}/testdata/broca-refused-spend-limit-v1/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let body = std::fs::read(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
        serde_json::from_slice(&body).unwrap()
    }
    let result = |name: &str| -> RunResult { serde_json::from_value(recorded(name)).unwrap() };
    for (set, until, ends) in [
        ("limit", NOW + HOUR, 1_900_000_300_000),
        ("unsynced", NOW + 5 * MINUTE, NOW + 5 * MINUTE),
    ] {
        let refusal = recorded(&format!("{set}.session.send.refusal"));
        let mut refused = ClientError::refused(refusal["code"].as_str().unwrap(), "refused");
        refused.detail = Some(refusal["detail"].clone());
        let given_back: SendReply =
            serde_json::from_value(recorded(&format!("{set}.queued.session.send_status"))).unwrap();
        let mut started = result(&format!("{set}.started.run.result"));
        started.run_id = "r1".into();
        for (case, send, ended) in [
            ("refused", Some(Err(refused)), None),
            (
                "queued",
                Some(Ok(given_back)),
                Some(result(&format!("{set}.queued.run.result"))),
            ),
            ("started", None, Some(started)),
        ] {
            let client = runner(ended.unwrap_or_else(|| ended_at(NOW + 2 * HOUR)));
            client.send_answers.lock().unwrap().extend(send);
            let result = TEST_NOW_MS
                .scope(NOW, run(&client, None, &account_wait_send_tests::job()))
                .await;
            // Only the run that had begun was paid for its step.
            let wait = match (case, result) {
                ("started", Err(SummaryError::PaidThenWait { wait, .. })) => wait,
                ("refused" | "queued", Err(SummaryError::AccountWait(wait))) => wait,
                (_, result) => panic!("{set} {case}: no wait: {result:?}"),
            };
            assert_eq!(wait.until_ms, until, "{set} {case}");
            assert_eq!(wait.spend_limit().unwrap().ends_ms, ends, "{set} {case}");
        }
    }
}

/// The receipt alone says that a limit was reached. Which one stays unknown
/// when the run's error can't be read, or is about something else.
#[tokio::test(start_paused = true)]
async fn an_undelivered_send_without_the_limits_detail_is_tried_again_after_an_hour() {
    let mut other = ended_at(NOW + 9 * HOUR);
    other.error.as_mut().unwrap().provider_code = "provider_error".into();
    for client in [
        runner(other),
        Runner {
            result_refusal: Some(ClientError::new("unreadable")),
            ..runner(ended_at(NOW + 9 * HOUR))
        },
    ] {
        *client.send_answers.lock().unwrap() = VecDeque::from([Ok(never_delivered())]);
        let result = TEST_NOW_MS
            .scope(NOW, run(&client, None, &account_wait_send_tests::job()))
            .await;
        let Err(SummaryError::AccountWait(wait)) = result else {
            panic!("no wait: {result:?}");
        };
        assert_eq!(wait.until_ms, NOW + HOUR);
        assert_eq!(wait.spend_limit().unwrap().ends_ms, NOW + HOUR);
    }
}
