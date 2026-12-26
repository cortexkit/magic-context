//! A session whose summarizer met the runner's account wait: no failure is
//! recorded, no summary run starts before the runner's time, and the work a
//! summary would have carried lands without it.

use super::*;
use crate::summary::account_wait::{now_ms, AccountWait, SendKind};
use cortexkit_role_compaction::read::StepUsage;
use serde_json::json;

// Why a summary has no model, on this file's session.
#[path = "summary_no_model_tests.rs"]
mod no_model_tests;

/// A head session at its execute threshold (20% of a 100,000-token usable
/// window) with history worth a summary, and a queued drop on an early
/// message.
fn ready() -> (Session, Client, Settings) {
    let (mut session, client, _, _, _) = fixture();
    let mut settings = crate::config::resolve_for_test(
        json!({"execute_threshold_percentage": 20}),
        json!({}),
        "anthropic/claude-opus-4-1",
        100_000,
    );
    settings.protected_tokens = Some(0);
    session.preset = crate::catalog::Preset::Head;
    session.features = crate::preset::features(session.preset.as_str()).unwrap();
    session.conditions.context_window = 110_000;
    session.conditions.output_reserve = 10_000;
    session.conditions.model = ModelRef::new("anthropic", "claude-opus-4-1");
    at_usage(&mut session, 20.0);
    for ordinal in 1..=16 {
        push(
            &mut session,
            ordinal,
            if ordinal % 2 == 1 {
                Role::User
            } else {
                Role::Assistant
            },
            "history ".repeat(1_000),
        );
    }
    push(&mut session, 17, Role::User, "task".into());
    push(&mut session, 18, Role::Assistant, "step".into());
    session.index_ready = true;
    session.head_stale = false;
    session.queued.insert(("m2".into(), "p".into()));
    (session, client, settings)
}

fn push(session: &mut Session, ordinal: u64, role: Role, text: String) {
    let mut part = Part::new("p", PartBody::Text { text: text.into() });
    part.tag = Some(ordinal);
    let mut entry = Entry::new(ordinal, format!("m{ordinal}"), role, ordinal, vec![part]);
    let mut usage = StepUsage::new();
    usage.reasoning_tokens = Some(0);
    entry.usage = Some(usage);
    session.index.extend([entry]);
}

fn at_usage(session: &mut Session, percentage: f64) {
    session.conditions.last_prompt_tokens = Some((percentage * 1_000.0).round() as u64);
}

/// Case 1's refusal of the summary send, received just now.
fn refusal(send: SendKind) -> AccountWait {
    AccountWait {
        code: "account_limit_exhausted".into(),
        until_ms: now_ms() + 120_000,
        at_ms: now_ms(),
        send,
        refusal: None,
        cause: crate::summary::account_wait::Cause::AccountLimit,
        person_ending: None,
        no_model: None,
        spend_limit: None,
    }
}

/// Start the due summary run and end it with an account wait.
async fn refused_run(session: &mut Session, client: &Client, settings: &Settings) {
    assert!(session.decide_notice(settings).summary.is_some());
    session
        .summary_finished(
            client,
            settings,
            Err(run::SummaryError::AccountWait(refusal(SendKind::TurnOne))),
            now_ms(),
        )
        .await;
}

#[tokio::test]
async fn account_wait_ends_a_run_waiting_with_no_failure_charged() {
    let (mut session, client, settings) = ready();
    let pass = session.decide_notice(&settings);
    // Without a wait the due summary starts, and the queued drop holds for it.
    assert!(pass.summary.is_some());
    assert!(!pass.rebuild);
    assert!(session.drain.spent > 0);
    let before = now_ms();
    session
        .summary_finished(
            &client,
            &settings,
            Err(run::SummaryError::AccountWait(refusal(SendKind::TurnOne))),
            before,
        )
        .await;
    assert!(!session.summarizing);
    assert_eq!(session.app.failures, 0);
    assert_eq!(session.app.last_error, None);
    assert_eq!(session.drain.failure_at, 0, "no failure backoff");
    assert_eq!(session.drain.spent, 0, "the reservation went back");
    assert_eq!(session.no_progress, None);
    let waiting = session.account_wait.as_ref().expect("the session waits");
    assert!(waiting.refusal.until_ms >= before + 120_000);
    assert_eq!(waiting.refusal.send, SendKind::TurnOne);
}

