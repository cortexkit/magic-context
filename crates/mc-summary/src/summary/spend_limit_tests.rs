//! A run the runner starts paused because a spending limit is reached.

use super::super::never_ran_tests::{child, completed, direct_model};
use super::*;
use crate::summary::account_wait::{SpendHold, WorkKey, TEST_NOW_MS};
use crate::summary::spend_limit_fixture::{paused, refused, stopped_step_at_limit};
use cortexkit_role_budget::RefuseReason;
use cortexkit_role_llm_runner::run::RunStatus;

const NOW: i64 = SAME_SEND_WAIT_NOW;
const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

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
                totals_unsynced: false,
                covered_fallback: false,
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
            totals_unsynced: true,
            covered_fallback: false,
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
async fn unknown_status_at_the_read_deadline_is_a_lost_run() {
    let client = Runner {
        result_refusal: Some(ClientError::new("result temporarily unavailable")),
        status: Some(RunStatus::new("unknown")),
        ..Runner::ended(completed("unused"))
    };

    assert!(
        matches!(sent(&client).await, Err(SummaryError::OutcomeUnknown(_))),
        "an explicit unknown status must not be handled as a timeout"
    );
    assert_eq!(*client.status_ids.lock().unwrap(), [Some("r1".into())]);
    assert!(client.cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_unknown_result_after_cancel_finds_no_run_is_lost() {
    let client = Runner {
        results: Mutex::new(VecDeque::from([
            paused(NOW + HOUR, None),
            RunResult::new("r1", "unknown"),
        ])),
        cancel_finds_no_run: true,
        ..Runner::ended(completed("unused"))
    };

    assert!(
        matches!(sent(&client).await, Err(SummaryError::OutcomeUnknown(_))),
        "the last read must not turn a lost run into an uncertain cancellation"
    );
    assert_eq!(client.cancel_calls.lock().unwrap().len(), 1);
    assert_eq!(*client.reads.lock().unwrap(), 2);
}

#[tokio::test(start_paused = true)]
async fn an_unknown_result_after_stop_finds_a_finished_run_is_lost() {
    use crate::stop_session::{Kind, Sessions};
    use std::sync::Arc;

    let client = Runner {
        status: Some(RunStatus::new(states::COMPLETED)),
        result_after_status: Mutex::new(Some(RunResult::new("r1", "unknown"))),
        result_delay: Duration::from_secs(1),
        ..Runner::ended(completed("unused"))
    };
    let sessions = Arc::new(Sessions::default());
    let owner = child().session;
    let (result, _) = tokio::join!(
        sessions.track(&owner, Kind::Summary, None, sent(&client)),
        async {
            // Stop during the first result read. Status answers before the
            // final result read, and says there is nothing to cancel.
            tokio::time::sleep(Duration::from_millis(1)).await;
            sessions.stop(owner.clone(), "stop".into()).await
        },
    );

    assert!(
        matches!(result, Err(SummaryError::OutcomeUnknown(_))),
        "the run disappeared between its completed status and the final read"
    );
    assert_eq!(*client.status_ids.lock().unwrap(), [Some("r1".into())]);
    assert_eq!(*client.polled_ids.lock().unwrap(), ["r1", "r1"]);
    assert!(client.cancel_calls.lock().unwrap().is_empty());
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

fn covered_summary(
    answers: Vec<account_wait_send_tests::Answer>,
) -> account_wait_send_tests::Client {
    let mut client = account_wait_send_tests::Client::new(*answers.last().unwrap());
    client.scripted_answers = answers;
    client.covered_router = true;
    client.covered_runner = true;
    client
}

async fn run_on_clock<C: RunnerClient + Router>(client: &C) -> Result<bool, SummaryError> {
    TEST_NOW_MS
        .scope(NOW, run(client, None, &account_wait_send_tests::job()))
        .await
        .map(|summary| summary.is_some())
}

fn no_covered_model(
    client: account_wait_send_tests::Client,
    after: usize,
) -> account_wait_send_tests::Client {
    client.with_route_refusal_after(
        after,
        routing::RouteError {
            code: "no_route".into(),
            message: "only another paid key has room".into(),
            detail: Some(
                serde_json::json!({"reason": "quota_or_cooldown", "reset_at_ms": NOW + MINUTE}),
            ),
        },
    )
}

async fn try_with_store(
    client: &account_wait_send_tests::Client,
    db: &ContextDb,
    job: &Request,
    at: i64,
) -> Result<bool, SummaryError> {
    TEST_NOW_MS
        .scope(at, run(client, Some(db), job))
        .await
        .map(|summary| summary.is_some())
}

fn selected_costs(client: &account_wait_send_tests::Client) -> Vec<Option<&'static str>> {
    client
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.cost.map(|cost| cost.as_str()))
        .collect()
}

fn key_room(reset: i64, room: u64) -> mc_ports::spend::limit_status::Status {
    let period = serde_json::json!({
        "resets_at_ms": reset, "limit_nanos": 100, "priced_nanos": 100 - room,
        "held_nanos": 0, "estimated_nanos": 0, "reached": true,
    });
    mc_ports::spend::limit_status::Status::Reply(serde_json::json!({
        "overall": {"day": period}, "sign_in": {"test-key": {"day": period}},
    }))
}

#[tokio::test(start_paused = true)]
async fn exhausted_key_keeps_other_paid_keys_out_across_quota_reset_and_restart() {
    use account_wait_send_tests::Answer;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let job = account_wait_send_tests::job();
    let key = WorkKey::summary(&job.session.harness, &job.session.session);
    let reset = NOW + 9 * HOUR;
    {
        let db = ContextDb::create_for_tests(&path).unwrap();
        let client = no_covered_model(
            covered_summary(vec![Answer::RefuseKeySpend { reset, room: 10 }]),
            1,
        );
        let Err(SummaryError::AccountWait(wait)) = try_with_store(&client, &db, &job, NOW).await
        else {
            panic!("expected a spending wait");
        };
        assert_eq!(wait.until_ms, NOW + MINUTE);
        assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
        assert_eq!(selected_costs(&client), [None, Some("nothing_extra")]);
        assert_eq!(key.get(&db).unwrap().unwrap().limit.room_nanos, 10);
    }
    for (at, questions) in [(NOW + MINUTE, 1), (NOW + HOUR, 0), (NOW + HOUR + MINUTE, 1)] {
        let db = ContextDb::open(&path).unwrap();
        let client = no_covered_model(covered_summary(vec![Answer::Completed]), 0);
        // The first question gets no answer. The third gets the same room, which
        // could not fund the refused request even though it was not zero.
        if at > NOW + HOUR {
            *client.spend_status.lock().unwrap() = Some(key_room(reset, 10));
        }
        let Err(SummaryError::AccountWait(wait)) = try_with_store(&client, &db, &job, at).await
        else {
            panic!("expected a spending wait");
        };
        // The person is shown when the limit starts anew, not the next try.
        assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
        assert_eq!(selected_costs(&client), [Some("nothing_extra")]);
        assert_eq!(*client.sends.lock().unwrap(), 0);
        assert_eq!(*client.spend_status_calls.lock().unwrap(), questions);
    }
    let db = ContextDb::open(&path).unwrap();
    let client = covered_summary(vec![Answer::Completed]);
    assert_eq!(
        try_with_store(&client, &db, &job, NOW + 2 * HOUR).await,
        Ok(true)
    );
    assert_eq!(selected_costs(&client), [Some("nothing_extra")]);
    assert!(
        key.get(&db).unwrap().is_none(),
        "a completed summary clears its limit"
    );
}

#[tokio::test(start_paused = true)]
async fn manual_spend_check_inside_the_hour_uses_new_room_and_saves_the_next_refusal() {
    use account_wait_send_tests::Answer;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let mut job = account_wait_send_tests::job();
    let key = WorkKey::summary(&job.session.harness, &job.session.session);
    let reset = NOW + 9 * HOUR;
    let client = no_covered_model(
        covered_summary(vec![Answer::RefuseKeySpend { reset, room: 10 }]),
        1,
    );
    assert!(try_with_store(&client, &db, &job, NOW).await.is_err());
    let held = no_covered_model(covered_summary(vec![Answer::Completed]), 0);
    *held.spend_status.lock().unwrap() = Some(key_room(reset, 10));
    assert!(try_with_store(&held, &db, &job, NOW + MINUTE)
        .await
        .is_err());

    job.ask_spend_limit_now = true;
    let client = no_covered_model(
        covered_summary(vec![Answer::RefuseKeySpend { reset, room: 20 }]),
        1,
    );
    *client.spend_status.lock().unwrap() = Some(key_room(reset, 20));
    assert!(try_with_store(&client, &db, &job, NOW + 2 * MINUTE)
        .await
        .is_err());
    assert_eq!(*client.spend_status_calls.lock().unwrap(), 1);
    assert_eq!(selected_costs(&client), [None, Some("nothing_extra")]);
    assert_eq!(key.get(&db).unwrap().unwrap().limit.room_nanos, 20);
    let sent = client.sent.lock().unwrap();
    assert_eq!(
        serde_json::to_value(&sent[0].1).unwrap()["on_spend_limit"],
        "refuse"
    );
}

#[tokio::test(start_paused = true)]
async fn restarting_only_treats_a_readable_missing_declaration_as_ordinary_routing() {
    use account_wait_send_tests::Answer;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let job = account_wait_send_tests::job();
    let key = WorkKey::summary(&job.session.harness, &job.session.session);
    let reset = NOW + 9 * HOUR;
    let client = no_covered_model(
        covered_summary(vec![Answer::RefuseKeySpend { reset, room: 10 }]),
        1,
    );
    assert!(try_with_store(&client, &db, &job, NOW).await.is_err());
    let mut client = covered_summary(vec![Answer::Completed]);
    client.spend_discovery_fails = true;
    assert!(matches!(
        try_with_store(&client, &db, &job, NOW + MINUTE).await,
        Err(SummaryError::AccountWait(_))
    ));
    assert!(selected_costs(&client).is_empty());
    assert!(key.get(&db).unwrap().is_some());
    client.spend_discovery_fails = false;
    client.covered_runner = false;
    assert_eq!(
        try_with_store(&client, &db, &job, NOW + 2 * MINUTE).await,
        Ok(true)
    );
    assert_eq!(selected_costs(&client), [None]);
}

#[tokio::test(start_paused = true)]
async fn a_restriction_that_cannot_be_saved_waits_instead_of_being_lost() {
    use account_wait_send_tests::Answer;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    db.with_connection(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER no_restriction BEFORE INSERT ON context_store_meta
             WHEN NEW.key GLOB 'ck_mc_spend_restriction:*'
             BEGIN SELECT RAISE(FAIL, 'the test refuses this write'); END;",
        )
    })
    .unwrap();
    let job = account_wait_send_tests::job();
    let reset = NOW + 9 * HOUR;
    let client = covered_summary(vec![
        Answer::RefuseKeySpend { reset, room: 10 },
        Answer::Completed,
    ]);
    let Err(SummaryError::AccountWait(wait)) = try_with_store(&client, &db, &job, NOW).await else {
        panic!("expected a spending wait");
    };
    assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
    assert_eq!(selected_costs(&client), [None]);
}

