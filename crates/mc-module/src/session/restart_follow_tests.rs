//! A session set up in a new module process follows the first turn an
//! earlier process sent for it, as its one summary run.

use super::*;
use crate::memory_profile::desk_tests;
use crate::summary::run::account_wait_send_tests::{Answer, Client};
use crate::summary::two_pass::turn_one;

fn session(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, settings) = super::super::lifecycle_tests::head_fixture(dir);
    session.set_memory_context(desk_tests::context());
    session.summaries = Default::default();
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| conn.execute("DELETE FROM compartments", []))
        .unwrap();
    (session, settings)
}

/// Keep a first turn over messages 1 to 4 whose run the runner named, as an
/// earlier module process leaves it.
fn keep_dispatched(session: &Session) {
    keep_dispatched_as(session, false, false);
}

/// [`keep_dispatched`], for a run that was (`wrapup`) a "Summarize history"
/// attempt and whose timer firing charged a try (`charged_retry`).
fn keep_dispatched_as(session: &Session, wrapup: bool, charged_retry: bool) {
    let pack =
        crate::summary::prompts::SummaryPrompts::for_context(session.memory_context.as_ref())
            .unwrap()
            .categories
            .pack()
            .map(str::to_owned);
    let shape = turn_one::Shape {
        chunk_tokens: 10_000,
        memory_enabled: true,
        route_key: "test/model".into(),
        child_harness: session.key.harness.clone(),
        context_window: 400_000,
        output_tokens: 32_000,
        memory_pack: pack,
        source_digest: "digest".into(),
        wrapup,
        charged_retry,
        ..turn_one::Shape::default()
    };
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| -> rusqlite::Result<()> {
            let send = turn_one::allocate(
                conn,
                &turn_one::SendInput {
                    project: session.writable_memory_level().unwrap(),
                    session: &session.key.session,
                    harness: &session.key.harness,
                    carrier: &format!("ck-mc:{}", session.key.runner),
                    chunk: (1, 4),
                    model: serde_json::json!({"provider": "test", "model": "model", "variant": null, "decision": "d"}),
                    child: "child",
                    shape: &shape,
                },
                run::now_ms(),
            )?;
            turn_one::dispatched(
                conn,
                &send.stage_key,
                "child",
                "run-1",
                "identity",
                &turn_one::Sent::default(),
            )?;
            conn.execute(
                "UPDATE memory_stage_attempts SET request_json = json_set(request_json, '$.moduleRun', 'an earlier process')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    // A new process starts: it reads which chats have one open.
    crate::summary::follow::read_at_start(session.db.as_ref().unwrap());
}

fn visits(session: &Session) -> Option<i64> {
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
                "SELECT json_extract(request_json, '$.recoveryVisits') FROM memory_stage_attempts",
                [],
                |row| row.get(0),
            )
        })
        .unwrap()
}

#[tokio::test]
async fn a_session_set_up_after_a_restart_follows_its_first_turn_as_its_summary_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let request = session
        .restart_follow(&settings)
        .expect("the record is followed");
    assert!(request.follow.is_some());
    assert_eq!((request.from, request.until), (1, 5));
    assert!(
        session.summarizing,
        "no ordinary run starts beside the follow"
    );
    assert_eq!(visits(&session), Some(1));
    assert!(session.restart_follow(&settings).is_none());
}

#[tokio::test]
async fn a_session_already_summarizing_starts_no_follow() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    session.summarizing = true;
    assert!(session.restart_follow(&settings).is_none());
    assert_eq!(visits(&session), None, "the record is not touched");
}

#[tokio::test]
async fn a_follow_with_nothing_to_publish_leaves_the_next_pass_free_to_send() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let _request = session.restart_follow(&settings).unwrap();
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert!(!session.summarizing);
    assert!(session.no_progress.is_none());
    // An ordinary run that found nothing does hold the next one back.
    let _request = session.begin_summary(&settings, 1, 5, false, false);
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert!(session.no_progress.is_some());
}

#[tokio::test]
async fn a_chat_set_up_twice_in_one_process_looks_its_record_up_once() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let first = session
        .restart_follow(&settings)
        .expect("followed at the first Setup");
    // The follow ended with the run's outcome still unknown: the record
    // stays open for a later process.
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    drop(first);
    assert!(
        session.restart_follow(&settings).is_none(),
        "the second Setup follows nothing"
    );
    assert_eq!(visits(&session), Some(1), "and reads no record again");
}

