//! Replays of Model Runner's `broca-spending-placement-v1` recordings:
//! recognition by cause only, and stopping on one request with the
//! `NeverRan`-like hold instead of walking to the next model.

use super::account_wait::{AccountWait, SendKind, TEST_NOW_MS};
use super::placement::{self, CODE, HOLD_MS, SUMMARY_MESSAGE, TASK_MESSAGE};
use super::run::account_wait_send_tests;
use super::run::{run, Model, Summarized, SummaryError};
use crate::client::{Child, ChildCancel, ChildRetract, ClientError, RunnerClient};
use crate::routing::{self, Router};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{
    states, RunError, RunResult, RunResultRequest, RunStatus, RunStatusRequest,
};
use cortexkit_role_llm_runner::send::{states as send_states, SendReply, SendRequest};
use cortexkit_role_llm_runner::send_status::SendStatusRequest;
use cortexkit_role_routing::report::{Outcome, ReportRequest};
use cortexkit_role_routing::select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;

const SET: &str = "broca-spending-placement-v1";

pub(crate) fn recorded(name: &str) -> Value {
    let path = format!(
        "{}/testdata/{SET}/{name}.reply.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))).unwrap()
}

pub(crate) fn direct_refusal() -> ClientError {
    let path = format!(
        "{}/testdata/{SET}/placement.session.send.reply.json",
        env!("CARGO_MANIFEST_DIR")
    );
    crate::transport::send_refusal_from_wire_for_test(&std::fs::read(&path).unwrap())
}

pub(crate) fn direct_refusal_with_cause(cause: Option<&str>, message: &str) -> ClientError {
    let mut body = recorded("placement.session.send");
    body["message"] = json!(message);
    match cause {
        Some(cause) => body["detail"]["cause"] = json!(cause),
        None => {
            body["detail"].as_object_mut().unwrap().remove("cause");
        }
    }
    crate::transport::send_refusal_from_wire_for_test(&serde_json::to_vec(&body).unwrap())
}

pub(crate) fn run_result(case: &str) -> RunResult {
    serde_json::from_value(recorded(&format!("{case}.run.result"))["result"].clone()).unwrap()
}

pub(crate) fn run_status(case: &str) -> RunStatus {
    serde_json::from_value(recorded(&format!("{case}.run.status"))["result"].clone()).unwrap()
}

pub(crate) fn send_status_reply() -> SendReply {
    serde_json::from_value(recorded("placement.session.send_status")["result"].clone()).unwrap()
}

/// The `error` object of the `error` unit on the recorded `session.subscribe` stream.
pub(crate) fn stream_error() -> RunError {
    let path = format!(
        "{}/testdata/{SET}/placement.session.subscribe.frames.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    for line in text.lines() {
        let frame: Value = serde_json::from_str(line).unwrap();
        if frame["unit"]["type"].as_str() == Some("error") {
            return serde_json::from_value(frame["unit"]["error"].clone()).unwrap();
        }
    }
    panic!("no error unit in {path}");
}

fn pending_submission() -> SendReply {
    let mut reply = SendReply::new(send_states::PENDING);
    reply.submission_id = Some("sub-queued-placement".into());
    reply
}

/// A stand-in runner that serves the recorded answers in whichever order a
/// test scripts them, records every call, and completes any later fresh run
/// with a valid turn-one summary unless another result is scripted.
pub(crate) struct PlacementRunner {
    pub(crate) base: account_wait_send_tests::Client,
    pub(crate) send_answers: Mutex<VecDeque<Result<SendReply, ClientError>>>,
    pub(crate) send_status_answers: Mutex<VecDeque<Result<SendReply, ClientError>>>,
    pub(crate) results: Mutex<VecDeque<Result<RunResult, ClientError>>>,
    pub(crate) persistent_result_error: Option<ClientError>,
    pub(crate) statuses: Mutex<VecDeque<RunStatus>>,
    pub(crate) retracts: Mutex<VecDeque<ChildRetract>>,
    pub(crate) sends: Mutex<Vec<(Child, SendRequest)>>,
    pub(crate) selects: Mutex<Vec<SelectRequest>>,
    pub(crate) reports: Mutex<Vec<ReportRequest>>,
    pub(crate) cancels: Mutex<Vec<String>>,
    pub(crate) retracted: Mutex<Vec<String>>,
    pub(crate) result_reads: Mutex<usize>,
    pub(crate) status_reads: Mutex<usize>,
    pub(crate) send_status_reads: Mutex<Vec<String>>,
    wake_on_active: Option<crate::run_ends::RunEnds>,
}

impl PlacementRunner {
    pub(crate) fn new() -> Self {
        Self {
            base: account_wait_send_tests::Client::new(account_wait_send_tests::Answer::Completed),
            send_answers: Mutex::default(),
            send_status_answers: Mutex::default(),
            results: Mutex::default(),
            persistent_result_error: None,
            statuses: Mutex::default(),
            retracts: Mutex::default(),
            sends: Mutex::default(),
            selects: Mutex::default(),
            reports: Mutex::default(),
            cancels: Mutex::default(),
            retracted: Mutex::default(),
            result_reads: Mutex::default(),
            status_reads: Mutex::default(),
            send_status_reads: Mutex::default(),
            wake_on_active: None,
        }
    }

    pub(crate) fn direct() -> Self {
        let client = Self::new();
        client
            .send_answers
            .lock()
            .unwrap()
            .push_back(Err(direct_refusal()));
        client
    }

    pub(crate) fn with_entries(
        mut self,
        entries: Vec<cortexkit_role_compaction::read::Entry>,
    ) -> Self {
        self.base = self.base.with_entries(entries);
        self
    }

    /// A message that waited and was refused when it came up: `send` returns
    /// `pending`, then the recorded `finished` send status names the run whose
    /// `run.result` holds the cause.
    pub(crate) fn queued(case: &str) -> Self {
        let client = Self::new();
        {
            let mut answers = client.send_answers.lock().unwrap();
            answers.push_back(Ok(pending_submission()));
            answers.push_back(Ok(send_status_reply()));
        }
        client
            .send_status_answers
            .lock()
            .unwrap()
            .push_back(Ok(send_status_reply()));
        client
            .results
            .lock()
            .unwrap()
            .push_back(Ok(run_result(case)));
        client.statuses.lock().unwrap().push_back(run_status(case));
        client
    }

    /// One `session.send` that names its run at once and then ends with `result`.
    pub(crate) fn ended(result: RunResult) -> Self {
        let client = Self::new();
        let run_id = result.run_id.clone();
        client
            .send_answers
            .lock()
            .unwrap()
            .push_back(Ok(SendReply::new(states::ACTIVE).with_run_id(run_id)));
        client.results.lock().unwrap().push_back(Ok(result));
        client
    }

    /// A run whose `run.status` says `error` while `run.result` is unreadable:
    /// the status reader path supplies `error.cause` once `wait_for` stops.
    pub(crate) fn status_only(status: RunStatus) -> Self {
        let mut client = Self::ended(RunResult::new("status-run", states::ACTIVE));
        client.persistent_result_error = Some(ClientError::new("run.result unavailable"));
        client.results.lock().unwrap().clear();
        client.statuses.lock().unwrap().push_back(status);
        client
    }

    pub(crate) fn select_count(&self) -> usize {
        self.selects.lock().unwrap().len()
    }

    pub(crate) fn assert_only_cancelled_reports(&self) {
        let reports = self.reports.lock().unwrap();
        assert!(
            !reports.is_empty()
                && reports
                    .iter()
                    .all(|report| report.outcome == Outcome::Cancelled),
            "no placement refusal may blame its route: {reports:?}"
        );
    }

    pub(crate) fn assert_placement_wait(&self, error: &SummaryError) -> AccountWait {
        let SummaryError::NeverRan(wait) = error else {
            panic!("expected NeverRan-style placement wait, got {error:?}");
        };
        assert!(wait.is_placement_changed(), "{wait:?}");
        assert_eq!(wait.until_ms - wait.at_ms, HOLD_MS, "{wait:?}");
        assert!(wait.refusal.is_none(), "no route refusal to reselect on");
        assert!(wait.spend_limit().is_none(), "not the person's spend limit");
        wait.clone()
    }
}

impl RunnerClient for PlacementRunner {
    fn run_ends(&self) -> Option<&crate::run_ends::RunEnds> {
        self.wake_on_active.as_ref()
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

    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        let mut sends = self.sends.lock().unwrap();
        sends.push((child.clone(), request));
        if let Some(answer) = self.send_answers.lock().unwrap().pop_front() {
            return answer;
        }
        Ok(SendReply::new(states::ACTIVE).with_run_id(format!("run-fresh-{}", sends.len())))
    }

    async fn child_send_status(
        &self,
        _: &Child,
        request: SendStatusRequest,
    ) -> Option<Result<SendReply, ClientError>> {
        self.send_status_reads.lock().unwrap().push(request.send_id);
        self.send_status_answers.lock().unwrap().pop_front()
    }

    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        *self.result_reads.lock().unwrap() += 1;
        let scripted = self.results.lock().unwrap().pop_front();
        if let Some(answer) = scripted {
            return answer.map(|mut result| {
                result.run_id = request.run_id;
                if let Some(ends) = self
                    .wake_on_active
                    .as_ref()
                    .filter(|_| result.state == states::ACTIVE)
                {
                    // The run-end notice can land while a result read is in
                    // flight. The waiter must re-read without a timer tick.
                    assert_eq!(
                        ends.wake(
                            None,
                            &crate::agent_data::source::session_ref(&child.session)
                        ),
                        crate::run_ends::Woke::Waits(1)
                    );
                }
                result
            });
        }
        if let Some(error) = &self.persistent_result_error {
            return Err(error.clone());
        }
        let prompt = self
            .sends
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .prompt
            .clone()
            .unwrap();
        let mut result = RunResult::new(request.run_id, states::COMPLETED);
        result.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
            ordinal: 1,
            mid: "answer".into(),
            text: mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(&prompt)),
        });
        Ok(result)
    }

    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        *self.status_reads.lock().unwrap() += 1;
        let mut statuses = self.statuses.lock().unwrap();
        if statuses.len() > 1 {
            return Ok(statuses.pop_front().unwrap());
        }
        match statuses.front() {
            Some(status) => Ok(status.clone()),
            None => Err(ClientError::new("run.status unavailable")),
        }
    }

    async fn cancel_child_run(&self, _: &Child, run_id: &str) -> Result<bool, ClientError> {
        self.cancels.lock().unwrap().push(run_id.to_owned());
        Ok(true)
    }

    async fn cancel_child_run_outcome(
        &self,
        _: &Child,
        run_id: &str,
    ) -> Result<ChildCancel, ClientError> {
        self.cancels.lock().unwrap().push(run_id.to_owned());
        Ok(ChildCancel::NotActive)
    }

    async fn retract_child_send(
        &self,
        _: &Child,
        submission: &str,
    ) -> Result<ChildRetract, ClientError> {
        self.retracted.lock().unwrap().push(submission.to_owned());
        Ok(self
            .retracts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ChildRetract::Retracted))
    }

    async fn child_cache_policy(&self, _: &Child) -> bool {
        true
    }

    async fn report_child_usage(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push(request);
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
}

