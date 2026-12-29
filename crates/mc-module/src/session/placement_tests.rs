//! Session booking and the person-facing row after a summary's earlier
//! spending approval no longer covers it.

use super::*;
use crate::summary::account_wait::{now_ms, AccountWait, SendKind, TEST_NOW_MS};
use crate::summary::placement::{self, CODE, HOLD_MS, SUMMARY_MESSAGE};
use crate::summary::placement_tests::{run_result, run_status, stream_error, PlacementRunner};
use crate::summary::run;
use cortexkit_role_llm_runner::run::{states, RunResult};
use cortexkit_role_user_commands as wire;
use serde_json::json;

const NOW: i64 = 1_800_000_000_000;

fn head_session(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, settings) = super::super::lifecycle_tests::head_fixture(dir);
    session.workdir = Some(dir.to_string_lossy().into_owned());
    (session, settings)
}

/// A restart, after which the runner has sent the chat's messages again.
fn restore_with_messages(session: &mut Session, saved: crate::store::Durable) {
    let index = session.index.clone();
    session.restore(saved);
    session.index = index;
}

fn start_summary_reserving(session: &mut Session, settings: &Settings) -> run::Request {
    let from = session.summarized_through().map_or(1, |n| n + 1);
    let last = session.index.entries().last().unwrap().ordinal;
    let until = (from + 8).min(last + 1).max(from + 1).min(last + 1);
    let quota = crate::summary::drain::Usage {
        now: now_ms(),
        percentage: 70.0,
        threshold: 65.0,
        force: false,
        usable: 100_000,
        per_run_cap: 25_000,
    };
    let reservation = session.drain.reserve_wrapup(&quota, 5_000);
    session.reservation = reservation;
    session.begin_summary(settings, from, until, false, false)
}

async fn stop_a_summary_for_placement(
    session: &mut Session,
    settings: &Settings,
    client: &PlacementRunner,
) -> run::SummaryError {
    TEST_NOW_MS
        .scope(NOW, async {
            let _ = start_summary_reserving(session, settings);
            assert!(session.summarizing);
            let result = run::run(
                client,
                None,
                &crate::summary::run::account_wait_send_tests::job(),
            )
            .await;
            let error = result.expect_err("placement refusal cannot produce summaries");
            session
                .summary_finished(client, settings, Err(error.clone()), now_ms())
                .await;
            error
        })
        .await
}

fn assert_row_is_placement_pause(session: &Session, at_ms: i64, until_ms: i64) {
    let row = session.summarizer_projection().row(at_ms);
    let row = &row["summarizer"];
    assert_eq!(row["state"], "paused", "{row}");
    assert_eq!(row["until_ms"], until_ms, "{row}");
    assert_eq!(
        row["cause"],
        json!({
            "code": CODE,
            "message": SUMMARY_MESSAGE,
            "causes": [{"code": "summary_approval_changed", "group": "wait"}],
        }),
        "{row}"
    );
    assert!(row.get("on").is_none(), "no `on` member on this row: {row}");
}

