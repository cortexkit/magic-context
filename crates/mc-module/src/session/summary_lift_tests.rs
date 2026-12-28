use super::*;
use crate::routing::RouteError;
use crate::summary::drain;

#[path = "summary_stop_cause_tests.rs"]
mod stop_cause_tests;

#[tokio::test(start_paused = true)]
async fn stop_session_summary_deadline_fields_are_pinned_without_a_stop() {
    use crate::summary::run::never_ran_tests::{active, Client as ChildRunner};
    use cortexkit_role_llm_runner::run::{states, RunResult};
    use std::sync::Arc;

    for tracked in [false, true] {
        let capture = crate::test_log::capture();
        let (mut session, client, settings) = turn();
        session.floor_lifted_for = Some("previous-prompt".into());
        let request = start_lift(&mut session, &settings);
        let spent = session.drain.spent;
        let mut runner =
            ChildRunner::new(vec![active()], vec![RunResult::new("run", states::ACTIVE)])
                .with_entries(session.index.entries().to_vec());
        runner.confirms_cancel = true;
        let before = tokio::time::Instant::now();
        let work = run::run(&runner, None, &request);
        let result = if tracked {
            Arc::new(crate::stop_session::Sessions::default())
                .track(
                    &request.session,
                    crate::stop_session::Kind::Summary,
                    None,
                    work,
                )
                .await
        } else {
            work.await
        };
        assert_eq!(before.elapsed().as_millis(), 1_200_000);
        let expected = {
            let sends = runner.sends.lock().unwrap();
            assert_eq!(sends.len(), 1);
            format!(
                "the run did not finish in time (child {})",
                sends[0].0.session.session
            )
        };
        assert_eq!(runner.reads.lock().unwrap().len(), 2401);
        assert_eq!(*runner.cancels.lock().unwrap(), ["run"]);
        assert!(matches!(&result, Err(run::SummaryError::Failed(error)) if error == &expected));
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        assert_eq!(session.app.failures, 1);
        assert_eq!(session.app.failures_since_success, 1);
        assert_eq!(session.app.last_error.as_deref(), Some(expected.as_str()));
        assert_eq!(session.app.last_error_at_ms, Some(session.clock()));
        assert_eq!(session.drain.failure_at, session.clock());
        assert_eq!(session.drain.spent, spent);
        assert_eq!(session.floor_lifted_for.as_deref(), Some("previous-prompt"));
        assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
        assert!(!session.summarizing);
        expire_drain_window(&mut session);
        assert!(session.decide_notice(&settings).summary.is_some());
        let log = capture.text();
        assert!(log.contains("a child run no longer has a reader; cancelled it"));
        assert!(log.contains("ck-mc: session: summary failed") && log.contains(&expected));
    }
}

fn turn() -> (Session, Client, Settings) {
    let mut entries = long_turn_history();
    for entry in &mut entries {
        entry.written_at += drain::WINDOW_MS as u64;
    }
    let (session, client, mut settings) = head(entries.clone());
    *client.entries.lock().unwrap() = entries;
    settings.memory_enabled = false;
    (session, client, settings)
}

fn arm_lift(session: &mut Session, settings: &Settings) {
    let pass = session.decide_notice(settings);
    assert!(pass.summary.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    assert!(
        !pass.rebuild,
        "the first mark holds work for the next notice"
    );
}

fn start_lift(session: &mut Session, settings: &Settings) -> run::Request {
    arm_lift(session, settings);
    let request = session.decide_notice(settings).summary.expect("lifted run");
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));
    assert!(session.floor_pending_for.is_none());
    assert_eq!(request.from, 1);
    assert!(request.until > 2, "the run reads past the prompt");
    request
}

fn expire_drain_window(session: &mut Session) {
    session.drain.window_started_at = session.clock() - drain::WINDOW_MS;
}

fn assert_same_range(first: &run::Request, later: &run::Request) {
    assert_eq!((later.from, later.until), (first.from, first.until));
}

fn add_step(session: &mut Session, advance_ms: u64) {
    let ordinal = session.index.entries().last().unwrap().ordinal + 1;
    let mut step = entry(
        ordinal,
        Role::Assistant,
        "more work on the same task".into(),
    );
    step.written_at = session.clock() as u64 + advance_ms;
    session.index.extend([step]);
}