impl Router for PlacementRunner {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        let mut selects = self.selects.lock().unwrap();
        selects.push(request.clone());
        let excluded = request.exclude.unwrap_or_default();
        let mut idx = selects.len();
        while excluded.contains(&format!("test/model-{idx}")) {
            idx += 1;
        }
        let route = RouteRef::new("test", format!("model-{idx}"));
        let runner_name = request
            .runners
            .as_ref()
            .and_then(|runners| runners.first())
            .cloned()
            .unwrap_or_else(|| "runner".into());
        let mut runner = RunnerRef::new(runner_name, route.clone());
        runner.harness = Some("pi".into());
        Ok(SelectAnswer::new(
            format!("decision-{idx}"),
            route,
            runner,
            400_000,
            32_000,
            u64::MAX,
            "test",
        ))
    }

    async fn report(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push(request);
    }
}

#[test]
fn recognition_compares_codes_and_cause_and_never_english_text() {
    for case in ["placement", "resumed"] {
        let result = run_result(case);
        assert!(placement::in_result(&result), "{case} run.result");
        let status = run_status(case);
        assert!(placement::in_status(&status), "{case} run.status");

        // English text says nothing: change it to an unrelated sentence and
        // recognition still stands.
        let mut rewritten = result.clone();
        let mut err = rewritten.error.take().unwrap();
        err.message = "Everything is fine, your cost is unchanged!".into();
        rewritten.error = Some(err);
        assert!(placement::in_result(&rewritten));

        // Same message and code with a different cause keeps ordinary handling.
        let mut other_cause = run_result(case);
        let mut err = other_cause.error.take().unwrap();
        err.cause = Some("another_cause".into());
        other_cause.error = Some(err);
        assert!(!placement::in_result(&other_cause));
        let mut other_code = run_result(case);
        other_code.error.as_mut().unwrap().provider_code = "provider_error".into();
        assert!(!placement::in_result(&other_code));
    }

    // Stream `error` unit carries the same RunError shape and cause.
    let from_stream = stream_error();
    assert_eq!(from_stream.provider_code, "account_selection_final");
    assert!(placement::is_run_error(&from_stream));

    // The refusal body is recognised at `detail.cause`, never by its text.
    assert!(placement::is_send_refusal(&direct_refusal()));
    assert!(placement::is_send_refusal(&direct_refusal_with_cause(
        Some(CODE),
        "totally different English words",
    )));
    assert!(!placement::is_send_refusal(&direct_refusal_with_cause(
        Some("other_cause"),
        placement::SUMMARY_MESSAGE,
    )));
    assert!(!placement::is_send_refusal(&direct_refusal_with_cause(
        None,
        placement::SUMMARY_MESSAGE,
    )));
    let mut unknown = direct_refusal();
    unknown.outcome_unknown = true;
    assert!(!placement::is_send_refusal(&unknown));

    // The queued run's `send_status` has `finished` and `reason: error`, not
    // the cause: it is not read from the receipt at all.
    let receipt = send_status_reply();
    assert_eq!(receipt.state, send_states::FINISHED);
    assert_eq!(receipt.reason.as_deref(), Some("error"));

    // Head bodies name no cause to branch on (for `placement` the head is the
    // last turn that actually ran; for `resumed` `last_run_error` omits message).
    assert_eq!(
        recorded("placement.session.head")["result"]["last_run_state"]["state"],
        "completed"
    );
    assert!(recorded("resumed.session.head")["result"]["last_run_error"]
        .get("message")
        .is_none());

    assert_eq!(
        SUMMARY_MESSAGE,
        "The earlier spending approval no longer covers this summary. The next one asks for the current cost."
    );
    assert_eq!(
        TASK_MESSAGE,
        "The earlier spending approval no longer covers this task. The next one asks for the current cost."
    );
    assert_eq!(
        placement::task_error_text(),
        format!("{CODE}: {TASK_MESSAGE}")
    );
}

