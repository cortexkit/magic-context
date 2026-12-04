use super::*;
use crate::search::background::Background;
use crate::summary::{run::SummaryError, telemetry};

#[derive(Clone, Copy, PartialEq, Debug)]
enum StopPoint {
    Never,
    FirstReport,
    RetryWait,
    BeforeSecondSend,
    SecondRun,
}

struct Attempt {
    invocation: Value,
    report: Value,
}

async fn after_first_error(
    class: &'static str,
    followup: Followup,
    stop: StopPoint,
    first_usage: bool,
) -> Attempt {
    let (mut session, client, settings) = turn();
    let request = start_lift(&mut session, &settings);
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
    session.db = Some(db.clone());
    let sessions = Arc::new(Sessions::default());
    let mut probe = Probe::new(
        Script::FirstError(class, followup),
        session.index.entries().to_vec(),
    );
    probe.first_usage = first_usage;
    probe.hold_second_send = stop == StopPoint::BeforeSecondSend;
    probe
        .hold_report
        .store(stop == StopPoint::FirstReport, Ordering::SeqCst);
    let probe = Arc::new(probe);
    let writer = Background::new(probe.clone(), db.path.clone(), db.message_index.clone());
    let record = telemetry::Record::start(writer.historian_writer(), request.session.clone(), None);
    let mut work = tokio::spawn({
        let (probe, sessions, request, db) =
            (probe.clone(), sessions.clone(), request.clone(), db.clone());
        async move {
            let run = run::run_tracked(probe.as_ref(), Some(&db), &request, Some(record));
            sessions
                .track(&request.session, Kind::Summary, None, run)
                .await
        }
    });
    let ready = match stop {
        StopPoint::Never => None,
        StopPoint::FirstReport => Some(&probe.report_started),
        StopPoint::RetryWait => Some(&probe.first_read),
        StopPoint::BeforeSecondSend | StopPoint::SecondRun => Some(&probe.second_work),
    };
    if let Some(ready) = ready {
        tokio::select! {
            () = ready.notified() => {},
            result = &mut work => panic!("{stop:?}: returned {result:?} before the stop point"),
        }
        let answer = sessions
            .stop(request.session.clone(), "stop-fallback".into())
            .await;
        let (id, outcome, reason) = match (stop, followup) {
            (StopPoint::SecondRun, Followup::RefusesCancel | Followup::ErrorsOnCancel) => {
                (Some("run-2"), "could_not_stop", Some("Cancel was refused"))
            }
            (StopPoint::SecondRun, Followup::Active) => (Some("run-2"), "stopped", None),
            _ => (None, "stopped", None),
        };
        assert_eq!(answer.items.len(), 1);
        let item = &answer.items[0];
        assert_eq!(item.kind, "summary");
        assert_eq!(
            (
                item.id.as_deref(),
                item.outcome.as_str(),
                item.reason.as_deref()
            ),
            (id, outcome, reason)
        );
        probe.report_release.notify_one();
        probe.second_send_release.notify_one();
    }

    let result = work.await.unwrap();
    match (stop, followup, &result) {
        (StopPoint::Never, Followup::Queued, Err(SummaryError::PaidThenWait { error, wait })) => {
            assert!(error.starts_with("the run ended error: the first run failed on its own"));
            assert_eq!(
                wait.code,
                cortexkit_role_llm_runner::send::states::NOT_DELIVERED
            );
        }
        (StopPoint::SecondRun, _, Err(SummaryError::SessionStopped(_)))
        | (StopPoint::Never, Followup::Completes, Ok(Some(_))) => {}
        (_, _, Err(SummaryError::Failed(error))) if stop != StopPoint::SecondRun => {
            let text = if stop == StopPoint::Never && followup != Followup::Queued {
                "the run did not finish in time"
            } else {
                "the run ended error: the first run failed on its own"
            };
            assert!(error.starts_with(text), "{stop:?}: {error}");
        }
        _ => panic!("{stop:?}: unexpected result {result:?}"),
    }
    let last_error = match &result {
        Err(SummaryError::Failed(error) | SummaryError::PaidThenWait { error, .. }) => {
            Some(error.clone())
        }
        _ => None,
    };
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert_eq!(session.app.failures, u64::from(last_error.is_some()));
    assert_eq!(session.app.failures_since_success, session.app.failures);
    assert_eq!(session.app.last_error, last_error);
    assert_eq!(
        session.app.last_error_at_ms,
        last_error.map(|_| session.clock())
    );
    if followup == Followup::Queued {
        assert_eq!(
            session
                .account_wait
                .as_ref()
                .map(|wait| wait.refusal.code.as_str()),
            Some(cortexkit_role_llm_runner::send::states::NOT_DELIVERED),
        );
    }
    if stop == StopPoint::SecondRun {
        assert_eq!(probe.sends.load(Ordering::SeqCst), 2);
        let log = probe.log.lock().unwrap();
        let cleanup: Vec<_> = log
            .iter()
            .filter(|line| line.starts_with("cancel ") || line.starts_with("retract "))
            .collect();
        assert_eq!(
            cleanup,
            &[if followup == Followup::Queued {
                "retract queued-2"
            } else {
                "cancel run-2"
            }]
        );
    } else if stop != StopPoint::Never {
        assert_eq!(probe.sends.load(Ordering::SeqCst), 1);
    }
    assert_eq!(writer.historian_idle().await, Some(Ok(())));
    let invocation = telemetry::first_invocation(&db, &request.session);
    assert_eq!(invocation["task"], "turn_one");
    assert_eq!(invocation["status"], "failed");
    assert_eq!(invocation["error"], class);
    assert_eq!(invocation["provider_id"], "test");
    assert_eq!(invocation["model_id"], "model-1");
    assert_eq!(
        invocation["input_tokens"],
        if first_usage { 100 } else { 0 }
    );
    let mut report = probe.reports.lock().unwrap()[0].clone();
    assert_eq!(report["decision_id"], "decision-1");
    if first_usage {
        assert!(report["usage"]["run_id"]
            .as_str()
            .unwrap()
            .ends_with(":turn1"));
        assert_eq!(report["usage"]["input_tokens"], 100);
        assert_eq!(report["usage"]["output_tokens"], 10);
        assert_eq!(report["usage"]["cached_input_tokens"], 20);
        assert_eq!(report["usage"]["cache_write_tokens"], 5);
    }
    if class == "transient" && matches!(stop, StopPoint::Never | StopPoint::SecondRun) {
        // A retry shares its route decision. Usage still belongs to the first
        // run, but the decision's outcome reflects the whole retry sequence.
        assert_eq!(
            report.as_object_mut().unwrap().remove("outcome").unwrap(),
            if stop == StopPoint::SecondRun {
                "cancelled"
            } else {
                "failed"
            }
        );
    } else {
        assert_eq!(report["outcome"], "failed");
    }
    Attempt { invocation, report }
}