async fn fail_lift(session: &mut Session, client: &Client, settings: &Settings) {
    session
        .summary_finished(
            client,
            settings,
            Err(run::SummaryError::Failed("failed".into())),
            now_ms(),
        )
        .await;
}

#[tokio::test]
async fn a_failed_summary_restores_the_lift_for_the_same_range() {
    let (mut session, client, settings) = turn();
    session.floor_lifted_for = Some("previous-prompt".into());
    let first = start_lift(&mut session, &settings);
    let spent = session.drain.spent;
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::Failed("summarizer failed".into())),
            now_ms(),
        )
        .await;
    assert_eq!(session.app.failures, 1);
    assert_eq!(session.drain.failure_at, session.clock());
    assert_eq!(session.drain.spent, spent);
    assert_eq!(session.floor_lifted_for.as_deref(), Some("previous-prompt"));
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));

    expire_drain_window(&mut session);
    let retry = session.decide_notice(&settings).summary.expect("retry");
    assert_same_range(&first, &retry);
}

#[tokio::test(start_paused = true)]
async fn stop_session_summary_leaves_the_deadline_allowance_and_next_eligible_pass() {
    use crate::stop_session::{Kind, Sessions};
    use crate::summary::run::never_ran_tests::{active, Client as ChildRunner};
    use cortexkit_role_llm_runner::run::{states, RunResult};
    use std::sync::Arc;

    for stop in [false, true] {
        let (mut session, client, settings) = turn();
        session.floor_lifted_for = Some("previous-prompt".into());
        let request = start_lift(&mut session, &settings);
        let spent = session.drain.spent;
        let mut runner =
            ChildRunner::new(vec![active()], vec![RunResult::new("run", states::ACTIVE)])
                .with_entries(session.index.entries().to_vec());
        runner.confirms_cancel = true;
        let runner = Arc::new(runner);
        let sessions = Arc::new(Sessions::default());
        let mut work = tokio::spawn({
            let (runner, sessions, request) = (runner.clone(), sessions.clone(), request.clone());
            async move {
                sessions
                    .track(
                        &request.session,
                        Kind::Summary,
                        None,
                        run::run(runner.as_ref(), None, &request),
                    )
                    .await
            }
        });
        if stop {
            tokio::select! {
                () = runner.read_started.notified() => {},
                result = &mut work => panic!("the summary returned {result:?} without running a model"),
            }
            assert_eq!(
                sessions
                    .stop(request.session.clone(), "stop-summary".into())
                    .await
                    .items[0]
                    .outcome,
                "stopped"
            );
        }
        let result = work.await.unwrap();
        match (&result, stop) {
            (Err(run::SummaryError::SessionStopped(error)), true)
                if matches!(error.as_ref(), run::SummaryError::Failed(_)) => {}
            (Err(run::SummaryError::Failed(_)), false) => {}
            _ => panic!("unexpected summary result: {result:?}"),
        }
        assert_eq!(*runner.cancels.lock().unwrap(), ["run"]);
        assert_eq!(
            runner.sends.lock().unwrap().len(),
            1,
            "no fallback model run follows the deadline or stop"
        );
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        assert_eq!(session.app.failures, u64::from(!stop));
        assert_eq!(session.app.failures_since_success, u64::from(!stop));
        assert_eq!(session.app.last_error_at_ms.is_some(), !stop);
        assert_eq!(session.app.last_error.is_some(), !stop);
        assert_eq!(session.drain.failure_at, session.clock());
        assert_eq!(session.drain.spent, spent);
        assert_eq!(session.floor_lifted_for.as_deref(), Some("previous-prompt"));
        assert_eq!(session.floor_pending_for, Some((1, "m1".into())));

        expire_drain_window(&mut session);
        let retry = session
            .decide_notice(&settings)
            .summary
            .expect("the next eligible pass can summarize");
        assert_same_range(&request, &retry);
    }
}

const NOT_READY: &str = "routing_not_ready";
const NOT_READY_MESSAGE: &str = "waiting for the daemon's settings view; retry shortly";

fn not_ready(retry_after_ms: u64) -> RouteError {
    RouteError {
        code: NOT_READY.into(),
        message: NOT_READY_MESSAGE.into(),
        detail: Some(json!({"retryable": true, "retry_after_ms": retry_after_ms})),
    }
}