fn first_turn_error(result: Result<Option<Summarized>, SummaryError>) -> SummaryError {
    result.expect_err("a refused turn one cannot produce a summary")
}

#[tokio::test(start_paused = true)]
async fn first_turn_replays_stop_on_one_model_request_and_start_fresh_later() {
    let cases: Vec<(&str, PlacementRunner)> = vec![
        ("direct", PlacementRunner::direct()),
        (
            "queued via send_status",
            PlacementRunner::queued("placement"),
        ),
        (
            "resumed run.result",
            PlacementRunner::ended(run_result("resumed")),
        ),
        (
            "stream error run",
            PlacementRunner::ended(
                RunResult::new("run-sid-ILAoBi8yPNteoLzDguYvt", states::ERROR)
                    .with_error(stream_error()),
            ),
        ),
    ];
    for (name, client) in cases {
        run_first_turn_placement_case(name, client).await;
    }
}

async fn run_first_turn_placement_case(name: &str, client: PlacementRunner) {
    let now = 1_800_000_000_000_i64;
    TEST_NOW_MS
        .scope(now, async {
            let error = first_turn_error(run(&client, None, &account_wait_send_tests::job()).await);
            let wait = client.assert_placement_wait(&error);
            assert_eq!(wait.until_ms, now + HOLD_MS, "{name}");
            {
                let sends = client.sends.lock().unwrap();
                assert_eq!(client.select_count(), 1, "{name}: only one route selected");
                if name == "queued via send_status" {
                    // The queued receipt is polled under one send id and prompt;
                    // no second model request is ever sent.
                    assert_eq!(sends.len(), 2, "{name}: {sends:?}");
                    assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
                    assert_eq!(sends[0].1.prompt, sends[1].1.prompt);
                } else {
                    assert_eq!(sends.len(), 1, "{name}: exactly one request");
                }
            }
            client.assert_only_cancelled_reports();

            // A new run afterwards is a fresh request with new ids and a new
            // spending check, and completes normally.
            run(&client, None, &account_wait_send_tests::job())
                .await
                .expect("a later new run is not refused")
                .expect("the later run produces summaries");
            let sends = client.sends.lock().unwrap();
            let last = sends.last().unwrap();
            assert_ne!(last.1.send_id, sends[0].1.send_id, "{name}: fresh send id");
            assert_ne!(
                last.1.route_decision_id, sends[0].1.route_decision_id,
                "{name}: fresh route decision and spending check"
            );
            assert_eq!(client.select_count(), 2, "{name}");
        })
        .await;
}