/// An ordinary summary, which has no timer: the chat's next message asks
/// again, once an hour while the limit holds.
#[tokio::test(start_paused = true)]
async fn a_spending_limit_holds_summaries_for_an_hour_and_charges_nothing() {
    use crate::summary::account_wait::TEST_NOW_MS;
    use crate::summary::run::account_wait_send_tests::{job, Answer, Client as SendClient};

    const HOUR: i64 = 60 * 60_000;
    let now = ROUTE_REFUSED_AT;
    let reset = now + 9 * HOUR;
    let (mut session, client, settings) = ready();
    TEST_NOW_MS
        .scope(now, async {
            assert!(session.decide_notice(&settings).summary.is_some());
            let sender = SendClient::new(Answer::PausedForSpendLimit(reset));
            let result = run::run(&sender, None, &job()).await;
            session
                .summary_finished(&client, &settings, result, now)
                .await;
            assert_eq!(session.app.failures, 0);
            assert_eq!(session.app.last_error, None);
            assert_eq!(session.drain.failure_at, 0, "no failure backoff");
            assert_eq!(session.drain.spent, 0, "the reservation went back");
            assert_eq!(session.no_progress, None);
        })
        .await;
    TEST_NOW_MS
        .scope(now + HOUR - 1, async {
            let pass = session.decide_notice(&settings);
            assert!(pass.summary.is_none());
            assert!(pass.rebuild, "no summary is on its way to wait for");
        })
        .await;
    TEST_NOW_MS
        .scope(now + HOUR, async {
            // Until the next try the app shows the limit, not that try.
            let row = session.summarizer_projection().row(now + HOUR);
            assert_eq!(row["summarizer"]["on"], "spend_limit");
            assert_eq!(row["summarizer"]["until_ms"], reset);
            assert!(session.decide_notice(&settings).summary.is_some());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn never_ran_summary_returns_quota_and_preserves_failure_counters() {
    use crate::summary::run::never_ran_tests::{
        active, handover, not_delivered, Client as SendClient,
    };
    let mut senders: Vec<_> = not_delivered()
        .into_iter()
        .map(|reply| SendClient::new(vec![reply], vec![]))
        .collect();
    senders.push(SendClient::new(
        vec![active()],
        vec![handover("host_exited"); 3],
    ));
    for sender in senders {
        let (mut session, client, settings) = ready();
        assert!(session.decide_notice(&settings).summary.is_some());
        assert!(session.drain.spent > 0);
        // Existing failures belong to earlier model attempts, not this
        // unrun prompt: neither increment nor reset them.
        session.app.failures = 2;
        session.app.last_error = Some("earlier failure".into());
        session.drain.failure_at = 123;
        let result = run::run(
            &sender,
            None,
            &crate::summary::run::account_wait_send_tests::job(),
        )
        .await;
        assert!(matches!(result, Err(run::SummaryError::NeverRan(_))));
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        assert_eq!(session.app.failures, 2);
        assert_eq!(session.app.last_error.as_deref(), Some("earlier failure"));
        assert_eq!(session.drain.failure_at, 123);
        assert_eq!(session.drain.spent, 0);
        assert_eq!(session.no_progress, None);
        assert!(!session.summarizing);
        let waiting = session.account_wait.as_ref().unwrap();
        assert!((6_000..=8_000).contains(&(waiting.refusal.until_ms - waiting.refusal.at_ms)));
        assert!(session.decide_notice(&settings).summary.is_none());
        session.account_wait.as_mut().unwrap().refusal.until_ms = now_ms() - 1;
        assert!(session.decide_notice(&settings).summary.is_some());
    }
}

#[tokio::test]
async fn routing_account_wait_releases_quota_preserves_views_and_stops_repeat_notices() {
    let (mut session, client, settings) = ready();
    assert!(session.decide_notice(&settings).summary.is_some());
    assert!(session.drain.spent > 0);
    let now = now_ms();
    use crate::summary::run::account_wait_send_tests::{job, Answer, Client as SendClient};
    let sender = SendClient::new(Answer::RunEndsFinal).with_route_refusal_after(
        0,
        crate::routing::RouteError {
            code: "no_route".into(),
            message: "blocked routes".into(),
            detail: Some(json!({"reason": "all_inadequate", "reset_at_ms": now + 20 * 60_000})),
        },
    );
    let result = run::run(&sender, None, &job()).await;
    assert!(matches!(result, Err(run::SummaryError::AccountWait(_))));
    session
        .summary_finished(&client, &settings, result, now)
        .await;
    assert_eq!(session.app.failures, 0);
    assert_eq!(session.app.last_error, None);
    assert_eq!(session.drain.spent, 0);
    assert_eq!(session.drain.failure_at, 0);
    assert_eq!(session.no_progress, None);
    for _ in 0..2 {
        let pass = session.decide_notice(&settings);
        assert!(pass.summary.is_none());
        assert!(pass.rebuild);
    }
    assert!(session.account_wait.as_ref().unwrap().holds(now + 4_000));
    let (view, _) = session.build(&settings, None, false, None);
    assert!(serde_json::to_string(&view.unwrap())
        .unwrap()
        .contains("\"m2\""));
    at_usage(&mut session, 96.0);
    assert!(session.decide_notice(&settings).summary.is_some());
    assert!(session.decide_notice(&settings).summary.is_none());
}

const ROUTE_REFUSED_AT: i64 = 1_800_000_000_000;
const ROUTE_RESET_AT: i64 = ROUTE_REFUSED_AT + 12 * 60_000;

async fn unavailable_route(after: usize) -> Result<Option<run::Summarized>, run::SummaryError> {
    use crate::summary::account_wait::TEST_NOW_MS;
    use crate::summary::run::account_wait_send_tests::{job, Answer, Client as SendClient};

    let sender = SendClient::new(Answer::LongAccountLimit).with_route_refusal_after(
        after,
        crate::routing::RouteError {
            code: "no_route".into(),
            message: "fixture route unavailable".into(),
            detail: Some(json!({"reason": "no_available_model", "reset_at_ms": ROUTE_RESET_AT})),
        },
    );
    TEST_NOW_MS
        .scope(ROUTE_REFUSED_AT, run::run(&sender, None, &job()))
        .await
}

#[tokio::test(start_paused = true)]
async fn summary_route_retry_only_lifts_the_initial_pre_admission_wait() {
    use crate::summary::account_wait::TEST_NOW_MS;

    let now = ROUTE_REFUSED_AT + 1_000;
    TEST_NOW_MS
        .scope(now, async {
            for after in [0, 1] {
                let (mut session, client, settings) = ready();
                let original = session.decide_notice(&settings).summary.unwrap();
                let result = unavailable_route(after).await;
                assert!(matches!(&result, Err(run::SummaryError::AccountWait(wait))
                if wait.code == "no_route:no_available_model"));
                session
                    .summary_finished(&client, &settings, result, now)
                    .await;
                assert!(session.decide_notice(&settings).summary.is_none());

                let wait = session.summary_route_wait(now);
                if after == 1 {
                    assert!(
                        wait.is_none(),
                        "a reselect after a runner wait is not initial admission"
                    );
                    assert_eq!(
                        session.account_wait.unwrap().refusal.until_ms,
                        ROUTE_RESET_AT
                    );
                    continue;
                }
                let wait = wait.expect("an initial routing refusal is eligible");
                for observed in [ROUTE_REFUSED_AT - 1, ROUTE_REFUSED_AT, now + 1] {
                    assert!(session
                        .retry_summary_route(&settings, wait, observed, now)
                        .is_none());
                }
                assert!(session
                    .retry_summary_route(&settings, wait, now, ROUTE_RESET_AT)
                    .is_none());
                session.summarizing = true;
                assert!(session
                    .retry_summary_route(&settings, wait, now, now)
                    .is_none());
                session.summarizing = false;
                let request = session
                    .retry_summary_route(&settings, wait, now, now)
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    (request.from, request.until),
                    (original.from, original.until)
                );
                assert!(session
                    .retry_summary_route(&settings, wait, now, now)
                    .is_none());
                assert!(session.account_wait.is_none());
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summary_route_retry_leaves_stopped_wait_for_ordinary_retry() {
    use crate::summary::account_wait::TEST_NOW_MS;

    let (mut session, client, settings) = ready();
    let now = ROUTE_REFUSED_AT + 1_000;
    TEST_NOW_MS
        .scope(now, async {
            assert!(session.decide_notice(&settings).summary.is_some());
            let result = unavailable_route(0).await;
            session
                .summary_finished(&client, &settings, result, now)
                .await;
            let wait = session.summary_route_wait(now).unwrap();
            session.stop_summary_route_retry();
            assert!(session
                .retry_summary_route(&settings, wait, now, now)
                .is_none());
            assert!(session.decide_notice(&settings).summary.is_none());
        })
        .await;
    TEST_NOW_MS
        .scope(ROUTE_RESET_AT, async {
            assert!(session.decide_notice(&settings).summary.is_some());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn summary_route_retry_does_not_promote_a_wait_after_a_failed_or_stopped_run() {
    use crate::summary::account_wait::TEST_NOW_MS;

    let now = ROUTE_REFUSED_AT + 1_000;
    TEST_NOW_MS
        .scope(now, async {
            for stopped in [false, true] {
                let (mut session, client, settings) = ready();
                assert!(session.decide_notice(&settings).summary.is_some());
                let Err(run::SummaryError::AccountWait(wait)) = unavailable_route(0).await else {
                    panic!("expected a timed route refusal");
                };
                let error = if stopped {
                    run::SummaryError::SessionStopped(Box::new(run::SummaryError::AccountWait(
                        wait,
                    )))
                } else {
                    run::SummaryError::PaidThenWait {
                        error: "earlier route used the model".into(),
                        wait,
                    }
                };
                session
                    .summary_finished(&client, &settings, Err(error), now)
                    .await;
                assert!(session.summary_route_wait(now).is_none());
                assert_eq!(
                    session.account_wait.unwrap().refusal.until_ms,
                    ROUTE_RESET_AT
                );
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn account_reroute_routing_reset_allows_one_emergency_probe_per_history() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client as SendClient};

    let (mut session, client, settings) = ready();
    let reset = now_ms() + 10 * 60_000;
    let sender = SendClient::new(Answer::LongAccountLimit).with_route_refusal_after(
        1,
        crate::routing::RouteError {
            code: "no_route".into(),
            message: "blocked routes".into(),
            detail: Some(json!({"reason": "quota_or_cooldown", "reset_at_ms": reset})),
        },
    );
    assert_eq!(
        waits_charging_nothing(&mut session, &client, &settings, &sender).await,
        reset
    );
    assert!(session.decide_notice(&settings).summary.is_none());
    at_usage(&mut session, 96.0);
    assert!(session.decide_notice(&settings).summary.is_some());
    let result = run::run(
        &sender,
        None,
        &crate::summary::run::account_wait_send_tests::job(),
    )
    .await;
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert!(session.decide_notice(&settings).summary.is_none());
    push(&mut session, 19, Role::Assistant, "next step".into());
    assert!(session.decide_notice(&settings).summary.is_some());
}

#[tokio::test]
async fn routing_account_wait_fallback_refusal_preserves_and_counts_the_first_failure() {
    use crate::summary::run::account_wait_send_tests::{job, Answer, Client as SendClient};

    let (mut session, client, settings) = ready();
    assert!(session.decide_notice(&settings).summary.is_some());
    let spent = session.drain.spent;
    assert!(spent > 0);
    let now = now_ms();
    let sender = SendClient::new(Answer::RunEndsFinal).with_route_refusal_after(
        1,
        crate::routing::RouteError {
            code: "no_route".into(),
            message: "fallback routes are blocked".into(),
            detail: Some(json!({"reason": "all_inadequate", "reset_at_ms": now + 20 * 60_000})),
        },
    );
    let result = run::run(&sender, None, &job()).await;
    session
        .summary_finished(&client, &settings, result, now)
        .await;
    assert_eq!(session.app.failures, 1);
    assert!(session
        .app
        .last_error
        .as_deref()
        .unwrap()
        .starts_with("the run ended error: "));
    assert_eq!(session.drain.spent, spent, "the failed attempt stays spent");
    assert!(session.account_wait.is_none());
}

#[tokio::test]
async fn account_wait_starts_no_run_and_lets_held_drops_land() {
    let (mut session, client, settings) = ready();
    refused_run(&mut session, &client, &settings).await;
    // At the threshold and in the force band alike, no run starts; the pass
    // that would have held its drops for the summary rebuilds instead.
    for percentage in [20.0, 90.0] {
        at_usage(&mut session, percentage);
        let pass = session.decide_notice(&settings);
        assert!(pass.summary.is_none(), "a run started at {percentage}%");
        assert!(pass.rebuild, "the held drops wait at {percentage}%");
    }
    assert!(session.account_wait.as_ref().unwrap().skip_logged);
    at_usage(&mut session, 20.0);
    let (view, _) = session.build(&settings, None, false, None);
    let view = serde_json::to_string(&view.expect("a view")).unwrap();
    assert!(
        view.contains("\"m2\""),
        "the queued drop did not land: {view}"
    );
}

#[tokio::test]
async fn account_wait_a_pending_floor_lift_does_not_hold_drops_during_the_wait() {
    let (mut session, client, settings) = ready();
    session.floor_pending_for = Some((17, "m17".into()));
    assert!(session.summary_on_its_way(&settings));
    refused_run(&mut session, &client, &settings).await;
    session.floor_pending_for = Some((17, "m17".into()));
    assert!(!session.summary_on_its_way(&settings));
}

#[tokio::test]
async fn account_wait_the_first_trigger_after_the_wait_starts_a_run() {
    let (mut session, client, settings) = ready();
    refused_run(&mut session, &client, &settings).await;
    session.account_wait.as_mut().unwrap().refusal.until_ms = now_ms() - 1;
    assert!(session.decide_notice(&settings).summary.is_some());
    assert_eq!(session.account_wait, None);
}

/// A second turn that needs a person or meets a capacity hold still parks
/// the session's summaries.
#[tokio::test]
async fn account_wait_from_turn_two_holds_the_next_run() {
    let (mut session, _, settings) = ready();
    let wait =
        AccountWait::of_refusal("concurrency_full", None, SendKind::TurnTwo, now_ms()).unwrap();
    session.account_refused(wait);
    assert!(session.decide_notice(&settings).summary.is_none());
}

/// From 95%, a primary session's turns wait for its summary, so one run per
/// newest message may try inside the wait; a refused try does not repeat
/// until newer history arrives.
#[tokio::test]
async fn account_wait_emergency_usage_tries_once_per_history() {
    let (mut session, client, settings) = ready();
    refused_run(&mut session, &client, &settings).await;
    at_usage(&mut session, 96.0);
    refused_run(&mut session, &client, &settings).await;
    assert_eq!(
        session
            .account_wait
            .as_ref()
            .unwrap()
            .emergency_at
            .as_deref(),
        Some("m18")
    );
    assert!(session.decide_notice(&settings).summary.is_none());
    push(&mut session, 19, Role::Assistant, "next step".into());
    assert!(session.decide_notice(&settings).summary.is_some());
}

/// A run the emergency let through that the runner served ends the wait.
#[tokio::test]
async fn account_wait_ends_when_a_run_is_served() {
    let (mut session, client, settings) = ready();
    session.account_refused(refusal(SendKind::FactCheck));
    session.summarizing = true;
    session
        .summary_finished(
            &client,
            &settings,
            Ok(Some(run::Summarized {
                telemetry: None,
                validated: Default::default(),
                source: Default::default(),
                publication: None,
                continuation: None,
            })),
            now_ms(),
        )
        .await;
    assert_eq!(session.account_wait, None);
}

/// A second turn's refusal can reach the session after a later first turn
/// was served. Received before that served run, it is stale and ignored; one
/// received after it still holds the summaries.
#[tokio::test]
async fn account_wait_an_older_refusal_after_a_served_run_is_ignored() {
    let (mut session, client, settings) = ready();
    let older = AccountWait {
        at_ms: now_ms() - 1_000,
        ..refusal(SendKind::TurnTwo)
    };
    session.summarizing = true;
    session
        .summary_finished(
            &client,
            &settings,
            Ok(Some(run::Summarized {
                telemetry: None,
                validated: Default::default(),
                source: Default::default(),
                publication: None,
                continuation: None,
            })),
            now_ms(),
        )
        .await;
    session.account_refused(older);
    assert_eq!(session.account_wait, None);
    session.account_refused(refusal(SendKind::TurnTwo));
    assert!(session.account_wait.is_some());
}

/// Routing's refusal of a summary select when every model slot is taken,
/// with its reset when given.
fn capacity_full(reset: Option<i64>) -> crate::routing::RouteError {
    let mut detail = json!({"reason": "concurrency_full"});
    if let Some(reset) = reset {
        detail["reset_at_ms"] = json!(reset);
    }
    crate::routing::RouteError {
        code: "no_route".into(),
        message: "every account on every adequate route is at its cap".into(),
        detail: Some(detail),
    }
}

/// Runs the due summary on `sender` and hands its result to the session.
/// The summary must end as a wait that charges nothing; returns until when.
async fn waits_charging_nothing(
    session: &mut Session,
    client: &Client,
    settings: &Settings,
    sender: &crate::summary::run::account_wait_send_tests::Client,
) -> i64 {
    use crate::summary::run::account_wait_send_tests::job;
    assert!(session.decide_notice(settings).summary.is_some());
    assert!(session.drain.spent > 0);
    let result = run::run(sender, None, &job()).await;
    assert!(
        matches!(result, Err(run::SummaryError::AccountWait(_))),
        "the summary did not end as a wait"
    );
    session
        .summary_finished(client, settings, result, now_ms())
        .await;
    assert!(!session.summarizing);
    assert_eq!(session.app.failures, 0);
    assert_eq!(session.app.last_error, None);
    assert_eq!(session.drain.spent, 0, "the reservation went back");
    assert_eq!(session.drain.failure_at, 0, "no failure backoff");
    assert_eq!(session.no_progress, None);
    session
        .account_wait
        .as_ref()
        .expect("the session waits")
        .refusal
        .until_ms
}

/// While the wait holds, no summary starts, and the drops the agent queued
/// (with its `ctx_reduce` tool) that were held for the summary land in a
/// rebuild instead; the first trigger once the wait has ended starts a run.
fn holds_until(session: &mut Session, settings: &Settings, until: i64) {
    let waiting = session.account_wait.as_ref().unwrap();
    assert!(waiting.holds(until - 1));
    assert!(!waiting.holds(until), "the wait outlasts the stated time");
    let pass = session.decide_notice(settings);
    assert!(pass.summary.is_none());
    assert!(pass.rebuild, "the held drops wait");
    session.account_wait.as_mut().unwrap().refusal.until_ms = now_ms() - 1;
    assert!(session.decide_notice(settings).summary.is_some());
    assert_eq!(session.account_wait, None);
}

/// A summary select routing refuses for full capacity (`concurrency_full`)
/// waits until routing's reset, or the default five minutes when the
/// refusal names none, and charges no attempt.
#[tokio::test]
async fn concurrency_full_select_holds_summaries_until_its_reset_charging_nothing() {
    use crate::summary::account_wait::DEFAULT_WAIT_MS;
    use crate::summary::run::account_wait_send_tests::{Answer, Client as SendClient};

    let reset = now_ms() + 10 * 60_000;
    let (mut session, client, settings) = ready();
    let sender = SendClient::new(Answer::RunEndsFinal)
        .with_route_refusal_after(0, capacity_full(Some(reset)));
    let until = waits_charging_nothing(&mut session, &client, &settings, &sender).await;
    assert_eq!(until, reset);
    assert_eq!(*sender.sends.lock().unwrap(), 0);
    holds_until(&mut session, &settings, until);

    let (mut session, client, settings) = ready();
    let sender =
        SendClient::new(Answer::RunEndsFinal).with_route_refusal_after(0, capacity_full(None));
    let until = waits_charging_nothing(&mut session, &client, &settings, &sender).await;
    let refusal = &session.account_wait.as_ref().unwrap().refusal;
    assert_eq!(until, refusal.at_ms + DEFAULT_WAIT_MS);
    assert_eq!(refusal.code, "no_route:concurrency_full");
    holds_until(&mut session, &settings, until);
}

/// A runner that refuses the summarizer's send, or ends its run, with
/// `concurrency_full` (llm-runner's `errors::is_wait`) holds the session's
/// summaries until routing's reset and charges no attempt.
#[tokio::test]
async fn concurrency_full_from_the_runner_holds_summaries_charging_nothing() {
    use crate::summary::run::account_wait_send_tests::{Answer, Client as SendClient};

    let reset = now_ms() + 10 * 60_000;
    for answer in [
        Answer::RefuseSendCapacity(reset),
        Answer::RunEndsCapacity(reset),
    ] {
        let (mut session, client, settings) = ready();
        let sender = SendClient::new(answer);
        let until = waits_charging_nothing(&mut session, &client, &settings, &sender).await;
        assert_eq!(until, reset);
        assert_eq!(
            session.account_wait.as_ref().unwrap().refusal.code,
            "concurrency_full"
        );
        holds_until(&mut session, &settings, until);
    }
}