fn routing_still_starting(session: &Session, retry_after_ms: u64) -> SendClient {
    SendClient::new(Answer::Completed)
        .with_entries(session.index.entries().to_vec())
        .with_route_refusal_after(0, not_ready(retry_after_ms))
}

async fn routing_refusal(detail: Option<serde_json::Value>, message: &str, wait_ms: i64) {
    refused_by_routing(
        RouteError {
            code: NOT_READY.into(),
            message: message.into(),
            detail,
        },
        wait_ms,
    )
    .await;
}

async fn refused_by_routing(refusal: RouteError, wait_ms: i64) {
    let (mut session, client, settings) = turn();
    let first = start_lift(&mut session, &settings);
    assert!(session.drain.spent > 0);
    let routing = SendClient::new(Answer::Completed)
        .with_entries(session.index.entries().to_vec())
        .with_route_refusal_after(0, refusal.clone());
    let result = run::run(&routing, None, &first).await;
    assert_eq!(*routing.sends.lock().unwrap(), 0);
    assert_eq!(routing.requests.lock().unwrap().len(), 1);
    let Err(run::SummaryError::NeverRan(wait)) = &result else {
        panic!("routing refused before a send, but the result was {result:?}");
    };
    assert_eq!(wait.code, refusal.code);
    assert_eq!(wait.until_ms - wait.at_ms, wait_ms);
    assert_eq!(wait.send, SendKind::TurnOne);

    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert_eq!(session.drain.spent, 0);
    assert_eq!(session.drain.failure_at, 0);
    assert_eq!(session.app.failures, 0);
    assert!(session.floor_lifted_for.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    assert!(session.decide_notice(&settings).summary.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));

    wait_passes(&mut session);
    let retry = session.decide_notice(&settings).summary.expect("retry");
    assert_same_range(&first, &retry);
}

#[tokio::test]
async fn routing_not_ready_returns_the_lift_and_waits_for_the_hint() {
    routing_refusal(
        Some(json!({"retryable": true, "retry_after_ms": 1_000})),
        NOT_READY_MESSAGE,
        1_000,
    )
    .await;
    routing_refusal(
        Some(json!({"retryable": true, "retry_after_ms": 1_250})),
        "not yet ready",
        1_250,
    )
    .await;
}

#[tokio::test]
async fn routing_not_ready_without_a_hint_waits_one_second() {
    for detail in [None, Some(json!({}))] {
        routing_refusal(detail, NOT_READY_MESSAGE, 1_000).await;
    }
}

#[tokio::test]
async fn routing_not_ready_bounds_an_excessive_retry_hint() {
    routing_refusal(
        Some(json!({"retryable": true, "retry_after_ms": u64::MAX})),
        NOT_READY_MESSAGE,
        30_000,
    )
    .await;
}

/// Routing refuses by itself while the model list is withdrawn, before any
/// runner is asked. It says `withdrawn` or `unknown` and never names a time.
#[tokio::test]
async fn routing_without_a_trusted_model_list_returns_the_lift_and_waits_a_minute() {
    for detail in [
        Some(json!({"state": "withdrawn"})),
        Some(json!({"state": "unknown"})),
        None,
    ] {
        let refusal = RouteError {
            code: run::CATALOG_WITHDRAWN.into(),
            message: "the model list is not trusted now".into(),
            detail,
        };
        refused_by_routing(refusal, 60_000).await;
    }
}

#[tokio::test]
async fn another_routing_code_is_not_a_never_ran_outcome() {
    let (mut session, _, settings) = turn();
    let first = start_lift(&mut session, &settings);
    let routing = SendClient::new(Answer::Completed)
        .with_entries(session.index.entries().to_vec())
        .with_route_refusal_after(
            0,
            RouteError {
                code: "no_route".into(),
                message: NOT_READY_MESSAGE.into(),
                detail: Some(json!({"retryable": true, "retry_after_ms": 1_000})),
            },
        );
    assert!(matches!(
        run::run(&routing, None, &first).await,
        Err(run::SummaryError::Failed(error)) if error.starts_with("no_route:")
    ));
    assert_eq!(*routing.sends.lock().unwrap(), 0);
}