#[tokio::test]
async fn a_wrapup_saved_before_a_restart_waits_for_the_followed_run() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    let last = session.index.entries().last().unwrap();
    let target = crate::session::wrapup::Target {
        until: last.ordinal + 1,
        last_mid: last.mid.clone(),
    };
    // Restored from the store at Setup, as a new process restores it.
    session.wrapup_target = Some(target.clone());
    keep_dispatched(&session);
    let _request = session
        .restart_follow(&settings)
        .expect("the record is followed");
    assert!(
        session.wrapup_summary_due(&settings).is_none(),
        "no wrap-up run starts beside the followed one"
    );
    session
        .summary_finished(&client, &settings, Ok(None), 1)
        .await;
    assert_eq!(
        session.wrapup_target,
        Some(target),
        "the wrap-up still waits for its summary"
    );
}

/// What the end of a run leaves for the wrap-up: its retry state and the
/// summarizer status the apps read.
fn wrapup_state(session: &mut Session, now: i64) -> serde_json::Value {
    serde_json::json!({
        "retry": serde_json::to_value(session.wrapup_retry.as_ref()).unwrap(),
        "attempt": session.wrapup_attempt,
        "status": session.summarizer_projection().row(now),
    })
}

/// A wait for an account the run met.
fn wait_until(until_ms: i64) -> crate::summary::account_wait::AccountWait {
    crate::summary::account_wait::AccountWait {
        at_ms: crate::summary::account_wait::now_ms(),
        until_ms,
        code: "account_limit_exhausted".into(),
        send: crate::summary::account_wait::SendKind::TurnOne,
        refusal: None,
        cause: crate::summary::account_wait::Cause::AccountLimit,
        person_ending: None,
    }
}

const NOW: i64 = 100_000;

/// A "Summarize history" of the whole transcript, saved with its retry
/// timer armed, as a session holds it once the command was accepted.
fn with_wrapup(session: &mut Session) {
    let last = session.index.entries().last().unwrap();
    session.wrapup_target = Some(crate::session::wrapup::Target {
        until: last.ordinal + 1,
        last_mid: last.mid.clone(),
    });
    session.wrapup_retry = Some(crate::session::wrapup_retry::Retry::new(NOW));
    session.wrapup_timer_ready = true;
    session.restore_wrapup_retry_schedule(NOW);
}

/// How the wrap-up's run is started in [`end_sent_and_followed`].
#[derive(Clone, Copy, Debug)]
enum Started {
    /// The wrap-up's retry timer fired and charged a try.
    ByTimer,
    /// An ordinary pass, no wrap-up attempt.
    Ordinary,
}

/// Start the run as `started` says, in `session`: the request the run is sent
/// with.
fn start(session: &mut Session, settings: &Settings, started: Started) -> run::Request {
    match started {
        Started::ByTimer => {
            let deadline = session.wrapup_retry_deadline().expect("an armed timer");
            session
                .fire_wrapup_retry(settings, deadline, deadline.at_ms)
                .expect("the timer starts a run")
        }
        Started::Ordinary => session.begin_summary(settings, 1, 5, false, false),
    }
}

/// End one run with `result`, once in the process that sent it and once in
/// a later process that follows it after a restart, and return what each
/// leaves for the wrap-up. The later process restores the chat's saved
/// state and finds the send record the earlier one kept, with the flags the
/// run was sent with.
async fn end_sent_and_followed(
    started: Started,
    result: fn() -> Result<Option<run::Summarized>, run::SummaryError>,
) -> (serde_json::Value, serde_json::Value) {
    let client = Client::new(Answer::RefuseSend);
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            // The process that sent the run sees it end.
            let sent_dir = tempfile::tempdir().unwrap();
            let (mut sent, settings) = session(sent_dir.path());
            with_wrapup(&mut sent);
            let _request = start(&mut sent, &settings, started);
            sent.summary_finished(&client, &settings, result(), NOW)
                .await;
            let by_sender = wrapup_state(&mut sent, NOW);
            // The same run, sent by a process that stopped before its end.
            let old_dir = tempfile::tempdir().unwrap();
            let (mut old, _) = session(old_dir.path());
            with_wrapup(&mut old);
            let request = start(&mut old, &settings, started);
            // A new process restores the chat and follows the run.
            let new_dir = tempfile::tempdir().unwrap();
            let (mut new, _) = session(new_dir.path());
            new.restore(old.durable());
            // Setup reads the index and arms the wrap-up's timer.
            new.index_ready = old.index_ready;
            new.wrapup_timer_ready = true;
            keep_dispatched_as(
                &new,
                request.trigger == Some("wrapup"),
                request.charged_retry,
            );
            let _follow = new.restart_follow(&settings).expect("the run is followed");
            new.summary_finished(&client, &settings, result(), NOW)
                .await;
            (by_sender, wrapup_state(&mut new, NOW))
        })
        .await
}