async fn stopped_second_run(class: &'static str, followup: Followup) -> Attempt {
    let stopped = after_first_error(class, followup, StopPoint::SecondRun, true).await;
    let deadline = after_first_error(class, followup, StopPoint::Never, true).await;
    assert_eq!(stopped.invocation, deadline.invocation);
    assert_eq!(stopped.report, deadline.report);
    stopped
}

#[tokio::test(start_paused = true)]
async fn stop_session_fb1_live_fallback_accepted() {
    let stopped = stopped_second_run("permanent", Followup::Active).await;
    let completed =
        after_first_error("permanent", Followup::Completes, StopPoint::Never, true).await;
    assert_eq!(stopped.invocation, completed.invocation);
    assert_eq!(stopped.report, completed.report);
}

#[tokio::test(start_paused = true)]
async fn stop_session_fb2_live_fallback_refused() {
    stopped_second_run("permanent", Followup::RefusesCancel).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_fb3_live_fallback_cancel_error() {
    stopped_second_run("permanent", Followup::ErrorsOnCancel).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_fb4_queued_fallback_withdrawn() {
    stopped_second_run("permanent", Followup::Queued).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_rt2_live_retry_accepted() {
    stopped_second_run("transient", Followup::Active).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_rt3_live_retry_refused() {
    stopped_second_run("transient", Followup::RefusesCancel).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_b1_between_routes_keeps_provider_error() {
    after_first_error("permanent", Followup::Active, StopPoint::FirstReport, false).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_g3_barred_fallback_send_keeps_provider_error() {
    after_first_error(
        "permanent",
        Followup::Active,
        StopPoint::BeforeSecondSend,
        false,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_rt1_g4_retry_wait_keeps_transient_error() {
    after_first_error("transient", Followup::Active, StopPoint::RetryWait, false).await;
}

#[tokio::test(start_paused = true)]
async fn stop_session_g5_barred_retry_send_keeps_transient_error() {
    after_first_error(
        "transient",
        Followup::Active,
        StopPoint::BeforeSecondSend,
        false,
    )
    .await;
}