#[test]
fn routing_not_ready_honors_only_bounded_integer_hints() {
    for (hint, delay) in [
        (json!(0), 1_000),
        (json!(1), 1_000),
        (json!(999), 1_000),
        (json!(1_000), 1_000),
        (json!(1_500.5), 1_000),
        (json!("1500"), 1_000),
        (json!(u64::MAX), 30_000),
    ] {
        let error = RouteError {
            detail: Some(json!({"retry_after_ms": hint})),
            ..not_ready(0)
        };
        let wait = AccountWait::of_routing_unready(&error, SendKind::TurnOne, 100).unwrap();
        assert_eq!(wait.until_ms - wait.at_ms, delay, "hint: {hint}");
    }
}

#[tokio::test]
async fn a_zero_routing_hint_holds_back_to_back_notices() {
    crate::summary::account_wait::TEST_NOW_MS
        .scope(1_000, async {
            let (mut session, client, settings) = turn();
            let first = start_lift(&mut session, &settings);
            let runner = routing_still_starting(&session, 0);
            let mut due = Some(first);
            for _ in 0..5 {
                if let Some(request) = due {
                    let result = run::run(&runner, None, &request).await;
                    session
                        .summary_finished(&client, &settings, result, now_ms())
                        .await;
                }
                due = session.decide_notice(&settings).summary;
            }
            assert_eq!(runner.requests.lock().unwrap().len(), 1);
            assert_eq!(*runner.sends.lock().unwrap(), 0);
            assert!(due.is_none());
            assert_eq!(session.app.failures, 0);
        })
        .await;
}

#[tokio::test]
async fn consecutive_routing_refusals_double_to_the_ceiling_and_reset_on_another_outcome() {
    let (mut session, client, settings) = turn();
    let mut request = start_lift(&mut session, &settings);
    let runner = routing_still_starting(&session, 1_000);
    for expected in [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
        let result = run::run(&runner, None, &request).await;
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        let wait = &session.account_wait.as_ref().unwrap().refusal;
        assert_eq!(wait.until_ms - wait.at_ms, expected);
        wait_passes(&mut session);
        request = session
            .decide_notice(&settings)
            .summary
            .expect("due after the wait");
    }
    fail_lift(&mut session, &client, &settings).await;
    expire_drain_window(&mut session);
    let request = session
        .decide_notice(&settings)
        .summary
        .expect("retry after failure");
    let result = run::run(&runner, None, &request).await;
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    let wait = &session.account_wait.as_ref().unwrap().refusal;
    assert_eq!(wait.until_ms - wait.at_ms, 1_000);
    assert_eq!(session.app.failures, 1);
}

#[tokio::test]
async fn emergency_new_history_can_probe_an_account_but_not_routing_readiness() {
    for routing_wait in [true, false] {
        let (mut session, client, settings) = head(ready_history());
        at_usage(&mut session, 95.0);
        let first = session
            .decide_notice(&settings)
            .summary
            .expect("first emergency attempt");
        let result = if routing_wait {
            run::run(&routing_still_starting(&session, 1_000), None, &first).await
        } else {
            Err(run::SummaryError::AccountWait(refusal()))
        };
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        assert!(
            session.decide_notice(&settings).summary.is_none(),
            "one try for unchanged history"
        );
        add_step(&mut session, 1);
        let pass = session.decide_notice(&settings);
        assert!(pass.rebuild, "the force-band rebuild still lands");
        if routing_wait {
            assert!(
                pass.summary.is_none(),
                "routing's floor also holds new emergency history"
            );
            wait_passes(&mut session);
            assert!(session.decide_notice(&settings).summary.is_some());
        } else {
            assert!(
                pass.summary.is_some(),
                "other waits keep their emergency probe"
            );
            refuse(&mut session, &client, &settings).await;
            assert!(
                session.decide_notice(&settings).summary.is_none(),
                "at most one probe for the new history"
            );
        }
    }
}

#[tokio::test]
async fn a_published_summary_keeps_the_lift_spent() {
    let (mut session, client, settings) = turn();
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    );
    session.db = Some(db.clone());
    let request = start_lift(&mut session, &settings);
    let runner = SendClient::new(Answer::Completed).with_entries(session.index.entries().to_vec());
    let result = run::run(&runner, Some(&db), &request).await;
    // A second turn met a changed spending approval while this run went on.
    session.drain.placement_hold_until_ms = Some(i64::MAX);
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert_eq!(session.drain.placement_hold_until_ms, None);
    assert!(session
        .summarized_through()
        .is_some_and(|through| through > 1));
    assert!(!db.compartments("mock", "s1").unwrap().is_empty());
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));
    assert!(session.floor_pending_for.is_none());
}