fn tries(state: &serde_json::Value) -> &serde_json::Value {
    &state["retry"]["tries"]
}

/// A followed \"Summarize history\" run that is stopped leaves the saved mark
/// that keeps the wrap-up's timer off, and the paused state, as the stop of
/// the sent run does.
#[tokio::test(start_paused = true)]
async fn a_followed_wrapup_run_that_is_stopped_leaves_the_saved_mark() {
    let (sent, followed) = end_sent_and_followed(Started::ByTimer, || {
        Err(run::SummaryError::SessionStopped(Box::new(
            run::SummaryError::Failed("stopped".into()),
        )))
    })
    .await;
    assert_eq!(followed["retry"]["stopped"], true, "{followed}");
    assert_eq!(followed["status"]["summarizer"]["state"], "paused");
    assert_eq!(sent, followed);
}

/// A followed run whose timer firing charged a try and that meets a wait
/// without using the model gives the try back once, as the sent run does.
#[tokio::test(start_paused = true)]
async fn a_followed_timer_run_that_met_a_free_wait_gives_its_try_back_once() {
    let (sent, followed) = end_sent_and_followed(Started::ByTimer, || {
        Err(run::SummaryError::AccountWait(wait_until(NOW + 60_000)))
    })
    .await;
    assert_eq!(tries(&followed), 0, "{followed}");
    assert_eq!(sent, followed);
}

/// A followed timer run that used the model and then met a wait keeps the
/// one try its firing charged: it counts once toward the six.
#[tokio::test(start_paused = true)]
async fn a_followed_timer_run_that_met_a_paid_wait_counts_once_toward_six() {
    let (sent, followed) = end_sent_and_followed(Started::ByTimer, || {
        Err(run::SummaryError::PaidThenWait {
            error: "paid".into(),
            wait: wait_until(NOW + 60_000),
        })
    })
    .await;
    assert_eq!(tries(&followed), 1, "{followed}");
    assert_eq!(sent, followed);
}

/// A followed ordinary run sets no mark on a stop and touches no wrap-up
/// counter.
#[tokio::test(start_paused = true)]
async fn a_followed_ordinary_run_that_is_stopped_sets_no_wrapup_mark() {
    let (sent, followed) = end_sent_and_followed(Started::Ordinary, || {
        Err(run::SummaryError::SessionStopped(Box::new(
            run::SummaryError::Failed("stopped".into()),
        )))
    })
    .await;
    assert_eq!(followed["retry"]["stopped"], false, "{followed}");
    assert_eq!(tries(&followed), 0, "{followed}");
    assert_eq!(sent, followed);
}

/// A followed run that found nothing usable still wakes the wrap-up it kept
/// from starting, as any run in flight that did not publish, and records no
/// lack of progress against the history.
#[tokio::test(start_paused = true)]
async fn a_followed_run_given_up_still_wakes_the_wrapup_and_records_no_lack_of_progress() {
    let client = Client::new(Answer::RefuseSend);
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    crate::summary::account_wait::TEST_NOW_MS
        .scope(NOW, async {
            with_wrapup(&mut session);
            keep_dispatched(&session);
            let _follow = session.restart_follow(&settings).unwrap();
            assert!(
                session.wrapup_retry_deadline().is_none(),
                "a run is in flight"
            );
            session
                .summary_finished(&client, &settings, Ok(None), NOW)
                .await;
            assert!(session.no_progress.is_none());
            assert!(
                session.wrapup_retry_deadline().is_some(),
                "the wrap-up gets its wake-up"
            );
        })
        .await;
}

