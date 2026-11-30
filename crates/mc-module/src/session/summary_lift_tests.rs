use super::*;
use crate::routing::RouteError;
use crate::summary::drain::{self, Usage};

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
    assert!(session.decide_notice(settings).summary.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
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

const NOT_READY: &str = "routing_not_ready";
const NOT_READY_MESSAGE: &str = "waiting for the daemon's settings view; retry shortly";

async fn routing_refusal(detail: Option<serde_json::Value>, message: &str, wait_ms: i64) {
    let (mut session, client, settings) = turn();
    let first = start_lift(&mut session, &settings);
    assert!(session.drain.spent > 0);
    let routing = SendClient::new(Answer::Completed)
        .with_entries(session.index.entries().to_vec())
        .with_route_refusal_after(
            0,
            RouteError {
                code: NOT_READY.into(),
                message: message.into(),
                detail,
            },
        );
    let result = run::run(&routing, None, &first).await;
    assert_eq!(*routing.sends.lock().unwrap(), 0);
    assert_eq!(routing.requests.lock().unwrap().len(), 1);
    let Err(run::SummaryError::NeverRan(wait)) = &result else {
        panic!("routing refused before a send, but the result was {result:?}");
    };
    assert_eq!(wait.code, NOT_READY);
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
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert!(session
        .summarized_through()
        .is_some_and(|through| through > 1));
    assert!(!db.compartments("mock", "s1").unwrap().is_empty());
    assert_eq!(session.floor_lifted_for.as_deref(), Some("m1"));
    assert!(session.floor_pending_for.is_none());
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
    // At most the full run and one partially funded run; each has up to
    // three routes. All the remaining passes see the spent quota.
    assert!((1..=6).contains(&sends), "{sends} sends over eight passes");
    assert!(session.app.failures <= 2);
    assert!(due.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
}

async fn check_no_progress(summary: Option<run::Summarized>) {
    let (mut session, client, settings) = turn();
    let first = start_lift(&mut session, &settings);
    session
        .summary_finished(&client, &settings, Ok(summary), now_ms())
        .await;
    assert!(session.summarized_through().is_none());
    assert_eq!(session.app.failures, 0);
    assert_eq!(session.drain.spent, 0);
    assert!(session.floor_lifted_for.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));
    assert!(session.decide_notice(&settings).summary.is_none());

    let mut step = entry(34, Role::Assistant, "more work on the same task".into());
    step.written_at = session.clock() as u64 + 1;
    session.index.extend([step]);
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
    check_no_progress(Some(run::Summarized {
        validated: Default::default(),
        source: Default::default(),
        telemetry: None,
        continuation: None,
        publication: None,
    }))
    .await;
}

#[test]
fn a_denied_reservation_does_not_prevent_the_same_prompt_from_arming_again() {
    let (mut session, _, settings) = turn();
    arm_lift(&mut session, &settings);
    let usage = Usage {
        now: session.clock(),
        percentage: 20.0,
        threshold: 20.0,
        force: false,
        usable: 20_000,
        per_run_cap: crate::summary::trigger::per_run_cap(100_000, 20.0, 20.0),
    };
    session.drain.window_started_at = usage.now;
    session.drain.spent = drain::window_budget(usage.percentage, usage.usable, usage.per_run_cap);
    assert!(session.decide_notice(&settings).summary.is_none());
    assert_eq!(session.floor_pending_for, Some((1, "m1".into())));

    // The precheck above refuses before taking the mark. Exercise the state
    // a reserve refusal after taking the mark would leave, without changing
    // the production planner to skip that precheck.
    assert!(session.floor_pending_for.take().is_some());
    assert!(session.drain.reserve(&usage, 1_000).is_none());
    assert!(session.run_start.is_none());
    assert!(session.floor_lifted_for.is_none());
    expire_drain_window(&mut session);
    start_lift(&mut session, &settings);
}