#[tokio::test(start_paused = true)]
async fn the_next_published_summary_takes_up_facts_from_a_second_turn_placement_hold() {
    use crate::summary::account_wait::TEST_NOW_MS;
    use crate::summary::placement::{CODE, HOLD_MS, SUMMARY_MESSAGE};
    use crate::summary::placement_tests::{completed_text_result, run_result, PlacementRunner};

    const NOW: i64 = 1_800_000_000_000;
    const FACT: &str = "Releases need two reviewers.";
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
    );
    let (mut session, client, mut settings) = head(ready_history());
    let root = dir.path().to_string_lossy().into_owned();
    session.workdir = Some(root.clone());
    session.project = Some(Project {
        id: "approval-replay".into(),
        root,
    });
    settings.memory_enabled = true;
    session.db = Some(db.clone());
    let context = crate::memory_profile::desk_tests::project_reply("@cortexkit/domain-software");
    session.set_memory_context(crate::memory_profile::resolve(
        &crate::memory_context::ContextAnswer::Answer(
            serde_json::from_value(context["result"].clone()).unwrap(),
        ),
        &crate::memory_context::ContextAnswer::NotAnswering,
        &[],
    ));
    *client.entries.lock().unwrap() = session.index.entries().to_vec();
    let runner = PlacementRunner::new().with_entries(session.index.entries().to_vec());
    // A fact of the last summary is dropped, because the next run may find it
    // again. So this one belongs to the first of two.
    let xml = format!("<output><compartments>\
        <compartment start=\"1\" end=\"2\" title=\"Review process\" episode_type=\"conversation\" importance=\"50\">\
        <p1>The project established a release review process.</p1><p2>Release review process.</p2><p3>Release review.</p3><p4>Reviews</p4></compartment>\
        <compartment start=\"3\" end=\"4\" title=\"Reviewers\" episode_type=\"conversation\" importance=\"50\">\
        <p1>Two people review a release.</p1><p2>Two reviewers.</p2><p3>Reviewers.</p3><p4>Two</p4></compartment>\
        </compartments><facts><PROJECT_RULES>\n* [at_compartment=1 messages=1] {FACT}\n</PROJECT_RULES></facts>\
        <meta><messages_processed>1-4</messages_processed><unprocessed_from>5</unprocessed_from></meta></output>");
    runner.results.lock().unwrap().extend([
        Ok(completed_text_result(
            mc_mock_runner::child::turn_one_reply(&xml),
        )),
        Ok(run_result("resumed")),
    ]);

    TEST_NOW_MS
        .scope(NOW, async {
            let first = session.begin_summary(&settings, 1, 5, false, true);
            let answered = run::run(&runner, Some(&db), &first).await;
            assert!(
                matches!(&answered, Ok(Some(summary)) if summary.continuation.is_some()),
                "{answered:?}"
            );
            let continuation = session
                .summary_finished(&client, &settings, answered, NOW)
                .await
                .expect("first turn published");
            let job = session.turn_two_job(&settings, continuation).unwrap();
            let wait = match turn_two::run(&runner, &db, &job).await {
                turn_two::Outcome::AccountWait(wait) => wait,
                other => panic!("the second turn must hold the chat, not {other:?}"),
            };
            session.account_refused(wait);
            let row = session.summarizer_projection().row(NOW);
            assert_eq!(
                row["summarizer"]["cause"],
                json!({
                    "code": CODE,
                    "message": SUMMARY_MESSAGE,
                    "causes": [{"code": "summary_approval_changed", "group": "wait"}],
                })
            );
            assert_eq!(runner.sends.lock().unwrap().len(), 2);
        })
        .await;

    TEST_NOW_MS
        .scope(NOW + HOLD_MS - 1, async {
            assert!(session.summary_due_after(&settings, true).is_none());
        })
        .await;

    TEST_NOW_MS
        .scope(NOW + HOLD_MS, async {
            let next = session
                .summary_due_after(&settings, true)
                .expect("ordinary next summary");
            let answered = run::run(&runner, Some(&db), &next).await;
            assert!(
                matches!(&answered, Ok(Some(summary)) if summary.continuation.is_some()),
                "{answered:?}"
            );
            let continuation = session
                .summary_finished(&client, &settings, answered, NOW + HOLD_MS)
                .await
                .expect("next turn one published");
            let job = session.turn_two_job(&settings, continuation).unwrap();
            runner
                .results
                .lock()
                .unwrap()
                .push_back(Ok(completed_text_result("invalid response")));
            let _ = turn_two::run(&runner, &db, &job).await;
            let sends = runner.sends.lock().unwrap();
            assert_eq!(sends.len(), 4, "each first turn has one second turn");
            for (before, after) in [&sends[0..2], &sends[2..4]]
                .into_iter()
                .map(|pair| (&pair[0], &pair[1]))
            {
                assert_eq!(before.0.session, after.0.session);
                let facts = mc_mock_runner::child::facts_of(after.1.prompt.as_deref().unwrap());
                assert!(facts.iter().any(|(_, text)| text == FACT), "{facts:?}");
            }
            assert_ne!(sends[1].1.send_id, sends[3].1.send_id);
            assert_ne!(sends[1].1.route_decision_id, sends[3].1.route_decision_id);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_chat_summary_waits_without_spending_an_attempt() {
    use crate::summary::run::{
        catalog_withdrawn_tests::refusal,
        never_ran_tests::{active, Client as ChildRunner},
    };
    crate::summary::account_wait::TEST_CLOCK
        .scope((1_000, tokio::time::Instant::now()), async {
            let (mut session, client, settings) = turn();
            let dir = tempfile::tempdir().unwrap();
            let db = Arc::new(
                crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db"))
                    .unwrap(),
            );
            session.db = Some(db.clone());
            let first = start_lift(&mut session, &settings);
            let mut runner = ChildRunner::new(vec![active()], vec![])
                .with_entries(session.index.entries().to_vec());
            runner.refuse_first = Some(refusal(0));
            let result = run::run(&runner, Some(&db), &first).await;
            session
                .summary_finished(&client, &settings, result, now_ms())
                .await;
            assert_eq!(
                (
                    session.app.failures,
                    session.drain.spent,
                    session.drain.failure_at
                ),
                (0, 0, 0)
            );
            assert_eq!(runner.selections.lock().unwrap().len(), 1);
            assert_eq!(runner.sends.lock().unwrap().len(), 1);
            tokio::time::advance(std::time::Duration::from_secs(59)).await;
            assert!(session.decide_notice(&settings).summary.is_none());
            tokio::time::advance(std::time::Duration::from_secs(1)).await;
            let next = session
                .decide_notice(&settings)
                .summary
                .expect("due after the wait");
            assert_same_range(&first, &next);
            let result = run::run(&runner, Some(&db), &next).await;
            session
                .summary_finished(&client, &settings, result, now_ms())
                .await;
            assert!(session.summarized_through().is_some());
            assert_eq!(session.app.failures, 0);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn catalog_withdrawn_emergency_chat_probe_still_counts_no_failure() {
    use crate::summary::run::{
        catalog_withdrawn_tests::refusal,
        never_ran_tests::{active, Client as ChildRunner},
    };
    let (mut session, client, settings) = head(ready_history());
    at_usage(&mut session, 95.0);
    for pass in 0..2 {
        let job = session
            .decide_notice(&settings)
            .summary
            .expect("emergency try for new history");
        let mut runner =
            ChildRunner::new(vec![active()], vec![]).with_entries(session.index.entries().to_vec());
        runner.refuse_first = Some(refusal(0));
        let result = run::run(&runner, None, &job).await;
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        assert_eq!((session.app.failures, session.drain.spent), (0, 0));
        assert_eq!(runner.selections.lock().unwrap().len(), 1);
        assert!(session.decide_notice(&settings).summary.is_none());
        if pass == 0 {
            add_step(&mut session, 1);
        }
    }
}

#[tokio::test]
async fn a_failing_summarizer_with_a_restored_lift_is_paced_by_the_drain() {
    let (mut session, client, settings) = turn();
    let runner =
        SendClient::new(Answer::InvalidSummary).with_entries(session.index.entries().to_vec());
    let first = start_lift(&mut session, &settings);
    let mut due = Some(first);
    let spent = session.drain.spent;
    for pass in 0..8 {
        if let Some(request) = due {
            let result = run::run(&runner, None, &request).await;
            assert!(matches!(&result, Err(run::SummaryError::Failed(error))
                if error.starts_with("invalid turn-one reply:")));
            session
                .summary_finished(&client, &settings, result, now_ms())
                .await;
            assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
        }
        if pass == 0 {
            assert_eq!(
                session.drain.spent, spent,
                "the failure kept its reservation"
            );
        }
        due = session.decide_notice(&settings).summary;
    }
    let sends = *runner.sends.lock().unwrap();
    // The run tries three routes. What it leaves of the quota covers too
    // little for another one.
    assert_eq!(sends, 3, "model sends over eight passes");
    assert_eq!(session.app.failures, 1);
    assert!(due.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
}

async fn check_no_progress(summary: Option<run::Summarized>) {
    let (mut session, client, settings) = turn();
    let first = start_lift(&mut session, &settings);
    let spent = if summary.is_some() {
        session.drain.spent
    } else {
        0
    };
    session
        .summary_finished(&client, &settings, Ok(summary), now_ms())
        .await;
    assert!(session.summarized_through().is_none());
    assert_eq!(session.app.failures, 0);
    assert_eq!(session.drain.spent, spent);
    assert!(session.floor_lifted_for.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    assert!(session.decide_notice(&settings).summary.is_none());

    // Let a charged window reopen so the retry has room to read past the
    // prompt. An empty read left the current window available already.
    add_step(
        &mut session,
        if spent == 0 {
            1
        } else {
            drain::WINDOW_MS as u64
        },
    );
    let retry = session
        .decide_notice(&settings)
        .summary
        .or_else(|| session.decide_notice(&settings).summary)
        .expect("new history allows a retry past the same prompt");
    assert_eq!(retry.from, first.from);
    assert!(retry.until > 2);
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));
}

#[tokio::test]
async fn an_empty_read_returns_the_lift_without_bypassing_the_no_progress_wait() {
    check_no_progress(None).await;
}

#[tokio::test]
async fn zero_compartments_returns_the_lift_without_bypassing_the_no_progress_wait() {
    check_no_progress(Some(zero_compartments())).await;
}

fn zero_compartments() -> run::Summarized {
    run::Summarized {
        validated: Default::default(),
        source: Default::default(),
        telemetry: None,
        continuation: None,
        publication: None,
    }
}

#[tokio::test]
async fn a_pass_with_a_spent_drain_still_rebuilds_until_the_lift_can_run() {
    let (mut session, client, settings) = turn();
    start_lift(&mut session, &settings);
    fail_lift(&mut session, &client, &settings).await;

    for advance in [0, 0, 0, 0, 0, 9 * 60_000] {
        if advance > 0 {
            add_step(&mut session, advance);
        }
        let pass = session.decide_notice(&settings);
        assert!(
            pass.summary.is_none(),
            "the drain window has too little left"
        );
        assert!(
            pass.rebuild,
            "a lift that cannot run must not hold rebuilds"
        );
        assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    }
    add_step(&mut session, 60_000);
    let pass = session.decide_notice(&settings);
    assert!(pass.summary.expect("the drain reopened").until > 2);
    assert!(!pass.rebuild, "an admitted run holds work again");
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));
}

#[tokio::test]
async fn zero_summaries_on_the_same_history_hold_no_rebuild() {
    let (mut session, client, settings) = turn();
    start_lift(&mut session, &settings);
    session
        .summary_finished(&client, &settings, Ok(Some(zero_compartments())), now_ms())
        .await;
    for _ in 0..6 {
        let pass = session.decide_notice(&settings);
        assert!(pass.summary.is_none(), "no new history");
        assert!(pass.rebuild, "the no-progress wait must not hold rebuilds");
    }
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
}

#[tokio::test]
async fn only_lifted_zero_summary_completions_are_paced_by_the_drain() {
    for lifted in [true, false] {
        let (mut session, client, settings) = if lifted {
            turn()
        } else {
            head(ready_history())
        };
        if lifted {
            start_lift(&mut session, &settings);
        } else {
            assert!(session.decide_notice(&settings).summary.is_some());
            assert!(session.run_start.as_ref().unwrap().lift.is_none());
        }
        let mut runs = 1;
        session
            .summary_finished(&client, &settings, Ok(Some(zero_compartments())), now_ms())
            .await;
        for _ in 0..8 {
            add_step(&mut session, 1_000);
            if session.decide_notice(&settings).summary.is_some() {
                runs += 1;
                session
                    .summary_finished(&client, &settings, Ok(Some(zero_compartments())), now_ms())
                    .await;
            }
        }
        assert_eq!(runs, if lifted { 1 } else { 9 }, "lifted: {lifted}");
        assert_eq!(session.drain.spent > 0, lifted);
        assert_eq!(session.app.failures, 0);
    }
}

#[tokio::test]
async fn a_sent_reply_with_no_summaries_fails_and_keeps_the_reservation() {
    let (mut session, client, settings) = turn();
    let first = start_lift(&mut session, &settings);
    let spent = session.drain.spent;
    let runner = SendClient::new(Answer::EmptySummary)
        .with_entries(session.index.entries().to_vec())
        .with_route_refusal_after(
            1,
            RouteError {
                code: "no_route".into(),
                message: "no fallback".into(),
                detail: None,
            },
        );
    let result = run::run(&runner, None, &first).await;
    assert!(
        matches!(&result, Err(run::SummaryError::Failed(error))
        if error.contains("no usable compartments")),
        "{result:?}"
    );
    assert_eq!(*runner.sends.lock().unwrap(), 1);
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    assert!(session.floor_lifted_for.is_none());
    assert_eq!(session.drain.spent, spent);
    assert_eq!(session.app.failures, 1);
}

/// A lifted run that a later module process follows and gives up gives the
/// lift back: the run's request carries the lift it spent, the chat goes
/// through the store as a restart takes it, and the ordinary planner then
/// asks the same lifted question once. A record the later process gives up
/// when the chat is set up gives the lift back too.
#[tokio::test(start_paused = true)]
async fn a_lifted_run_given_up_after_a_restart_gives_the_lift_back_to_the_planner() {
    use crate::session::summarizer::restart_follow_tests::keep_dispatched_as;

    for at_setup in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut old, client, settings) = turn();
        old.db = Some(std::sync::Arc::new(
            crate::context_db::ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap(),
        ));
        old.project = Some(crate::route::Project {
            id: "own".into(),
            root: dir.path().to_string_lossy().into(),
        });
        old.floor_lifted_for = Some("previous-prompt".into());
        let request = start_lift(&mut old, &settings);
        let lift = request
            .floor_lift
            .clone()
            .expect("the run's request carries the lift it spent");
        assert_eq!(lift.mark, Some((1, "m1".into())));
        assert_eq!(lift.lifted_before.as_deref(), Some("previous-prompt"));

        // The process stops; a new one restores what it saved.
        let store = crate::store::Store::open(&dir.path().join("sessions.db")).unwrap();
        store.save(&old.key, &old.durable()).unwrap();
        let (mut new, _, _) = turn();
        new.db.clone_from(&old.db);
        new.project.clone_from(&old.project);
        new.restore(store.load(&old.key).expect("saved"));
        // Setup reads the transcript again after the restore.
        let transcript = old.index.entries().to_vec();
        new.index.extend(transcript);
        new.index_ready = true;
        assert!(new.floor_pending_for.is_none(), "saved as spent");
        keep_dispatched_as(&new, false, Some(lift.clone()));
        if at_setup {
            // Past its visits: given up when the chat is set up.
            new.db
                .as_ref()
                .unwrap()
                .with_connection(|conn| {
                    conn.execute(
                        "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.recoveryVisits', 3)",
                        [],
                    )
                })
                .unwrap();
            assert!(new
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .is_none());
        } else {
            let _follow = new
                .restart_follow(&settings, &crate::stop_session::Sessions::default())
                .expect("followed");
            new.summary_finished(&client, &settings, Ok(None), now_ms())
                .await;
        }
        assert_eq!(new.floor_pending_for, lift.mark, "at_setup {at_setup}");
        assert_eq!(
            new.floor_lifted_for, lift.lifted_before,
            "at_setup {at_setup}"
        );
        // The earlier run's share of the drain stays spent; once its window
        // has passed, the planner asks the same question.
        expire_drain_window(&mut new);
        let log = crate::test_log::capture();
        let pass = new.decide_notice(&settings);
        let again = pass.summary.unwrap_or_else(|| {
            panic!(
                "the same lifted question is asked again (at_setup {at_setup}): {}",
                log.text()
            )
        });
        assert_same_range(&request, &again);
        assert_eq!(again.floor_lift, Some(lift.clone()), "at_setup {at_setup}");
        assert!(new.floor_pending_for.is_none(), "once");
    }
}
