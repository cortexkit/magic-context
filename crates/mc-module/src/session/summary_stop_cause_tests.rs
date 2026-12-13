//! A stop can race a real failure without becoming that failure's cause.

use super::*;
use crate::client::{Child, ChildCancel, ClientError, RunnerClient};
use crate::routing::Router;
use crate::stop_session::{Kind, Sessions};
use crate::summary::run::never_ran_tests::{active, Client as Base};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{
    states, FinalMessage, RunError, RunResult, RunResultRequest, RunStatus, RunStatusRequest,
};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_llm_runner::usage::RunUsage;
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[path = "summary_stop_fallback_tests.rs"]
mod fallback_tests;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Followup {
    Active,
    RefusesCancel,
    ErrorsOnCancel,
    Queued,
    Completes,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Script {
    /// Every run ends in a provider error on its first read.
    FailEveryRun,
    /// The run reads active until a status read, which says it ended in
    /// error; the result read after that is the error.
    FailSeenByStatus,
    /// The run stays active; the cancel is refused.
    CancelRefused,
    /// The run stays active and the cancel never answers.
    CancelUnanswered,
    /// The run stays active; the cancel is accepted.
    CancelAccepted,
    FirstError(&'static str, Followup),
}

struct Probe {
    base: Base,
    script: Script,
    sends: AtomicUsize,
    reads: AtomicUsize,
    first_read: tokio::sync::Notify,
    second_work: tokio::sync::Notify,
    hold_second_send: bool,
    second_send_release: tokio::sync::Notify,
    first_usage: bool,
    second_prompt: Mutex<Option<String>>,
    status_seen: AtomicBool,
    hold_report: AtomicBool,
    report_started: tokio::sync::Notify,
    report_release: tokio::sync::Notify,
    log: Mutex<Vec<String>>,
    reports: Mutex<Vec<Value>>,
}

impl Probe {
    fn new(script: Script, entries: Vec<cortexkit_role_compaction::read::Entry>) -> Self {
        Self {
            base: Base::new(vec![active()], vec![]).with_entries(entries),
            script,
            sends: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            first_read: tokio::sync::Notify::new(),
            second_work: tokio::sync::Notify::new(),
            hold_second_send: false,
            second_send_release: tokio::sync::Notify::new(),
            first_usage: false,
            second_prompt: Mutex::default(),
            status_seen: AtomicBool::new(false),
            hold_report: AtomicBool::new(false),
            report_started: tokio::sync::Notify::new(),
            report_release: tokio::sync::Notify::new(),
            log: Mutex::new(Vec::new()),
            reports: Mutex::default(),
        }
    }
    fn note(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        if log.last() != Some(&line) {
            log.push(line);
        }
    }
    fn failed(run_id: String) -> RunResult {
        RunResult::new(run_id, states::ERROR).with_error(RunError::new(
            "permanent",
            "the model failed on its own",
            "provider_error",
        ))
    }
}

impl RunnerClient for Probe {
    async fn child_temperature(&self, _: &Child) -> bool {
        if self.hold_second_send && self.sends.load(Ordering::SeqCst) == 1 {
            self.second_work.notify_one();
            self.second_send_release.notified().await;
        }
        false
    }
    async fn child_cache_policy(&self, _: &Child) -> bool {
        true
    }
    async fn child_session_class(&self, _: &Child) -> bool {
        true
    }
    async fn child_session_retention(
        &self,
        _: &Child,
    ) -> Option<crate::runner_capabilities::SessionRetention> {
        Some(crate::runner_capabilities::SessionRetention { max_days: Some(7) })
    }
    async fn read(
        &self,
        session: &SessionRef,
        request: ReadRequest,
    ) -> Result<ReadPage, ClientError> {
        self.base.read(session, request).await
    }
    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!()
    }
    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!()
    }
    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!()
    }
    async fn send_child(&self, _: &Child, request: SendRequest) -> Result<SendReply, ClientError> {
        let n = self.sends.fetch_add(1, Ordering::SeqCst) + 1;
        self.note(format!("send {} -> run-{n}", request.send_id));
        if n >= 2 && matches!(self.script, Script::FirstError(_, Followup::Queued)) {
            self.second_work.notify_one();
            let mut reply = SendReply::new("pending");
            reply.submission_id = Some("queued-2".into());
            return Ok(reply);
        }
        if n == 2 && matches!(self.script, Script::FirstError(_, Followup::Completes)) {
            *self.second_prompt.lock().unwrap() = request.prompt;
        }
        Ok(SendReply::new(states::ACTIVE).with_run_id(format!("run-{n}")))
    }
    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.note(format!("result {}", request.run_id));
        if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
            self.first_read.notify_one();
        }
        Ok(match self.script {
            Script::FirstError(class, _) if request.run_id == "run-1" => {
                let mut result = RunResult::new(request.run_id, states::ERROR).with_error(
                    RunError::new(class, "the first run failed on its own", "provider_error"),
                );
                if self.first_usage {
                    let mut usage = RunUsage::new();
                    usage.input_tokens = Some(100);
                    usage.output_tokens = Some(10);
                    usage.cached_input_tokens = Some(20);
                    usage.cache_write_tokens = Some(5);
                    result.usage = Some(usage);
                }
                result
            }
            Script::FirstError(_, Followup::Completes) if request.run_id == "run-2" => {
                let mut result = RunResult::new(request.run_id, states::COMPLETED);
                let prompt = self.second_prompt.lock().unwrap();
                result.final_message = Some(FinalMessage {
                    ordinal: 1,
                    mid: "answer".into(),
                    text: mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(
                        prompt.as_deref().unwrap(),
                    )),
                });
                result
            }
            Script::FirstError(..) if request.run_id == "run-2" => {
                self.second_work.notify_one();
                RunResult::new(request.run_id, states::ACTIVE)
            }
            Script::FailEveryRun => Self::failed(request.run_id),
            Script::FailSeenByStatus if self.status_seen.load(Ordering::SeqCst) => {
                Self::failed(request.run_id)
            }
            _ => RunResult::new(request.run_id, states::ACTIVE),
        })
    }
    async fn child_status(
        &self,
        _: &Child,
        request: RunStatusRequest,
    ) -> Result<RunStatus, ClientError> {
        self.note(format!("status {:?}", request.run_id));
        match self.script {
            Script::FailSeenByStatus => {
                self.status_seen.store(true, Ordering::SeqCst);
                Ok(RunStatus::new(states::ERROR))
            }
            _ => Err(ClientError::new("run.status unavailable")),
        }
    }
    async fn cancel_child_run_outcome(
        &self,
        _: &Child,
        run_id: &str,
    ) -> Result<ChildCancel, ClientError> {
        self.note(format!("cancel {run_id}"));
        Ok(match self.script {
            Script::CancelRefused | Script::FirstError(_, Followup::RefusesCancel) => {
                ChildCancel::Refused
            }
            Script::FirstError(_, Followup::ErrorsOnCancel) => {
                return Err(ClientError::new("run.cancel failed"));
            }
            Script::CancelUnanswered => std::future::pending().await,
            _ => ChildCancel::Accepted,
        })
    }

    async fn retract_child_send(
        &self,
        _: &Child,
        submission: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        self.note(format!("retract {submission}"));
        Ok(crate::client::ChildRetract::Retracted)
    }
}