#[tokio::test(start_paused = true)]
async fn each_recorded_stop_books_never_ran_refunds_a_ten_minute_floor_and_the_sentence() {
    let cases: Vec<(&str, PlacementRunner)> = vec![
        ("direct", PlacementRunner::direct()),
        ("queued", PlacementRunner::queued("placement")),
        (
            "resumed result",
            PlacementRunner::ended(run_result("resumed")),
        ),
        (
            "resumed status",
            PlacementRunner::status_only(run_status("resumed")),
        ),
        (
            "stream error",
            PlacementRunner::ended(
                RunResult::new("run-sid-ILAoBi8yPNteoLzDguYvt", states::ERROR)
                    .with_error(stream_error()),
            ),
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
    for (name, client) in cases {
        TEST_NOW_MS
            .scope(NOW, async move {
                let dir = tempfile::tempdir().unwrap();
                let (mut session, settings) = head_session(dir.path());
                session.app.failures = 1;
                session.app.last_error = Some("an earlier real failure".into());
                let prior_failures = session.app.failures;
                stop_a_summary_for_placement(&mut session, &settings, &client).await;

                assert!(!session.summarizing, "{name}");
                assert_eq!(
                    session.app.failures, prior_failures,
                    "{name}: failures unchanged"
                );
                assert_eq!(
                    session.app.last_error.as_deref(),
                    Some("an earlier real failure"),
                    "{name}: last_error unchanged"
                );
                assert_eq!(session.drain.failure_at, 0, "{name}: no failure backoff");
                assert_eq!(
                    session.drain.spent, 0,
                    "{name}: budget reservation refunded as NeverRan"
                );
                assert_eq!(
                    session.no_progress, None,
                    "{name}: no 'stretch can't be summarized' mark"
                );
                assert_eq!(
                    session.drain.placement_hold_until_ms,
                    Some(NOW + HOLD_MS),
                    "{name}"
                );

                assert_row_is_placement_pause(&session, NOW, NOW + HOLD_MS);
                assert_row_is_placement_pause(&session, NOW + HOLD_MS - 1, NOW + HOLD_MS);

                // Not even emergency usage or a request-refusal summary starts inside ten minutes.
                assert!(
                    session.account_wait_admits_at(96.0, NOW + 60_000).is_none(),
                    "{name}"
                );
                assert!(
                    session
                        .account_wait_admits_at(99.0, NOW + HOLD_MS - 1)
                        .is_none(),
                    "{name}"
                );
                assert!(
                    session.summary_due_after(&settings, true).is_none(),
                    "{name}"
                );
                assert!(
                    TEST_NOW_MS
                        .scope(NOW + 60_000, async { session.summaries_wait_for_account() })
                        .await,
                    "{name}: summaries hold while the floor holds"
                );

                // At ten minutes the hold ends by itself; no cause stays behind.
                assert!(
                    session
                        .account_wait_admits_at(50.0, NOW + HOLD_MS)
                        .is_some(),
                    "{name}"
                );
                TEST_NOW_MS
                    .scope(NOW + HOLD_MS, async {
                        assert!(!session.summaries_wait_for_account(), "{name}");
                    })
                    .await;
                let after_row = session.summarizer_projection().row(NOW + HOLD_MS);
                assert!(
                    after_row["summarizer"].get("cause").is_none(),
                    "{name}: {after_row}"
                );
            })
            .await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_ten_minute_hold_survives_restarts_and_never_loops_inside_ten_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let store_path = dir.path().join("sessions.db");
    let store = crate::store::Store::open(&store_path).unwrap();
    let client = PlacementRunner::direct();

    let (key, first_send) = TEST_NOW_MS
        .scope(NOW, async {
            let (mut session, settings) = head_session(dir.path());
            stop_a_summary_for_placement(&mut session, &settings, &client).await;
            store.save(&session.key, &session.durable()).unwrap();
            let send = client.sends.lock().unwrap()[0].1.clone();
            (session.key.clone(), send)
        })
        .await;

    // Three restarts, each before ten minutes have passed: none starts a run.
    for (round, offset_ms) in [60_000_i64, 5 * 60_000, HOLD_MS - 1]
        .into_iter()
        .enumerate()
    {
        let now = NOW + offset_ms;
        TEST_NOW_MS
            .scope(now, async {
                let restarted = tempfile::tempdir_in(dir.path()).unwrap();
                let (mut session, settings) = head_session(restarted.path());
                restore_with_messages(&mut session, store.load(&key).unwrap());
                assert!(
                    session.account_wait.is_none(),
                    "in-memory account_wait is forgotten"
                );
                assert_eq!(session.drain.placement_hold_until_ms, Some(NOW + HOLD_MS));
                assert!(
                    session.account_wait_admits_at(99.0, now).is_none(),
                    "restart {round}: still held"
                );
                assert!(
                    session.summary_due_after(&settings, true).is_none(),
                    "restart {round}: refused-request summary held"
                );
                assert!(
                    session.summaries_wait_for_account(),
                    "restart {round}: stretch writes held"
                );
                assert_row_is_placement_pause(&session, now, NOW + HOLD_MS);
            })
            .await;
    }

    // The app's read for a chat whose worker has not started reads the same
    // sentence and end time from the store on disk, even on a cold process.
    let app = crate::app_read::AppRead::new(Some(store_path.clone()), None);
    TEST_NOW_MS
        .scope(NOW + 5 * 60_000, async {
            let row = app.summarizer_read_at(&key, NOW + 5 * 60_000).await;
            assert_eq!(row["state"], "paused", "{row}");
            assert_eq!(row["until_ms"], NOW + HOLD_MS, "{row}");
            assert_eq!(row["cause"]["code"], CODE, "{row}");
            assert_eq!(row["cause"]["message"], SUMMARY_MESSAGE, "{row}");
        })
        .await;

    // After ten minutes a new run starts on the next occasion with new ids.
    TEST_NOW_MS
        .scope(NOW + HOLD_MS, async {
            let restarted = tempfile::tempdir_in(dir.path()).unwrap();
            let (mut session, settings) = head_session(restarted.path());
            restore_with_messages(&mut session, store.load(&key).unwrap());
            assert!(session.account_wait_admits_at(50.0, now_ms()).is_some());
            let from = session.summarized_through().map_or(1, |n| n + 1);
            let last = session.index.entries().last().unwrap().ordinal;
            let until = (from + 8).min(last + 1).max(from + 1).min(last + 1);
            let quota = crate::summary::drain::Usage {
                now: now_ms(),
                percentage: 70.0,
                threshold: 65.0,
                force: false,
                usable: 100_000,
                per_run_cap: 25_000,
            };
            let admitted = session.account_wait_admits(70.0).unwrap();
            session.reservation = session.drain.reserve_wrapup(&quota, 5_000);
            session.note_account_run(admitted, 70.0);
            assert_eq!(
                session.drain.placement_hold_until_ms, None,
                "floor cleared once a run starts"
            );
            session.begin_summary(&settings, from, until, false, false);
            let result = run::run(
                &client,
                None,
                &crate::summary::run::account_wait_send_tests::job(),
            )
            .await;
            assert!(
                result.is_ok(),
                "new run after hold produced no summary: {result:?}"
            );
            session
                .summary_finished(&client, &settings, result, now_ms())
                .await;
            let sends = client.sends.lock().unwrap();
            let last_send = &sends.last().unwrap().1;
            assert_ne!(
                last_send.send_id, first_send.send_id,
                "fresh send id after restart+hold"
            );
            assert_ne!(
                last_send.route_decision_id, first_send.route_decision_id,
                "fresh route decision / spending check after restart+hold"
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_second_turns_account_wait_from_placement_also_sets_the_ten_minute_floor() {
    TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, _settings) = head_session(dir.path());
            session.account_refused(placement::account_wait(SendKind::TurnTwo));
            assert_eq!(session.drain.placement_hold_until_ms, Some(NOW + HOLD_MS));
            assert_row_is_placement_pause(&session, NOW, NOW + HOLD_MS);
            assert!(session.account_wait_admits_at(97.0, NOW + 30_000).is_none());
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn manual_wrapup_during_the_hold_starts_a_new_request_at_once_and_second_stop_restores_row() {
    TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, settings) = head_session(dir.path());
            let store = std::sync::Arc::new(
                crate::store::Store::open(&dir.path().join("sessions.db")).unwrap(),
            );
            session.store = Some(store.clone());
            session.latest_unknown = false;
            session.transcript_behind = None;
            let client = PlacementRunner::direct();
            stop_a_summary_for_placement(&mut session, &settings, &client).await;
            let old_send = client.sends.lock().unwrap()[0].1.clone();
            assert_row_is_placement_pause(&session, NOW, NOW + HOLD_MS);

            // Preview keeps the spend-limit preview's shape while held.
            let preview = session.wrapup_preview(&settings, 0);
            assert!(
                preview.available,
                "preview offered like a spend-limit wait: {preview:?}"
            );
            assert_eq!(preview.reason, None);
            let state_fact = preview
                .facts
                .as_ref()
                .unwrap()
                .iter()
                .find(|fact| fact.label == "Summarizer")
                .expect("Summarizer fact");
            assert_eq!(state_fact.data.state.as_deref(), Some("paused"));
            assert!(preview
                .facts
                .as_ref()
                .unwrap()
                .iter()
                .all(|f| f.label != "Waits for"));

            let preview_req = wire::ModulePreviewRequest::new(
                "wrapup",
                wire::Subject::session(wire::SessionRef::new(
                    &session.key.runner,
                    &session.key.harness,
                    &session.key.session,
                )),
                [("messages_to_keep".to_owned(), json!(0))]
                    .into_iter()
                    .collect(),
                wire::Caller::new("desktop", "operator_app"),
            );
            let run_req = wire::ModuleRunRequest::new(
                preview_req,
                preview.version.clone(),
                "manual-after-hold",
            );
            let reply = crate::user_commands::execute(
                Some(&mut session),
                &client,
                &settings,
                crate::user_commands::Request::Run(run_req),
            )
            .await
            .expect("manual wrap-up command succeeds");
            assert_eq!(reply["outcome"], "scheduled", "{reply}");
            let saved = store.load(&session.key).unwrap();
            assert!(
                saved.drain.placement_hold_until_ms.is_none(),
                "the accepted command clears the saved hold"
            );
            assert_eq!(
                session.drain.placement_hold_until_ms, None,
                "manual start ends the hold"
            );
            assert!(
                session.account_wait.is_none(),
                "in-memory placement wait cleared too"
            );

            // Start the manual wrap-up's run right away, as the worker does.
            let request = session
                .pending_wrapup_summary(&settings)
                .expect("manual wrap-up starts a run at once");
            client
                .send_answers
                .lock()
                .unwrap()
                .push_back(Err(crate::summary::placement_tests::direct_refusal()));
            let result = run::run(&client, None, &request).await;
            assert!(result.is_err());
            let manual_send = client.sends.lock().unwrap()[1].1.clone();
            assert_ne!(
                manual_send.send_id, old_send.send_id,
                "new request has new send id"
            );
            assert_ne!(
                manual_send.route_decision_id, old_send.route_decision_id,
                "new request has new route decision / spending check"
            );
            assert!(!manual_send.runner_params.contains_key("on_restart"));
            assert!(session.summarizing);

            // The manual run is refused for placement too: the row gets the sentence back.
            session
                .summary_finished(&client, &settings, result, now_ms())
                .await;
            assert_row_is_placement_pause(&session, NOW, NOW + HOLD_MS);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn wrapup_start_matches_a_spend_limit_wait_and_waits_out_the_hold() {
    TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, settings) = head_session(dir.path());
            session.latest_unknown = false;
            session.transcript_behind = None;
            let client = PlacementRunner::direct();
            stop_a_summary_for_placement(&mut session, &settings, &client).await;
            // Only the durable hold remains after a module restart.
            session.account_wait = None;

            let answer = session.switch_wrapup_start(&settings);
            assert!(
                matches!(
                    answer,
                    Ok(crate::session::wrapup_switch::SwitchWrapup::Scheduled { .. })
                ),
                "wrapup.start answers scheduled like a spend-limit wait: {answer:?}"
            );
            assert!(
                session.wrapup_summary_due(&settings).is_none(),
                "the wrap-up's run waits out the ten minutes rather than looping"
            );
            session.restore_wrapup_retry_schedule(NOW);
            assert!(session
                .wrapup_retry_deadline()
                .is_some_and(|d| d.at_ms >= NOW + HOLD_MS));

            // A retry that was due before the pause began waits, too.
            let mut saved = serde_json::to_value(&session.wrapup_retry).unwrap();
            saved["next"]["at_ms"] = json!(NOW + 1);
            session.wrapup_retry = serde_json::from_value(saved.clone()).unwrap();
            let early = session.wrapup_retry_deadline().unwrap();
            assert!(session
                .fire_wrapup_retry(&settings, early, NOW + 1)
                .is_none());
            let after = serde_json::to_value(&session.wrapup_retry).unwrap();
            assert_eq!(after["tries"], saved["tries"]);
            assert!(after["next"]["at_ms"].as_i64() >= Some(NOW + HOLD_MS));
        })
        .await;
}

/// Alfonso stops a harness switch at a spending limit, and its wrap-up stays.
/// When the person raises the limit and switches again, the module looks at the
/// limit again instead of answering with the refusal from before.
#[tokio::test(start_paused = true)]
async fn each_switch_asks_again_whether_the_spending_limit_holds() {
    use crate::session::wrapup_switch::SwitchWrapup;
    TEST_NOW_MS
        .scope(NOW, async {
            let dir = tempfile::tempdir().unwrap();
            let (mut session, settings) = head_session(dir.path());
            session.latest_unknown = false;
            session.transcript_behind = None;
            let client = PlacementRunner::direct();
            let limited = || {
                let detail = json!({"limit": {"scope": "overall", "period": "day",
                    "limit_nanos": 1, "spent_nanos": 1, "resets_at_ms": NOW + 7_200_000}});
                AccountWait::of_refusal(
                    "spend_limit_reached",
                    Some(&detail),
                    SendKind::TurnOne,
                    now_ms(),
                )
                .unwrap()
            };
            let on = |session: &Session| {
                session.summarizer_projection().row(NOW)["summarizer"]["on"].clone()
            };
            session.account_refused(limited());
            for first in [true, false] {
                assert_eq!(on(&session), "spend_limit");
                assert!(session.wrapup_summary_due(&settings).is_none());
                let started = session.switch_wrapup_start(&settings).unwrap();
                assert!(
                    matches!(started, SwitchWrapup::Scheduled { fresh, .. } if fresh == first),
                    "{started:?}"
                );
                assert_eq!(on(&session), json!(null), "the answer isn't known yet");
                let job = session
                    .wrapup_summary_due(&settings)
                    .expect("the switch's run starts at once");
                assert!(job.ask_spend_limit_now);
                session
                    .summary_finished(
                        &client,
                        &settings,
                        Err(run::SummaryError::AccountWait(limited())),
                        now_ms(),
                    )
                    .await;
            }
            assert_eq!(on(&session), "spend_limit", "the limit still holds");
        })
        .await;
}