/// The send record says the run was a wrap-up attempt, but the chat's saved
/// state holds no wrap-up: the run is followed as an ordinary run.
#[tokio::test]
async fn a_followed_wrapup_run_without_a_saved_wrapup_ends_as_an_ordinary_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched_as(&session, true, true);
    let log = crate::test_log::capture();
    let _follow = session.restart_follow(&settings).expect("followed");
    assert!(!session.wrapup_attempt);
    assert!(!session.wrapup_charged_retry);
    assert!(log
        .text()
        .contains("a followed wrap-up run has no wrap-up saved to count for"));
}

/// The status the apps read while a run is followed is a running summarizer,
/// as for a sent run in flight. A chat read cold before its Setup shows no
/// run: the follow starts at Setup, and the cold read knows nothing of the
/// run the earlier process sent.
#[tokio::test]
async fn a_followed_run_reads_as_running_and_a_cold_chat_before_setup_shows_no_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = session(dir.path());
    keep_dispatched(&session);
    let path = dir.path().join("sessions-cold.db");
    let store = crate::store::Store::open(&path).unwrap();
    store.save(&session.key, &session.durable()).unwrap();
    let cold = crate::app_read::AppRead::new(Some(path), None)
        .read(
            "session_data.read",
            serde_json::json!({"session": session.key, "section": "summarizer"}),
        )
        .await
        .unwrap();
    assert_ne!(cold["row"]["summarizer"]["state"], "running", "{cold}");
    let _follow = session.restart_follow(&settings).unwrap();
    assert_eq!(
        session.summarizer_projection().row(NOW)["summarizer"]["state"],
        "running"
    );
}

/// Three fixed sequences of six charged timer runs that each use the model
/// and then meet a wait, with a restart during the first, third or sixth:
/// the run in flight is followed, and the wrap-up allows six such runs in
/// all, not one more. (No generated-sequence test of the six-run bound is
/// available to insert restarts into.)
#[tokio::test(start_paused = true)]
async fn six_paid_timer_runs_with_a_restart_among_them_allow_no_seventh() {
    let client = Client::new(Answer::RefuseSend);
    for restart_at in [1, 3, 6] {
        crate::summary::account_wait::TEST_NOW_MS
            .scope(NOW, async {
                let dir = tempfile::tempdir().unwrap();
                let (mut chat, settings) = session(dir.path());
                with_wrapup(&mut chat);
                let paid = |at: i64| {
                    Err(run::SummaryError::PaidThenWait {
                        error: "paid".into(),
                        wait: wait_until(at + 30_000),
                    })
                };
                // The first run, before any timer.
                let _ = chat.begin_summary(&settings, 1, 5, false, false);
                chat.wrapup_attempt = true;
                chat.summary_finished(&client, &settings, paid(NOW), NOW)
                    .await;
                for run in 1..=6 {
                    let deadline = chat
                        .wrapup_retry_deadline()
                        .unwrap_or_else(|| panic!("run {run} after a restart at {restart_at}"));
                    let request = chat
                        .fire_wrapup_retry(&settings, deadline, deadline.at_ms)
                        .unwrap_or_else(|| {
                            panic!("run {run} (restart at {restart_at}) did not start")
                        });
                    if run == restart_at {
                        // A restart: the chat keeps what it saved (its
                        // wrap-up and retry state), and the new process
                        // knows nothing of the run in flight until it finds
                        // the send record at Setup.
                        chat.summarizing = false;
                        chat.wrapup_attempt = false;
                        chat.wrapup_charged_retry = false;
                        chat.reservation = None;
                        chat.run_start = None;
                        keep_dispatched_as(
                            &chat,
                            request.trigger == Some("wrapup"),
                            request.charged_retry,
                        );
                        let _follow = chat.restart_follow(&settings).expect("followed");
                    }
                    chat.summary_finished(&client, &settings, paid(deadline.at_ms), deadline.at_ms)
                        .await;
                }
                assert!(
                    chat.wrapup_retry_deadline().is_none(),
                    "a seventh paid run is not allowed (restart at {restart_at})"
                );
                assert!(chat.wrapup_target.is_some());
            })
            .await;
    }
}