#[tokio::test(start_paused = true)]
async fn no_record_is_written_before_capabilities_allow_a_covered_selection() {
    use account_wait_send_tests::Answer;
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let job = account_wait_send_tests::job();
    let key = WorkKey::summary(&job.session.harness, &job.session.session);
    let reset = NOW + 9 * HOUR;
    let mut client = covered_summary(vec![
        Answer::RefuseKeySpend { reset, room: 10 },
        Answer::Completed,
    ]);
    client.spend_discovery_fails = true;
    let Err(SummaryError::AccountWait(wait)) = try_with_store(&client, &db, &job, NOW).await else {
        panic!("the first refusal must wait when discovery gives no answer");
    };
    assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
    assert_eq!(selected_costs(&client), [None]);
    assert!(key.get(&db).unwrap().is_none());

    let mut client = no_covered_model(
        covered_summary(vec![Answer::RefuseKeySpend { reset, room: 10 }]),
        1,
    );
    client.covered_router = false;
    assert!(try_with_store(&client, &db, &job, NOW + HOUR)
        .await
        .is_err());
    assert_eq!(selected_costs(&client), [None, None]);
    assert!(key.get(&db).unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn the_saved_spending_limit_reset_or_a_definitely_absent_tracker_reopens_paid_routing() {
    use account_wait_send_tests::Answer;
    for (tracker_absent, after, requests) in [(false, 9 * HOUR, 0), (true, HOUR, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let job = account_wait_send_tests::job();
        let reset = NOW + 9 * HOUR;
        let client = no_covered_model(
            covered_summary(vec![Answer::RefuseKeySpend { reset, room: 10 }]),
            1,
        );
        assert!(try_with_store(&client, &db, &job, NOW).await.is_err());
        let client = covered_summary(vec![Answer::Completed]);
        if tracker_absent {
            *client.spend_status.lock().unwrap() =
                Some(mc_ports::spend::limit_status::Status::TrackerAbsent);
        }
        assert_eq!(
            try_with_store(&client, &db, &job, NOW + after).await,
            Ok(true)
        );
        assert_eq!(selected_costs(&client), [None]);
        assert_eq!(*client.spend_status_calls.lock().unwrap(), requests);
        assert!(WorkKey::summary(&job.session.harness, &job.session.session)
            .get(&db)
            .unwrap()
            .is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn cost_restriction_requires_both_declared_groups() {
    use account_wait_send_tests::Answer;
    for (router, runner) in [(false, true), (true, false), (true, true)] {
        let mut client = covered_summary(vec![Answer::RefuseSpend(NOW + HOUR), Answer::Completed]);
        client.covered_router = router;
        client.covered_runner = runner;
        assert_eq!(run_on_clock(&client).await, Ok(true));
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].cost.is_none());
        assert_eq!(
            requests[1].cost.as_ref().map(|cost| cost.as_str()),
            (router && runner).then_some("nothing_extra"),
        );
        let sent = client.sent.lock().unwrap();
        let first = serde_json::to_value(&sent[0].1).unwrap();
        assert_eq!(first["on_spend_limit"].as_str(), runner.then_some("refuse"));
    }
}

#[tokio::test(start_paused = true)]
async fn cost_restriction_reopens_only_limited_routes_and_stays_for_later_selects() {
    use account_wait_send_tests::Answer;
    let client = covered_summary(vec![
        Answer::InvalidSummary,
        Answer::RefuseSpend(NOW + HOUR),
        Answer::InvalidSummary,
        Answer::Completed,
    ]);
    assert_eq!(run_on_clock(&client).await, Ok(true));
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[1].cost.is_none());
    for (request, excluded) in [
        (&requests[2], vec!["test/model-1"]),
        (&requests[3], vec!["test/model-1", "test/model-3"]),
    ] {
        assert_eq!(
            request.cost.as_ref().map(|cost| cost.as_str()),
            Some("nothing_extra")
        );
        assert_eq!(request.exclude.as_ref().unwrap(), &excluded);
    }
}

#[tokio::test(start_paused = true)]
async fn a_cost_answer_without_the_echo_is_cancelled_without_a_send_or_retry() {
    use account_wait_send_tests::Answer;
    let mut client = Runner::ended(completed("unused"));
    client.base = covered_summary(vec![Answer::Completed]);
    client.base.echo_cost = false;
    client
        .send_answers
        .get_mut()
        .unwrap()
        .push_back(Err(refused(NOW + HOUR)));
    let Err(SummaryError::AccountWait(wait)) = run_on_clock(&client).await else {
        panic!("expected the spending limit to hold");
    };
    assert_eq!(wait.code, "spend_limit");
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.selects.lock().unwrap(), 2);
    assert_eq!(
        *client.reports.lock().unwrap(),
        [Outcome::Cancelled, Outcome::Cancelled]
    );
    let reports = client.report_bytes.lock().unwrap();
    let unused: Value = serde_json::from_str(&reports[1]).unwrap();
    assert_eq!(unused["decision_id"], "decision-2");
}

#[tokio::test(start_paused = true)]
async fn only_an_exhausted_sign_in_limit_restricts_cost() {
    use account_wait_send_tests::Answer;
    for exhausted in [false, true] {
        let mut client = Runner::ended(completed("unused"));
        client.base = covered_summary(vec![Answer::Completed]);
        let mut refusal = refused(NOW + HOUR);
        let detail = refusal.detail.as_mut().unwrap();
        detail["limit"]["scope"] = "sign_in".into();
        detail["limit"]["id"] = "test-key".into();
        if exhausted {
            detail["keys_exhausted"] = true.into();
        }
        client
            .send_answers
            .get_mut()
            .unwrap()
            .push_back(Err(refusal));
        // The base client records the second request before refusing it.
        client.base = client.base.with_route_refusal_after(
            1,
            routing::RouteError {
                code: "no_route".into(),
                message: "no model".into(),
                detail: None,
            },
        );
        assert!(run_on_clock(&client).await.is_err());
        let requests = client.base.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].cost.as_ref().map(|cost| cost.as_str()),
            exhausted.then_some("nothing_extra")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn project_and_fonso_limits_but_not_unknown_scopes_restrict_cost() {
    use account_wait_send_tests::Answer;
    let reset = NOW + 9 * HOUR;
    for (scope, is_covered) in [("project", true), ("alfonso", true), ("new_scope", false)] {
        let mut client = runner(completed("unused"));
        client.refuses_at_limit = true;
        client.selection_limit = usize::MAX;
        client.base = covered_summary(vec![Answer::Completed]).with_route_refusal_after(
            1,
            routing::RouteError {
                code: "no_route".into(),
                message: "no alternate model".into(),
                detail: None,
            },
        );
        let mut refusal = refused(reset);
        let detail = refusal.detail.as_mut().unwrap();
        detail["limit"]["scope"] = scope.into();
        detail["limit"]["id"] = "test-limit".into();
        client
            .send_answers
            .get_mut()
            .unwrap()
            .push_back(Err(refusal));
        let Err(SummaryError::AccountWait(wait)) = run_on_clock(&client).await else {
            panic!("expected a spending hold for {scope}");
        };
        let requests = client.base.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].cost.map(|cost| cost.as_str()),
            is_covered.then_some("nothing_extra"),
            "{scope}"
        );
        assert_eq!(wait.code, "spend_limit");
        assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_proven_unused_summary_run_can_switch_after_a_terminal_limit() {
    use account_wait_send_tests::Answer;
    use cortexkit_role_llm_runner::usage::RunUsage;
    let reset = NOW + 9 * HOUR;
    let with_usage = |usage| {
        let mut result = ended_at(reset);
        result.usage = Some(usage);
        result
    };
    let mut completed_step = RunUsage::new();
    completed_step.steps = 1;
    completed_step.input_tokens = Some(500);
    for (case, result, eligible, paid) in [
        (
            "complete zero count",
            with_usage(RunUsage::new()),
            true,
            false,
        ),
        ("absent step count", ended_at(reset), false, false),
        ("completed step", with_usage(completed_step), false, true),
        (
            "tokens from a stopped step",
            stopped_step_at_limit(reset),
            false,
            true,
        ),
    ] {
        let mut client = Runner::ended(result);
        client.refuses_at_limit = true;
        client.base = covered_summary(vec![Answer::Completed]).with_route_refusal_after(
            1,
            routing::RouteError {
                code: "no_route".into(),
                message: "no alternate model".into(),
                detail: None,
            },
        );
        let wait = match run_on_clock(&client).await {
            Err(SummaryError::AccountWait(wait)) if !paid => wait,
            Err(SummaryError::PaidThenWait { wait, .. }) if paid => wait,
            other => panic!("expected a spending hold for {case}, got {other:?}"),
        };
        assert_eq!(wait.code, "spend_limit", "{case}");
        let requests = client.base.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "{case}");
        assert_eq!(
            requests[1].cost.map(|cost| cost.as_str()),
            eligible.then_some("nothing_extra"),
            "{case}"
        );
        assert_eq!(*client.sends.lock().unwrap(), 1, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_paid_failure_does_not_hide_the_limit_when_summary_selects_run_out() {
    use account_wait_send_tests::Answer;
    use cortexkit_role_llm_runner::usage::RunUsage;
    let reset = NOW + 9 * HOUR;
    let mut failed = RunResult::new("r1", states::ERROR).with_error(RunError::new(
        "permanent",
        "first model failed",
        "request_invalid",
    ));
    let mut usage = RunUsage::new();
    usage.steps = 1;
    usage.input_tokens = Some(100);
    failed.usage = Some(usage);
    let mut client = Runner::ended(failed);
    client.refuses_at_limit = true;
    client.base = covered_summary(vec![Answer::Completed]);
    let sends = client.send_answers.get_mut().unwrap();
    sends.push_back(Ok(SendReply::new(states::ACTIVE).with_run_id("r1")));
    sends.extend((0..1 + MAX_FALLBACKS).map(|_| Err(refused(reset))));
    let result = run_on_clock(&client).await;
    let Err(SummaryError::PaidThenWait { wait, .. }) = result else {
        panic!("expected the limit after exhausting selects, got {result:?}");
    };
    assert_eq!(wait.code, "spend_limit");
    assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
    let requests = client.base.requests.lock().unwrap();
    assert_eq!(requests.len(), 2 + MAX_FALLBACKS);
    assert!(requests[1].cost.is_none());
    assert!(requests[2..]
        .iter()
        .all(|request| request.cost == Some(routing::NOTHING_EXTRA)));
    assert!(client.send_answers.lock().unwrap().is_empty());
    let first: Value = serde_json::from_str(&client.report_bytes.lock().unwrap()[0]).unwrap();
    assert_eq!(first["outcome"], "failed");
    assert_eq!(first["usage"]["input_tokens"], 100);
}

#[tokio::test(start_paused = true)]
async fn no_covered_route_keeps_the_limit_and_honors_an_earlier_routing_reset() {
    use account_wait_send_tests::Answer;
    let limit_end = NOW + 9 * HOUR;
    for (code, reason, reset) in [
        ("no_route", "none_without_extra_cost", None),
        ("pin_unavailable", "costs_extra", None),
        ("no_route", "concurrency_full", Some(NOW + 20 * MINUTE)),
        ("no_route", "accounts_blocked", Some(NOW + 3 * HOUR)),
    ] {
        let client = covered_summary(vec![Answer::RefuseSpend(limit_end)])
            .with_route_refusal_after(
                1,
                routing::RouteError {
                    code: code.into(),
                    message: "no covered model".into(),
                    detail: Some(serde_json::json!({"reason": reason, "reset_at_ms": reset})),
                },
            );
        let Err(SummaryError::AccountWait(wait)) = run_on_clock(&client).await else {
            panic!("expected the spending limit to hold after {reason}");
        };
        assert_eq!(wait.code, "spend_limit");
        assert_eq!(wait.spend_limit().unwrap().ends_ms, limit_end);
        assert_eq!(wait.until_ms, reset.unwrap_or(i64::MAX).min(NOW + HOUR));
        assert_eq!(*client.sends.lock().unwrap(), 1);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].cost.as_ref().map(|cost| cost.as_str()),
            Some("nothing_extra")
        );
    }
}

#[tokio::test(start_paused = true)]
async fn paid_and_unsynced_summary_limits_do_not_start_a_restricted_fallback() {
    use account_wait_send_tests::Answer;
    let reset = NOW + 9 * HOUR;
    let mut ran = ended_at(reset);
    let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
    usage.steps = 1;
    usage.input_tokens = Some(8_000);
    ran.usage = Some(usage);
    let mut unreadable = refused(reset);
    unreadable.detail.as_mut().unwrap()["limit"]["reason"] = "totals_unsynced".into();
    for (result, refusal) in [(ran, None), (ended_at(reset), Some(unreadable))] {
        let mut client = Runner::ended(result);
        client.base = covered_summary(vec![Answer::Completed]).with_route_refusal_after(
            1,
            routing::RouteError {
                code: "no_route".into(),
                message: "no other model".into(),
                detail: None,
            },
        );
        client
            .send_answers
            .get_mut()
            .unwrap()
            .extend(refusal.map(Err));
        assert!(run_on_clock(&client).await.is_err());
        let requests = client.base.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.cost.is_none()));
        assert_eq!(requests[1].exclude.as_ref().unwrap(), &["test/model-1"]);
    }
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
            env!("MC_MODULE_MANIFEST_DIR")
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
            env!("MC_MODULE_MANIFEST_DIR")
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

/// AI Model Routing's own answers to a request that may cost nothing extra: a
/// covered model is used, and "there is none" waits for the limit instead of
/// moving to a model that is paid for by use.
#[tokio::test(start_paused = true)]
async fn routings_recorded_answers_without_extra_cost_are_read() {
    use account_wait_send_tests::Answer;
    let path = concat!(
        env!("MC_MODULE_MANIFEST_DIR"),
        "/testdata/striatum-route-nothing-extra-v1/nothing_extra_frames.json"
    );
    let recorded: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let frame = |case: &str| {
        recorded["frames"]
            .as_array()
            .unwrap()
            .iter()
            .find(|frame| frame["case"] == case)
            .unwrap_or_else(|| panic!("no frame {case}"))
    };

    let chosen: cortexkit_role_routing::select::SelectAnswer =
        serde_json::from_value(frame("select")["reply"]["result"].clone()).unwrap();
    assert_eq!(
        chosen.cost.as_deref(),
        Some(routing::NOTHING_EXTRA.as_str())
    );
    assert_eq!(chosen.route.provider, "example-subscription");
    assert_eq!(
        (chosen.context_window, chosen.max_output_tokens),
        (100_000, 8_000)
    );

    let refusal = &frame("no_route")["reply"];
    let reset = NOW + 9 * HOUR;
    let mut client = runner(completed("unused"));
    client.refuses_at_limit = true;
    client.selection_limit = usize::MAX;
    client.base = covered_summary(vec![Answer::Completed]).with_route_refusal_after(
        1,
        routing::RouteError {
            code: refusal["code"].as_str().unwrap().to_owned(),
            message: refusal["message"].as_str().unwrap().to_owned(),
            detail: Some(refusal["detail"].clone()),
        },
    );
    client
        .send_answers
        .get_mut()
        .unwrap()
        .push_back(Err(refused(reset)));
    let Err(SummaryError::AccountWait(wait)) = run_on_clock(&client).await else {
        panic!("expected a spending hold");
    };
    assert_eq!(wait.code, "spend_limit");
    assert_eq!(wait.spend_limit().unwrap().ends_ms, reset);
    let requests = client.base.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.cost.map(|cost| cost.as_str()))
            .collect::<Vec<_>>(),
        [None, Some("nothing_extra")]
    );
}