const THALAMUS_SET: &str = "thalamus-spending-placement-v1";

pub(crate) fn thalamus_json(name: &str) -> Value {
    let path = format!(
        "{}/testdata/{THALAMUS_SET}/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))).unwrap()
}

pub(crate) fn thalamus_run_result(case: &str) -> RunResult {
    serde_json::from_value(thalamus_json(&format!("{case}.run-result.reply"))).unwrap()
}

pub(crate) fn thalamus_run_status(case: &str) -> RunStatus {
    serde_json::from_value(thalamus_json(&format!("{case}.run-status.reply"))).unwrap()
}

pub(crate) fn thalamus_send_status(case: &str) -> SendReply {
    serde_json::from_value(thalamus_json(&format!("{case}.session-send_status.reply"))).unwrap()
}

impl PlacementRunner {
    /// Thalamus's `session.send_status` says the send was delivered and is
    /// finished; the run itself ended `error` with the cause in `run.result`.
    pub(crate) fn thalamus_delivery(case: &str) -> Self {
        let client = Self::new();
        client
            .send_answers
            .lock()
            .unwrap()
            .push_back(Ok(thalamus_send_status(case)));
        client
            .results
            .lock()
            .unwrap()
            .push_back(Ok(thalamus_run_result(case)));
        client
            .statuses
            .lock()
            .unwrap()
            .push_back(thalamus_run_status(case));
        client
    }
}

#[tokio::test(start_paused = true)]
async fn thalamus_recordings_match_readers_and_both_runners_agree() {
    for case in ["first-question", "after-a-pause"] {
        let receipt = thalamus_send_status(case);
        assert_eq!(receipt.state, send_states::FINISHED, "{case}");
        let delivered = receipt.delivered.as_ref().expect("delivered receipt");
        assert_eq!(delivered.r#as, "turn", "{case}");
        assert_eq!(delivered.r#ref.as_deref(), receipt.run_id.as_deref());
        assert!(
            placement::in_result(&thalamus_run_result(case)),
            "{case} result"
        );
        assert!(
            placement::in_status(&thalamus_run_status(case)),
            "{case} status"
        );
        // The stream's run-finished frame carries the state only, no cause:
        // waking on it leads the waiter to read `run.result` for the cause.
        let frame = thalamus_json(&format!("{case}.run-finished.frame"));
        assert_eq!(frame["state"], "error");
        assert_eq!(frame["event"]["type"], "run_finished");
        assert_eq!(frame["event"]["reason"], "error");
        assert!(frame.get("error").is_none());
        assert_eq!(
            thalamus_json(&format!("{case}.session-head.reply"))["last_run_error"]["cause"],
            CODE
        );
    }

    use crate::summary::account_wait::TEST_NOW_MS;
    let now = 1_800_000_000_000_i64;
    TEST_NOW_MS
        .scope(now, async {
            let mut errors = Vec::new();
            let mut runners: Vec<(&str, PlacementRunner)> = vec![
                ("broca direct", PlacementRunner::direct()),
                ("broca queued", PlacementRunner::queued("placement")),
                (
                    "broca placement result",
                    PlacementRunner::ended(run_result("placement")),
                ),
                (
                    "broca resumed result",
                    PlacementRunner::ended(run_result("resumed")),
                ),
            ];
            for case in ["first-question", "after-a-pause"] {
                runners.push((case, PlacementRunner::thalamus_delivery(case)));
            }
            for (name, client) in runners {
                let result = run(&client, None, &account_wait_send_tests::job()).await;
                let error = first_turn_error(result);
                let wait = client.assert_placement_wait(&error);
                assert_eq!(wait.until_ms, now + HOLD_MS, "{name}");
                let sends = client.sends.lock().unwrap();
                assert_eq!(client.select_count(), 1, "{name}: one model only");
                if name == "broca queued" {
                    assert_eq!(sends.len(), 2, "same send polled once more");
                    assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
                } else {
                    assert_eq!(sends.len(), 1, "{name}: one send");
                }
                assert!(
                    client.cancels.lock().unwrap().is_empty(),
                    "{name}: no cancel of an ended run"
                );
                client.assert_only_cancelled_reports();
                errors.push((name, error));
            }
            // `run.status` alone (result read failing) reaches the same ending.
            for status_case in [
                PlacementRunner::status_only(run_status("resumed")),
                PlacementRunner::status_only(thalamus_run_status("first-question")),
            ] {
                let error = first_turn_error(
                    run(&status_case, None, &account_wait_send_tests::job()).await,
                );
                assert!(*status_case.status_reads.lock().unwrap() >= 1);
                assert_eq!(status_case.sends.lock().unwrap().len(), 1);
                status_case.assert_only_cancelled_reports();
                errors.push(("run.status", error));
            }
            // A run woken by `run_finished` reads `active` before and the
            // recorded error after the frame.
            let mut woken = PlacementRunner::new();
            woken.wake_on_active = Some(crate::run_ends::RunEnds::new());
            let mut active = thalamus_run_result("first-question");
            active.state = states::ACTIVE.to_owned();
            active.error = None;
            woken
                .results
                .lock()
                .unwrap()
                .extend([Ok(active), Ok(thalamus_run_result("first-question"))]);
            woken
                .send_answers
                .lock()
                .unwrap()
                .push_back(Ok(SendReply::new(states::ACTIVE).with_run_id("woken-run")));
            let started = tokio::time::Instant::now();
            let woken_err =
                first_turn_error(run(&woken, None, &account_wait_send_tests::job()).await);
            assert!(
                started.elapsed().is_zero(),
                "the notice, not the timer, wakes the read"
            );
            assert_eq!(woken.sends.lock().unwrap().len(), 1);
            assert_eq!(*woken.status_reads.lock().unwrap(), 0);
            assert!(*woken.result_reads.lock().unwrap() >= 2);
            errors.push(("woken by run_finished", woken_err));

            let first = &errors[0].1;
            for (name, error) in &errors {
                assert_eq!(error, first, "{name} must end in the exact same result");
            }
        })
        .await;
}

fn model_for<'a>(
    send: SendKind,
    model_ref: &'a cortexkit_role_compaction::setup::ModelRef,
) -> Model<'a> {
    Model {
        model: model_ref,
        decision_id: "decision-direct",
        output_tokens: 1_000,
        system: "system",
        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(3),
        continuation: send != SendKind::TurnOne,
        creates_child: send == SendKind::TurnOne,
        attribution: None,
        keep_child: false,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        send,
        plan: None,
    }
}

#[tokio::test(start_paused = true)]
async fn run_status_reader_recognises_cause_for_each_send_kind() {
    use crate::summary::account_wait::TEST_NOW_MS;
    let model_ref = cortexkit_role_compaction::setup::ModelRef::new("test", "model-1");
    TEST_NOW_MS
        .scope(1_800_000_000_000, async {
            for send in [
                SendKind::TurnOne,
                SendKind::TurnTwo,
                SendKind::Stretch,
                SendKind::Dream,
            ] {
                for status in [
                    run_status("placement"),
                    run_status("resumed"),
                    thalamus_run_status("first-question"),
                    thalamus_run_status("after-a-pause"),
                ] {
                    let client = PlacementRunner::status_only(status);
                    let result = super::run::send_and_wait(
                        &client,
                        &child_session_for_test(),
                        "send-status-1",
                        "prompt",
                        &model_for(send, &model_ref),
                        &mut None,
                    )
                    .await;
                    let Err(error) = result else {
                        panic!("status-only run unexpectedly completed");
                    };
                    assert!(
                        matches!(error, SummaryError::NeverRan(ref w) if w.is_placement_changed()),
                        "{send:?}: {error:?}"
                    );
                    assert_eq!(client.sends.lock().unwrap().len(), 1, "{send:?}: one send");
                    assert!(
                        *client.status_reads.lock().unwrap() >= 1,
                        "run.status was read"
                    );
                }
            }
        })
        .await;
}

fn child_session_for_test() -> Child {
    Child {
        session: SessionRef::new("runner", "pi", "summary-child-placement"),
        payer: crate::client::Payer::Unnamed,
        project_root: Some("/project".into()),
    }
}

#[tokio::test(start_paused = true)]
async fn a_queued_placement_refusal_is_read_from_the_run_named_by_send_status() {
    let client = PlacementRunner::new();
    client
        .send_answers
        .lock()
        .unwrap()
        .extend([Ok(pending_submission()), Err(direct_refusal())]);
    client
        .send_status_answers
        .lock()
        .unwrap()
        .push_back(Ok(send_status_reply()));
    client
        .results
        .lock()
        .unwrap()
        .push_back(Ok(run_result("placement")));
    let error = first_turn_error(run(&client, None, &account_wait_send_tests::job()).await);
    client.assert_placement_wait(&error);
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
    assert_eq!(
        *client.send_status_reads.lock().unwrap(),
        [sends[0].1.send_id.clone()]
    );
    assert!(
        client.retracted.lock().unwrap().is_empty(),
        "the status already named an ended run"
    );
    assert_eq!(client.select_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn super_summary_replays_stop_charge_no_attempt_and_hold_next_write() {
    use crate::context_db::ContextDb;
    use crate::summary::account_wait::TEST_NOW_MS;
    use crate::summary::stretch::write::{child as stretch_child, store as stretch_store};
    use rusqlite::params;

    let now = 1_800_000_000_000_i64;
    TEST_NOW_MS.scope(now, async {
        let makers: Vec<(&str, PlacementRunner)> = vec![
            ("direct", PlacementRunner::direct()),
            ("queued", PlacementRunner::queued("placement")),
            ("resumed", PlacementRunner::ended(run_result("resumed"))),
            (
                "thalamus first-question",
                PlacementRunner::thalamus_delivery("first-question"),
            ),
            (
                "thalamus after-a-pause",
                PlacementRunner::thalamus_delivery("after-a-pause"),
            ),
        ];
        for (name, client) in makers {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("context.db");
            let db = ContextDb::create_for_tests(&db_path).unwrap();
            db.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO history_stretches (session_id, harness, stretch_index,
                        first_sequence, last_sequence, first_message, last_message,
                        members, input_tokens, input_fingerprint, created_at, attempts)
                     VALUES ('s', 'h', 3, 1, 2, 10, 20, 2, 42, 'fp-placement', ?1, 2)",
                    params![now],
                )
                .unwrap();
            });
            let sent = crate::summary::stretch::history_stretches(&db, "h", "s").unwrap().remove(0);
            let owner = SessionRef::new("runner", "h", "s");
            let request = stretch_child::Request {
                payer: &crate::client::Payer::Unnamed,
                owner: &owner,
                child_harness: Some("h"),
                project_root: Some("/test"),
                project: Some("project"),
                agent_id: None,
                keep_subagents: false,
                stretch: &sent,
                input: "summary forms input",
                deletion_fence: None,
            };
            let finished = stretch_child::run(&client, &db, &request, None).await;
            let stretch_child::FinishedWrite { outcome, .. } = finished;
            let stretch_write_outcome = &outcome;
            assert!(
                !stretch_write_outcome.undelivered(),
                "{name}: placement hold is its own outcome"
            );
            stretch_store::save(&db, "h", "s", &sent, stretch_write_outcome, now, 300_000)
                .unwrap();
            // Open the file afresh (as after a module restart) and read the row.
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let (attempts, next_attempt_at): (i64, Option<i64>) = conn
                .query_row(
                    "SELECT attempts, next_attempt_at FROM history_stretches WHERE stretch_index = 3",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(attempts, 2, "{name}: no summary attempt used up");
            assert_eq!(next_attempt_at, Some(now + HOLD_MS), "{name}: next write at the ten-minute floor");
            let refused = {
                let sends = client.sends.lock().unwrap();
                assert_eq!(client.select_count(), 1, "{name}: no second model selected");
                if name == "queued" {
                    assert_eq!(sends.len(), 2);
                    assert_eq!(sends[0].1.send_id, sends[1].1.send_id);
                } else {
                    assert_eq!(sends.len(), 1, "{name}: exactly one super-summary request");
                }
                sends[0].1.clone()
            };
            client.assert_only_cancelled_reports();

            let later = crate::summary::stretch::history_stretches(&db, "h", "s").unwrap().remove(0);
            let request = stretch_child::Request { stretch: &later, ..request };
            client.results.lock().unwrap().push_back(Ok(completed_text_result(
                "=== P1 ===\n Later summary \n=== P2 ===\n second \n=== P3 ===\n third \n=== P4 ===\n title \n",
            )));
            let finished = TEST_NOW_MS.scope(now + HOLD_MS, stretch_child::run(&client, &db, &request, None)).await;
            assert!(matches!(finished.outcome, stretch_child::WriteOutcome::Written(_)), "{name}: later write succeeds");
            let sends = client.sends.lock().unwrap();
            let fresh = &sends.last().unwrap().1;
            assert_ne!(fresh.send_id, refused.send_id, "{name}: fresh write request");
            assert_ne!(fresh.route_decision_id, refused.route_decision_id, "{name}: fresh spending check");
        }
    })
    .await;
}

/// The first model failed after the request had cost something. The next
/// one's changed approval still pauses the chat and doesn't count as a failure.
#[tokio::test(start_paused = true)]
async fn a_changed_approval_after_a_paid_failure_pauses_too() {
    let client = PlacementRunner::new();
    client.send_answers.lock().unwrap().extend([
        Ok(SendReply::new(states::ACTIVE).with_run_id("failed-run".to_owned())),
        Err(direct_refusal()),
    ]);
    client
        .results
        .lock()
        .unwrap()
        .push_back(Ok(RunResult::new("failed-run", states::ERROR).with_error(
            RunError::new("provider", "first model failed", "provider_error"),
        )));
    let error = run(&client, None, &account_wait_send_tests::job())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, SummaryError::NeverRan(wait) if wait.is_placement_changed()),
        "{error:?}"
    );
    assert_eq!(client.sends.lock().unwrap().len(), 2);
}

pub(crate) fn completed_text_result(text: impl Into<String>) -> RunResult {
    let mut result = RunResult::new("completed-run", states::COMPLETED);
    result.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
        ordinal: 1,
        mid: "answer".into(),
        text: text.into(),
    });
    result
}