impl Router for Probe {
    async fn select(
        &self,
        request: SelectRequest,
    ) -> Result<SelectAnswer, crate::routing::RouteError> {
        let answer = self.base.select(request).await;
        if let Ok(answer) = &answer {
            self.note(format!("select {}", answer.decision_id));
        }
        answer
    }
    async fn report(&self, request: ReportRequest) {
        let body = serde_json::to_value(&request).unwrap();
        self.note(format!(
            "report {} {}",
            body["decision_id"], body["outcome"]
        ));
        self.reports.lock().unwrap().push(body);
        if self.hold_report.swap(false, Ordering::SeqCst) {
            self.report_started.notify_one();
            self.report_release.notified().await;
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum StopAt {
    Never,
    FirstRead,
    FirstReport,
}

#[tokio::test(start_paused = true)]
async fn stop_session_real_failures_around_a_stop() {
    use crate::summary::run::SummaryError;

    for (name, script, stop_at, reply, sends, failed, own_error) in [
        (
            "B0",
            Script::FailEveryRun,
            StopAt::Never,
            None,
            3,
            true,
            true,
        ),
        (
            "B1",
            Script::FailEveryRun,
            StopAt::FirstReport,
            Some(("stopped", None)),
            1,
            true,
            true,
        ),
        (
            "B2",
            Script::FailSeenByStatus,
            StopAt::FirstRead,
            Some(("already_finished", Some("run-1"))),
            1,
            true,
            true,
        ),
        (
            "B2-deadline",
            Script::FailSeenByStatus,
            StopAt::Never,
            None,
            1,
            true,
            true,
        ),
        (
            "A0",
            Script::CancelRefused,
            StopAt::Never,
            None,
            1,
            true,
            false,
        ),
        (
            "A1",
            Script::CancelRefused,
            StopAt::FirstRead,
            Some(("could_not_stop", Some("run-1"))),
            1,
            false,
            false,
        ),
        (
            "A1-unanswered",
            Script::CancelUnanswered,
            StopAt::FirstRead,
            Some(("could_not_stop", Some("run-1"))),
            1,
            false,
            false,
        ),
        (
            "C0",
            Script::CancelAccepted,
            StopAt::FirstRead,
            Some(("stopped", Some("run-1"))),
            1,
            false,
            false,
        ),
    ] {
        let capture = crate::test_log::capture();
        let (mut session, client, settings) = turn();
        let request = start_lift(&mut session, &settings);
        let spent = session.drain.spent;
        let probe = Arc::new(Probe::new(script, session.index.entries().to_vec()));
        probe
            .hold_report
            .store(stop_at == StopAt::FirstReport, Ordering::SeqCst);
        let sessions = Arc::new(Sessions::default());
        let mut work = tokio::spawn({
            let (probe, sessions, request) = (probe.clone(), sessions.clone(), request.clone());
            async move {
                sessions
                    .track(
                        &request.session,
                        Kind::Summary,
                        None,
                        run::run(probe.as_ref(), None, &request),
                    )
                    .await
            }
        });
        if stop_at != StopAt::Never {
            let ready = if stop_at == StopAt::FirstReport {
                &probe.report_started
            } else {
                &probe.first_read
            };
            tokio::select! {
                () = ready.notified() => {},
                result = &mut work => panic!("{name} returned {result:?} too early"),
            }
            let answer = sessions
                .stop(request.session.clone(), "stop-cause".into())
                .await;
            assert_eq!(answer.items.len(), 1, "{name}");
            assert_eq!(
                Some((
                    answer.items[0].outcome.as_str(),
                    answer.items[0].id.as_deref()
                )),
                reply,
                "{name}"
            );
            probe.report_release.notify_one();
        }
        let result = work.await.unwrap();
        let error = match &result {
            Err(error) => error,
            _ => panic!("{name} expected an error: {result:?}"),
        };
        assert_eq!(
            matches!(error, SummaryError::Failed(_)),
            failed,
            "{name}: {error:?}"
        );
        assert_eq!(
            matches!(error, SummaryError::SessionStopped(_)),
            !failed,
            "{name}: {error:?}"
        );
        let shown = error.to_string();
        assert_eq!(
            shown.contains("the model failed on its own"),
            own_error,
            "{name}: {shown}"
        );
        assert_eq!(probe.sends.load(Ordering::SeqCst), sends, "{name}");
        if own_error {
            assert!(
                probe
                    .log
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|line| !line.contains("cancel ") && !line.contains("\"cancelled\"")),
                "{name}"
            );
        }
        session
            .summary_finished(&client, &settings, result, now_ms())
            .await;
        assert_eq!(session.app.failures, u64::from(failed), "{name}");
        assert_eq!(
            session.app.failures_since_success,
            u64::from(failed),
            "{name}"
        );
        assert_eq!(
            session.app.last_error.as_deref(),
            failed.then_some(shown.as_str()),
            "{name}"
        );
        assert_eq!(
            session.app.last_error_at_ms,
            failed.then_some(session.clock()),
            "{name}"
        );
        assert_eq!(session.drain.failure_at, session.clock(), "{name}");
        assert_eq!(session.drain.spent, spent, "{name}");
        let log = capture.text();
        assert_eq!(
            log.contains("ck-mc: session: summary failed"),
            failed,
            "{name}\n{log}"
        );
        if own_error {
            assert!(log.contains("the model failed on its own"), "{name}\n{log}");
        }
        assert_eq!(
            log.contains("ck-mc: session stop could not confirm cancellation"),
            name.starts_with("A1"),
            "{name}\n{log}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stop_session_stopped_then_unstopped_failure() {
    let (mut session, client, settings) = turn();
    let first = start_lift(&mut session, &settings);
    let sessions = Arc::new(Sessions::default());
    let probe = Arc::new(Probe::new(
        Script::CancelAccepted,
        session.index.entries().to_vec(),
    ));
    let mut work = tokio::spawn({
        let (probe, sessions, first) = (probe.clone(), sessions.clone(), first.clone());
        async move {
            sessions
                .track(
                    &first.session,
                    Kind::Summary,
                    None,
                    run::run(probe.as_ref(), None, &first),
                )
                .await
        }
    });
    tokio::select! {
        () = probe.first_read.notified() => {},
        result = &mut work => panic!("unexpected early result {result:?}"),
    }
    assert_eq!(
        sessions
            .stop(first.session.clone(), "stop-first".into())
            .await
            .items[0]
            .outcome,
        "stopped"
    );
    session
        .summary_finished(&client, &settings, work.await.unwrap(), now_ms())
        .await;
    assert_eq!(session.app.failures, 0);
    expire_drain_window(&mut session);
    let second = session
        .decide_notice(&settings)
        .summary
        .expect("next eligible pass");
    let failing = Probe::new(Script::FailEveryRun, session.index.entries().to_vec());
    let result = sessions
        .track(
            &second.session,
            Kind::Summary,
            None,
            run::run(&failing, None, &second),
        )
        .await;
    let Err(run::SummaryError::Failed(error)) = &result else {
        panic!("{result:?}")
    };
    assert!(error.contains("the model failed on its own"));
    session
        .summary_finished(&client, &settings, result, now_ms())
        .await;
    assert_eq!(session.app.failures, 1);
    assert_eq!(session.app.failures_since_success, 1);
    assert!(session
        .app
        .last_error
        .as_deref()
        .unwrap()
        .contains("the model failed on its own"));
}
