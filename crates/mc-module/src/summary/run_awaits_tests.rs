//! Real Broca reader bodies and typed variants for each wait owner.

use super::*;
use crate::client::{ChildCancel, ChildRetract, ClientError};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::awaits::{AwaitMessage, AwaitMessageFrom, RunAwaits};
use cortexkit_role_llm_runner::run::{RunError, RunStatus};
use cortexkit_role_llm_runner::send::SendReply;
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const AWAITS: &str = "run-awaits-1112";
const CODES: &str = "run-provider-code-1113";

fn sample<T: serde::de::DeserializeOwned>(set: &str, name: &str) -> T {
    let path = format!("{}/testdata/{set}/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path)
}

struct Runner {
    base: account_wait_send_tests::Client,
    results: Mutex<VecDeque<RunResult>>,
    result_after_status: Mutex<Option<RunResult>>,
    status: Option<RunStatus>,
    result_refusal: Option<ClientError>,
    status_refusal: Option<ClientError>,
    cancels: bool,
    /// `run.cancel` answers that the run has already ended.
    cancel_finds_no_run: bool,
    cancelled: Mutex<usize>,
    cancel_calls: Mutex<Vec<(String, tokio::time::Instant)>>,
    sends: Mutex<usize>,
    reads: Mutex<usize>,
    failed_reads: usize,
    reports: Mutex<Vec<Outcome>>,
    report_bytes: Mutex<Vec<String>>,
    selects: Mutex<usize>,
    selection_limit: usize,
    queued: bool,
    send_answers: Mutex<VecDeque<Result<SendReply, ClientError>>>,
    sent_ids: Mutex<Vec<String>>,
    sent_bodies: Mutex<Vec<Vec<u8>>>,
    send_status_answer: Option<Result<SendReply, ClientError>>,
    /// Answered before `send_status_answer`.
    status_answers: Mutex<VecDeque<SendReply>>,
    queried_sends: Mutex<Vec<String>>,
    cache_policy: bool,
    /// Declares `on_spend_limit`.
    refuses_at_limit: bool,
    polled_ids: Mutex<Vec<String>>,
    status_ids: Mutex<Vec<Option<String>>>,
    withdrawn: Mutex<Vec<String>>,
    already_started: bool,
    withdrawal_refused: bool,
    result_delay: Duration,
    select_delay: Duration,
    report_delay: Duration,
}

impl Runner {
    fn ended(result: RunResult) -> Self {
        Self {
            base: account_wait_send_tests::Client::new(
                account_wait_send_tests::Answer::RunEndsFinal,
            ),
            results: Mutex::new(VecDeque::from([result])),
            result_after_status: Mutex::default(),
            status: None,
            result_refusal: None,
            status_refusal: None,
            cancels: true,
            cancel_finds_no_run: false,
            cancelled: Mutex::new(0),
            cancel_calls: Mutex::default(),
            sends: Mutex::new(0),
            reads: Mutex::new(0),
            failed_reads: 0,
            reports: Mutex::new(Vec::new()),
            report_bytes: Mutex::default(),
            selects: Mutex::new(0),
            selection_limit: usize::MAX,
            queued: false,
            send_answers: Mutex::default(),
            sent_ids: Mutex::default(),
            sent_bodies: Mutex::default(),
            send_status_answer: None,
            status_answers: Mutex::default(),
            queried_sends: Mutex::default(),
            cache_policy: false,
            refuses_at_limit: false,
            polled_ids: Mutex::default(),
            status_ids: Mutex::default(),
            withdrawn: Mutex::new(Vec::new()),
            already_started: false,
            withdrawal_refused: false,
            result_delay: Duration::ZERO,
            select_delay: Duration::ZERO,
            report_delay: Duration::ZERO,
        }
    }

    fn waiting(status: RunStatus) -> Self {
        // Broca's nonterminal result does not carry awaits. Only status can
        // distinguish these waits, including an active held-tool run.
        let mut result = RunResult::new("r1", status.state.clone());
        result.reason = status.reason.clone().map(String::from);
        result.error = status.error.clone();
        Self {
            status: Some(status),
            ..Self::ended(result)
        }
    }
}

impl RunnerClient for Runner {
    async fn child_cache_policy(&self, _: &Child) -> bool {
        self.cache_policy
    }
    async fn child_on_spend_limit(&self, _: &Child) -> bool {
        self.refuses_at_limit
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
        *self.sends.lock().unwrap() += 1;
        self.sent_bodies
            .lock()
            .unwrap()
            .push(serde_json::to_vec(&request).unwrap());
        self.sent_ids.lock().unwrap().push(request.send_id);
        if let Some(answer) = self.send_answers.lock().unwrap().pop_front() {
            return answer;
        }
        if self.queued {
            let mut reply = SendReply::new(send_states::PENDING);
            reply.submission_id = Some("queued-1".into());
            return Ok(reply);
        }
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some("r1".into());
        Ok(reply)
    }
    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.polled_ids.lock().unwrap().push(request.run_id);
        if !self.result_delay.is_zero() {
            tokio::time::sleep(self.result_delay).await;
        }
        let mut reads = self.reads.lock().unwrap();
        *reads += 1;
        if *reads <= self.failed_reads {
            return Err(ClientError::new("result temporarily unavailable"));
        }
        if let Some(refusal) = &self.result_refusal {
            return Err(refusal.clone());
        }
        let cleanup_result = if self.status_ids.lock().unwrap().is_empty() {
            None
        } else {
            self.result_after_status.lock().unwrap().take()
        };
        if let Some(result) = cleanup_result {
            return Ok(result);
        }
        let mut results = self.results.lock().unwrap();
        if results.len() > 1 {
            Ok(results.pop_front().unwrap())
        } else {
            Ok(results.front().unwrap().clone())
        }
    }
    async fn child_status(
        &self,
        _: &Child,
        request: RunStatusRequest,
    ) -> Result<RunStatus, ClientError> {
        self.status_ids.lock().unwrap().push(request.run_id);
        assert!(
            *self.cancelled.lock().unwrap() < *self.sends.lock().unwrap(),
            "status must precede cancellation of this send's run"
        );
        if let Some(refusal) = &self.status_refusal {
            return Err(refusal.clone());
        }
        self.status
            .clone()
            .ok_or_else(|| ClientError::new("no status"))
    }
    async fn cancel_child_run(&self, _: &Child, run_id: &str) -> Result<bool, ClientError> {
        self.cancel_calls
            .lock()
            .unwrap()
            .push((run_id.into(), tokio::time::Instant::now()));
        if self.cancels {
            *self.cancelled.lock().unwrap() += 1;
        }
        Ok(self.cancels)
    }
    async fn cancel_child_run_outcome(
        &self,
        child: &Child,
        run_id: &str,
    ) -> Result<ChildCancel, ClientError> {
        let accepted = self.cancel_child_run(child, run_id).await?;
        Ok(if self.cancel_finds_no_run {
            ChildCancel::NotActive
        } else if accepted {
            ChildCancel::Accepted
        } else {
            ChildCancel::Refused
        })
    }
    async fn child_send_status(
        &self,
        _: &Child,
        request: SendStatusRequest,
    ) -> Option<Result<SendReply, ClientError>> {
        let answer = self.send_status_answer.clone()?;
        self.queried_sends.lock().unwrap().push(request.send_id);
        let earlier = self.status_answers.lock().unwrap().pop_front();
        Some(earlier.map_or(answer, Ok))
    }
    async fn retract_child_send(&self, _: &Child, id: &str) -> Result<ChildRetract, ClientError> {
        self.withdrawn.lock().unwrap().push(id.to_owned());
        Ok(if self.already_started {
            ChildRetract::AlreadyStarted
        } else if self.withdrawal_refused {
            ChildRetract::NotPending
        } else {
            ChildRetract::Retracted
        })
    }
}

#[path = "capacity_refusal_tests.rs"]
mod capacity_refusal_tests;
#[path = "persistent_reasoning_samples_tests.rs"]
mod persistent_reasoning_samples_tests;
#[path = "queued_send_recovery_tests.rs"]
mod queued_send_recovery_tests;
#[path = "restart_resume_tests.rs"]
mod restart_resume_tests;
#[path = "spend_limit_tests.rs"]
pub(crate) mod spend_limit_tests;

impl Router for Runner {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        let selection = {
            let mut selects = self.selects.lock().unwrap();
            *selects += 1;
            *selects
        };
        if selection > self.selection_limit {
            return Err(routing::RouteError {
                code: "no_route".into(),
                message: "fixture has no fallback".into(),
                detail: None,
            });
        }
        if !self.select_delay.is_zero() {
            tokio::time::sleep(self.select_delay).await;
        }
        self.base.select(request).await
    }
    async fn report(&self, request: ReportRequest) {
        self.report_bytes
            .lock()
            .unwrap()
            .push(serde_json::to_string(&request).unwrap());
        self.reports.lock().unwrap().push(request.outcome);
        if !self.report_delay.is_zero() {
            tokio::time::sleep(self.report_delay).await;
        }
    }
}

const SAME_SEND_WAIT_NOW: i64 = 1_800_000_000_000;

fn waited_run(paid: bool, code: &str) -> RunResult {
    let mut result = RunResult::new("r1", states::ERROR).with_error(RunError::new(
        "provider",
        "fixture wait",
        code,
    ));
    if paid {
        result.usage = Some(
            serde_json::from_value(serde_json::json!({
                "steps":1, "unreported_steps":0, "input_tokens":100, "output_tokens":20,
                "cached_input_tokens":50, "cache_write_tokens":5,
            }))
            .unwrap(),
        );
    }
    result
}

async fn observe_wait_run(
    client: impl Into<Arc<Runner>>,
) -> (Result<bool, SummaryError>, serde_json::Value) {
    use crate::summary::account_wait::TEST_NOW_MS;
    use serde_json::json;

    let job = account_wait_send_tests::job();
    let client = client.into();
    let temp = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&temp.path().join("context.db")).unwrap();
    let writer = crate::search::background::Background::new(
        client.clone(),
        db.path.clone(),
        db.message_index.clone(),
    );
    let telemetry = super::super::telemetry::Record::start(
        writer.historian_writer(),
        job.session.clone(),
        Some("wrapup"),
    );
    let result = TEST_NOW_MS
        .scope(SAME_SEND_WAIT_NOW, async {
            run_tracked(client.as_ref(), Some(&db), &job, Some(telemetry))
                .await
                .map(|summary| summary.is_some())
        })
        .await;
    writer
        .historian_idle()
        .await
        .expect("one observed batch")
        .unwrap();
    let observed = db.with_connection(|conn| {
        let invocations = crate::historian_telemetry_reader::get_subagent_invocations(conn, &job.session.session).unwrap();
        let record: (String, Option<String>, i64, Option<i64>, Option<i64>) = conn.query_row(
            "SELECT status, failure_reason, json_extract(facts_by_category_json, '$.requests'),
             json_extract(facts_by_category_json, '$.not_sent'), json_extract(facts_by_category_json, '$.unconfirmed')
             FROM historian_runs", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).unwrap();
        json!({"routing_reports": *client.report_bytes.lock().unwrap(), "invocations": invocations, "run_record": record})
    });
    (result, observed)
}

fn same_send_wait_runner(paid: bool) -> Runner {
    Runner {
        selection_limit: 1,
        ..Runner::ended(waited_run(paid, "account_limit_exhausted"))
    }
}

async fn same_send_wait(paid: bool) -> (SummaryError, serde_json::Value) {
    let (result, observed) = observe_wait_run(same_send_wait_runner(paid)).await;
    (result.unwrap_err(), observed)
}

#[tokio::test(start_paused = true)]
async fn same_send_paid_wait_reaches_the_session_without_losing_the_account_hold() {
    use crate::summary::account_wait::Party;

    for paid in [false, true] {
        let client = Arc::new(same_send_wait_runner(paid));
        let (result, _) = observe_wait_run(Arc::clone(&client)).await;
        assert_eq!(*client.sends.lock().unwrap(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
        let wait = match (paid, result.unwrap_err()) {
            (false, SummaryError::AccountWait(wait))
            | (true, SummaryError::PaidThenWait { wait, .. }) => wait,
            (_, other) => panic!("wrong session result for paid={paid}: {other:?}"),
        };
        assert_eq!(wait.party(), Party::Account);
        assert_eq!(wait.at_ms, SAME_SEND_WAIT_NOW);
        assert!(wait.until_ms > SAME_SEND_WAIT_NOW);
    }
}

#[tokio::test(start_paused = true)]
async fn same_send_wait_preserves_routing_reports_and_observed_run_bytes() {
    let (_, free) = same_send_wait(false).await;
    let (_, paid) = same_send_wait(true).await;
    let bytes = format!("{}\n", serde_json::to_string_pretty(&[free, paid]).unwrap());
    if let Some(path) = std::env::var_os("MC_SAME_SEND_WAIT_OBSERVATION_OUT") {
        std::fs::write(path, &bytes).unwrap();
        return;
    }
    let mut baseline: serde_json::Value = serde_json::from_str(include_str!(
        "../../testdata/same-send-wait-observations.json"
    ))
    .unwrap();
    // The per-call observation and routing report stay byte-identical. The
    // paid run's final reason now comes from its observed provider failure.
    assert_eq!(baseline[1]["run_record"][1], "account_wait");
    baseline[1]["run_record"][1] = "provider_error".into();
    assert_eq!(
        bytes,
        format!("{}\n", serde_json::to_string_pretty(&baseline).unwrap())
    );
}

fn sign_in_runner(paid: bool) -> Runner {
    let mut run = waited_run(paid, "auth_required");
    run.awaits = Some(RunAwaits::new(
        AwaitParty::Person,
        SAME_SEND_WAIT_NOW as u64,
    ));
    Runner {
        selection_limit: 1,
        ..Runner::ended(run)
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_no_token_route_failure_keeps_the_legacy_flattened_result() {
    let failed = RunResult::new("r1", states::ERROR).with_error(RunError::new(
        "provider",
        "fixture model failure",
        "provider_error",
    ));
    let runner = Runner {
        selection_limit: 2,
        ..Runner::ended(failed)
    };
    let mut sign_in = waited_run(false, "auth_required");
    sign_in.awaits = Some(RunAwaits::new(
        AwaitParty::Person,
        SAME_SEND_WAIT_NOW as u64,
    ));
    runner.results.lock().unwrap().push_back(sign_in);

    let (result, observed) = observe_wait_run(runner).await;
    let SummaryError::Failed(error) = result.unwrap_err() else {
        panic!("the first model's failure must still win when no send reported tokens");
    };
    assert!(error.starts_with("the run ended error: fixture model failure"));
    assert!(error.contains("another attempt waited for a person (auth_required)"));
    assert_eq!(
        observed["routing_reports"],
        serde_json::json!([
            "{\"decision_id\":\"decision-1\",\"outcome\":\"failed\"}",
            "{\"decision_id\":\"decision-2\",\"outcome\":\"cancelled\"}",
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn terminal_paid_wait_keeps_a_real_earlier_failure_without_token_counts() {
    use crate::summary::account_wait::Party;

    let failed = RunResult::new("r1", states::ERROR).with_error(RunError::new(
        "provider",
        "fixture model failure",
        "provider_error",
    ));
    let runner = Runner {
        selection_limit: 2,
        ..Runner::ended(failed)
    };
    runner
        .results
        .lock()
        .unwrap()
        .push_back(waited_run(false, "account_limit_exhausted"));
    let (result, observed) = observe_wait_run(runner).await;
    let SummaryError::PaidThenWait { error, wait } = result.unwrap_err() else {
        panic!("a real failure still spends the attempt before the later wait");
    };
    assert!(error.contains("fixture model failure"));
    assert_eq!(wait.party(), Party::Account);
    let reports = observed["routing_reports"].as_array().unwrap();
    assert_eq!(reports.len(), 2);
    for (report, outcome) in reports.iter().zip(["failed", "cancelled"]) {
        let report: serde_json::Value = serde_json::from_str(report.as_str().unwrap()).unwrap();
        assert_eq!(report["outcome"], outcome);
        assert!(report.get("usage").is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_paid_wait_with_one_reported_and_one_unreported_step_is_charged() {
    use crate::summary::account_wait::Party;

    let mut run = waited_run(true, "account_limit_exhausted");
    let usage = run.usage.as_mut().unwrap();
    usage.steps = 2;
    usage.unreported_steps = 1;
    let (result, observed) = observe_wait_run(Runner {
        selection_limit: 1,
        ..Runner::ended(run)
    })
    .await;
    let SummaryError::PaidThenWait { wait, .. } = result.unwrap_err() else {
        panic!("a reported step is still paid when another step is unreported");
    };
    assert_eq!(wait.party(), Party::Account);
    assert_eq!(observed["invocations"][0]["output_tokens"], 20);
}

#[tokio::test(start_paused = true)]
async fn terminal_paid_sign_in_keeps_the_person_wait() {
    use crate::summary::account_wait::Party;

    for paid in [false, true] {
        let (result, _) = observe_wait_run(sign_in_runner(paid)).await;
        let wait = match (paid, result.unwrap_err()) {
            (false, SummaryError::AccountWait(wait))
            | (true, SummaryError::PaidThenWait { wait, .. }) => wait,
            (_, other) => panic!("lost the sign-in wait or its charge for paid={paid}: {other:?}"),
        };
        assert_eq!(wait.party(), Party::Person);
        assert_eq!(wait.code, "auth_required");
        assert!(wait.person_ending.is_some());
    }
}

fn fallback_runner(last: &str) -> Runner {
    let runner = Runner {
        selection_limit: 2,
        ..Runner::ended(waited_run(true, "account_limit_exhausted"))
    };
    match last {
        "completed" => {
            let mut run = RunResult::new("r1", states::COMPLETED);
            run.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
                ordinal: 1,
                mid: "answer".into(),
                text: mc_mock_runner::child::turn_one_reply("<output><compartments><compartment start=\"1\" end=\"4\" title=\"Earlier work\" episode_type=\"feature\" importance=\"50\"><p1>Earlier work.</p1><p2>Work.</p2><p3>Work.</p3><p4 /></compartment></compartments><meta><unprocessed_from>5</unprocessed_from></meta></output>"),
            });
            runner.results.lock().unwrap().push_back(run);
        }
        "waiting" => runner
            .results
            .lock()
            .unwrap()
            .push_back(waited_run(false, "concurrency_full")),
        "never_ran" => {
            let mut reply = SendReply::new(states::ACTIVE);
            reply.run_id = Some("r1".into());
            runner.send_answers.lock().unwrap().extend([
                Ok(reply),
                Err(ClientError::refused(
                    "module_reloading",
                    "fixture declined the send",
                )),
            ]);
        }
        _ => unreachable!(),
    }
    runner
}

#[tokio::test(start_paused = true)]
async fn terminal_paid_wait_does_not_label_a_later_provider_failure_as_waiting() {
    let mut runner = sign_in_runner(true);
    runner.selection_limit = 2;
    runner
        .results
        .lock()
        .unwrap()
        .push_back(
            RunResult::new("r1", states::ERROR).with_error(RunError::new(
                "provider",
                "fixture failed on fallback",
                "provider_error",
            )),
        );
    let (result, observed) = observe_wait_run(runner).await;
    assert_eq!(observed["routing_reports"].as_array().unwrap().len(), 2);
    assert!(
        matches!(result, Err(SummaryError::Failed(error)) if error.contains("fixture failed on fallback"))
    );
}

#[tokio::test(start_paused = true)]
async fn terminal_paid_wait_does_not_change_fallback_selection_and_keeps_its_last_wait() {
    use crate::summary::account_wait::Party;

    for last in ["completed", "waiting", "never_ran"] {
        let (result, observed) = observe_wait_run(fallback_runner(last)).await;
        assert_eq!(observed["routing_reports"].as_array().unwrap().len(), 2);
        match last {
            "completed" => assert_eq!(result, Ok(true)),
            "waiting" | "never_ran" => {
                let SummaryError::PaidThenWait { wait, .. } = result.unwrap_err() else {
                    panic!("the paid run must keep the fallback's {last} wait");
                };
                assert_eq!(wait.party(), Party::Capacity);
                assert_eq!(
                    wait.code,
                    if last == "waiting" {
                        "concurrency_full"
                    } else {
                        "module_reloading"
                    }
                );
                assert!(wait.until_ms > SAME_SEND_WAIT_NOW);
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_wait_classification_preserves_route_and_invocation_bytes() {
    use serde_json::json;

    let mut cases = serde_json::Map::new();
    for (name, runner) in [
        ("person_free", sign_in_runner(false)),
        ("person_paid", sign_in_runner(true)),
        ("fallback_completed", fallback_runner("completed")),
        ("fallback_waiting", fallback_runner("waiting")),
        ("fallback_never_ran", fallback_runner("never_ran")),
    ] {
        let (result, observed) = observe_wait_run(runner).await;
        let kind = match result {
            Ok(true) => "summarized",
            Ok(false) => "empty",
            Err(SummaryError::AccountWait(_)) => "account_wait",
            Err(SummaryError::NeverRan(_)) => "never_ran",
            Err(SummaryError::PaidThenWait { .. }) => "paid_then_wait",
            Err(other) => panic!("unexpected final result for {name}: {other:?}"),
        };
        cases.insert(
            name.to_owned(),
            json!({
                "result": kind,
                "routing_reports": observed["routing_reports"],
                "invocations": observed["invocations"],
                "observation_counts": &observed["run_record"].as_array().unwrap()[2..],
            }),
        );
    }
    let bytes = format!("{}\n", serde_json::to_string_pretty(&cases).unwrap());
    if let Some(path) = std::env::var_os("MC_TERMINAL_WAIT_BASELINE_OUT") {
        std::fs::write(path, &bytes).unwrap();
        return;
    }
    let mut baseline: serde_json::Value =
        serde_json::from_str(include_str!("../../testdata/terminal-wait-baseline.json")).unwrap();
    for (name, old) in [
        ("person_paid", "account_wait"),
        ("fallback_waiting", "account_wait"),
        ("fallback_never_ran", "never_ran"),
    ] {
        assert_eq!(baseline[name]["result"], old);
        baseline[name]["result"] = "paid_then_wait".into();
    }
    assert_eq!(
        bytes,
        format!("{}\n", serde_json::to_string_pretty(&baseline).unwrap())
    );
}

#[tokio::test(start_paused = true)]
async fn deadline_withdraws_a_queued_send_by_submission_id() {
    let client = Runner {
        queued: true,
        ..Runner::ended(RunResult::new("r1", states::ACTIVE))
    };
    let error = send_error(&client, SendKind::TurnTwo).await;
    assert_eq!(*client.withdrawn.lock().unwrap(), ["queued-1"]);
    assert!(matches!(error, SummaryError::NeverRan(_)), "{error:?}");
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn overall_deadline_stops_fallback_selection_and_sends() {
    let client = Runner::ended(RunResult::new("r1", states::ACTIVE));
    let failure = run(&client, None, &account_wait_send_tests::job())
        .await
        .unwrap_err();
    assert!(
        matches!(failure, SummaryError::Failed(error) if error.contains("did not finish in time"))
    );
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.selects.lock().unwrap(), 1);
    assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Failed]);
    assert_eq!(*client.cancelled.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn overall_deadline_bounds_slow_route_selection_and_reporting() {
    for (select, report) in [
        (RUN_TIMEOUT * 2, Duration::ZERO),
        (Duration::ZERO, RUN_TIMEOUT * 2),
    ] {
        let client = Runner {
            select_delay: select,
            report_delay: report,
            ..Runner::ended(RunResult::new("r1", states::ACTIVE))
        };
        let start = tokio::time::Instant::now();
        run(&client, None, &account_wait_send_tests::job())
            .await
            .unwrap_err();
        assert_eq!(
            start.elapsed(),
            if select.is_zero() {
                RUN_TIMEOUT + CLEANUP_GRACE
            } else {
                RUN_TIMEOUT
            }
        );
        assert_eq!(*client.selects.lock().unwrap(), 1);
        let started = usize::from(select.is_zero());
        assert_eq!(*client.sends.lock().unwrap(), started);
        assert_eq!(*client.cancelled.lock().unwrap(), started);
        assert_eq!(client.reports.lock().unwrap().len(), started);
    }
}

fn child() -> Child {
    Child {
        session: SessionRef::new("runner", "pi", "summary"),
        project_root: None,
    }
}

async fn send_error(client: &Runner, send: SendKind) -> SummaryError {
    let model = ModelRef::new("test", "model");
    let how = Model {
        model: &model,
        decision_id: "decision",
        output_tokens: 1000,
        system: "system",
        deadline: tokio::time::Instant::now() + Duration::from_secs(2),
        continuation: true,
        creates_child: false,
        attribution: None,
        keep_child: false,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        plan: None,
        send,
    };
    match send_and_wait(client, &child(), "send", "prompt", &how, &mut None).await {
        Err(error) => error,
        Ok(_) => panic!("expected no summary reply"),
    }
}

fn wait(error: SummaryError) -> AccountWait {
    match error {
        SummaryError::AccountWait(wait) => wait,
        error => panic!("the wait counted as a failure: {error:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_paused_account_run_keeps_the_account_wait() {
    let resume = (now_ms() + 120_000) as u64;
    let mut status = RunStatus::new(states::PAUSED);
    status.reason = Some("account_limit".to_owned().into());
    status.resume_not_before_ms = Some(resume);
    let mut waits = Vec::new();
    for state in ["active", "paused"] {
        let client = Runner::waiting(status.clone());
        client
            .send_answers
            .lock()
            .unwrap()
            .push_back(Ok(SendReply::new(state)
                .with_run_id("r1")
                .with_pause_reason("account_limit")));
        let start = tokio::time::Instant::now();
        let refusal = wait(send_error(&client, SendKind::TurnTwo).await);
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(*client.polled_ids.lock().unwrap(), ["r1"]);
        assert_eq!(*client.cancelled.lock().unwrap(), 1);
        assert_eq!(*client.sends.lock().unwrap(), 1);
        assert_eq!(refusal.code, "account_limit_exhausted");
        assert_eq!(refusal.send, SendKind::TurnTwo);
        assert_eq!(refusal.until_ms, resume as i64);
        assert!(refusal.refusal.is_some());
        waits.push(refusal);
    }
    // Both waits have the same record apart from the wall-clock arrival time.
    waits[1].at_ms = waits[0].at_ms;
    assert_eq!(waits[0], waits[1]);
}

#[tokio::test(start_paused = true)]
async fn send_reply_contract_paused_person_run_is_cancelled_at_the_deadline() {
    let mut status: RunStatus = sample(AWAITS, "auth-required.after.run.status.json");
    status.state = states::PAUSED.into();
    let code = status.error.as_ref().unwrap().provider_code.clone();
    let client = Runner::waiting(status);
    client
        .send_answers
        .lock()
        .unwrap()
        .push_back(Ok(SendReply::new("paused")
            .with_run_id("r1")
            .with_pause_reason("auth_required")));
    let start = tokio::time::Instant::now();
    let refusal = wait(send_error(&client, SendKind::FactCheck).await);
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    assert_eq!(*client.sends.lock().unwrap(), 1);
    assert_eq!(*client.cancelled.lock().unwrap(), 1);
    assert_eq!(refusal.code, code);
    assert_eq!(refusal.send, SendKind::FactCheck);
    assert!(refusal.refusal.is_none());
    assert_eq!(
        refusal.until_ms - refusal.at_ms,
        super::super::account_wait::DEFAULT_WAIT_MS
    );
}

#[tokio::test(start_paused = true)]
async fn run_awaits_person_status_never_counts_a_summary_failure() {
    for state in [states::PAUSED, states::ACTIVE] {
        for cancels in [true, false] {
            let mut status: RunStatus = sample(AWAITS, "auth-required.after.run.status.json");
            status.state = state.into();
            let client = Runner {
                cancels,
                ..Runner::waiting(status)
            };
            let started = tokio::time::Instant::now();
            let refusal = wait(
                run(&client, None, &account_wait_send_tests::job())
                    .await
                    .unwrap_err(),
            );
            assert_eq!(tokio::time::Instant::now() - started, RUN_TIMEOUT);
            assert_eq!(
                refusal.until_ms,
                refusal.at_ms + super::super::account_wait::DEFAULT_WAIT_MS
            );
            assert_eq!(*client.sends.lock().unwrap(), 1, "no retries or fallbacks");
            assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Cancelled]);
            assert_eq!(*client.cancelled.lock().unwrap(), usize::from(cancels));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_person_status_accepts_the_normalized_provider_code() {
    let status = sample(CODES, "auth-required-codeless.store.after.run.status.json");
    let refusal = wait(send_error(&Runner::waiting(status), SendKind::FactCheck).await);
    assert_eq!(refusal.code, "auth_required");
    assert_eq!(
        refusal.until_ms,
        refusal.at_ms + super::super::account_wait::DEFAULT_WAIT_MS
    );
}

#[tokio::test(start_paused = true)]
async fn run_awaits_person_result_never_counts_a_summary_failure() {
    let mut result: RunResult = sample(AWAITS, "terminal-sign-in.after.run.result.json");
    // A person who needs to sign in does not have a runner-supplied retry time.
    result.awaits.as_mut().unwrap().next_ms = Some(u64::MAX);
    result.error.as_mut().unwrap().retry_after_secs = Some(1.0);
    let client = Runner::ended(result);
    let started = tokio::time::Instant::now();
    let refusal = wait(
        run(&client, None, &account_wait_send_tests::job())
            .await
            .unwrap_err(),
    );
    assert_eq!(
        tokio::time::Instant::now(),
        started,
        "fallbacks do not resend to a provider waiting for sign-in"
    );
    assert_eq!(
        refusal.until_ms,
        refusal.at_ms + super::super::account_wait::DEFAULT_WAIT_MS
    );
    assert_eq!(*client.sends.lock().unwrap(), 3);
    assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Cancelled; 3]);
    assert!(client.cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn run_awaits_person_nonterminal_result_survives_a_status_read_failure() {
    for state in [states::PAUSED, states::ACTIVE] {
        let mut run: RunResult = sample(AWAITS, "terminal-sign-in.after.run.result.json");
        run.state = state.into();
        let client = Runner::ended(run);
        let refusal = wait(send_error(&client, SendKind::TurnOne).await);
        assert_eq!(
            refusal.until_ms,
            refusal.at_ms + super::super::account_wait::DEFAULT_WAIT_MS
        );
        assert_eq!(*client.cancelled.lock().unwrap(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_nobody_status_keeps_the_timeout() {
    for state in [states::PAUSED, states::ACTIVE] {
        let mut status: RunStatus =
            sample(CODES, "terminal-unknown-code.store.after.run.status.json");
        status.state = state.into();
        let client = Runner::waiting(status);
        let started = tokio::time::Instant::now();
        assert_eq!(
            send_error(&client, SendKind::TurnOne).await,
            SummaryError::Failed("the run did not finish in time".into())
        );
        assert_eq!(
            tokio::time::Instant::now() - started,
            Duration::from_secs(2)
        );
        assert_eq!(*client.cancelled.lock().unwrap(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn audit_active_timeout_requests_child_cancellation() {
    let client = Runner::ended(RunResult::new("r1", states::ACTIVE));
    let error = send_error(&client, SendKind::TurnOne).await;
    assert!(matches!(error, SummaryError::Failed(_)));
    assert_eq!(*client.cancelled.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn pending_run_with_failed_reads_is_polled_until_deadline_then_cancelled() {
    let mut status: RunStatus = sample(CODES, "terminal-unknown-code.store.after.run.status.json");
    status.state = send_states::PENDING.into();
    let client = Runner {
        failed_reads: usize::MAX,
        ..Runner::waiting(status)
    };
    let started = tokio::time::Instant::now();
    assert_eq!(
        send_error(&client, SendKind::TurnOne).await,
        SummaryError::Failed("the run did not finish in time".into())
    );
    assert_eq!(started.elapsed(), Duration::from_secs(2));
    assert!(*client.reads.lock().unwrap() > 1);
    assert_eq!(*client.cancelled.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_result_rpc_failure_can_recover_at_the_next_poll() {
    let terminal = RunResult::new("r1", states::ERROR).with_error(RunError::new(
        "provider",
        "terminal result observed",
        "provider_error",
    ));
    let client = Runner {
        failed_reads: 1,
        ..Runner::ended(terminal)
    };
    assert!(matches!(send_error(&client, SendKind::Dream).await,
        SummaryError::Failed(error) if error.contains("terminal result observed")));
    assert_eq!(*client.reads.lock().unwrap(), 2);
    assert_eq!(*client.cancelled.lock().unwrap(), 0);
}

#[tokio::test(start_paused = true)]
async fn run_awaits_nobody_result_keeps_the_provider_failure() {
    for (set, name) in [
        (AWAITS, "terminal-final.after.run.result.json"),
        (CODES, "terminal-unknown-code.store.after.run.result.json"),
    ] {
        let client = Runner::ended(sample(set, name));
        assert!(matches!(
            send_error(&client, SendKind::TurnOne).await,
            SummaryError::Failed(_)
        ));
        assert_eq!(*client.cancelled.lock().unwrap(), 0);
    }
}

fn caller_account() -> RunResult {
    let mut run: RunResult = sample(AWAITS, "terminal-account.after.run.result.json");
    let error = run.error.as_mut().unwrap();
    error.retry_after_secs = Some(120.0);
    error.resets_at_ms = Some((now_ms() + 2_400_000) as u64);
    run.awaits.as_mut().unwrap().next_ms = Some((now_ms() + 600_000) as u64);
    run
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_status_next_precedes_resume_error_and_reset() {
    for state in [states::PAUSED, states::ACTIVE] {
        let run = caller_account();
        let next = run.awaits.as_ref().unwrap().next_ms.unwrap();
        let mut status = RunStatus::new(state).with_awaits(run.awaits.unwrap());
        status.error = run.error;
        status.resume_not_before_ms = Some((now_ms() + 1_200_000) as u64);
        let client = Runner::waiting(status);
        let refusal = wait(send_error(&client, SendKind::TurnOne).await);
        assert_eq!(refusal.until_ms, next as i64);
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_status_without_next_keeps_the_resume_floor() {
    let mut run = caller_account();
    run.awaits.as_mut().unwrap().next_ms = None;
    let resume = (now_ms() + 1_200_000) as u64;
    let mut status = RunStatus::new(states::PAUSED).with_awaits(run.awaits.unwrap());
    status.error = run.error;
    status.resume_not_before_ms = Some(resume);
    let refusal = wait(send_error(&Runner::waiting(status), SendKind::TurnOne).await);
    assert_eq!(refusal.until_ms, resume as i64);
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_result_next_precedes_error_hints_and_keeps_caps() {
    use super::super::account_wait::{MAX_WAIT_MS, MIN_WAIT_MS};
    for next in [0, (now_ms() + 600_000) as u64, u64::MAX] {
        let mut run = caller_account();
        run.awaits.as_mut().unwrap().next_ms = Some(next);
        let client = Runner::ended(run);
        let refusal = wait(send_error(&client, SendKind::TurnOne).await);
        let expected = i64::try_from(next)
            .unwrap_or(i64::MAX)
            .clamp(refusal.at_ms + MIN_WAIT_MS, refusal.at_ms + MAX_WAIT_MS);
        assert_eq!(refusal.until_ms, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_runner_status_cancels_an_account_pause_but_waits_for_a_held_tool() {
    for (name, account) in [
        ("held.after.run.status.json", false),
        ("account-limit.after.run.status.json", true),
    ] {
        let mut status: RunStatus = sample(AWAITS, name);
        let resume = (now_ms() + 600_000) as u64;
        if account {
            status.resume_not_before_ms = Some(resume);
            status.awaits.as_mut().unwrap().next_ms = Some(resume);
        }
        let client = Runner::waiting(status);
        let started = tokio::time::Instant::now();
        let error = send_error(&client, SendKind::TurnOne).await;
        assert_eq!(
            tokio::time::Instant::now() - started,
            if account {
                Duration::ZERO
            } else {
                Duration::from_secs(2)
            }
        );
        if account {
            assert_eq!(wait(error).until_ms, resume as i64);
        } else {
            assert!(matches!(error, SummaryError::Failed(_)));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_runner_result_waits_then_uses_existing_ending_rules() {
    // Runners declaring the run_awaits contract capability cannot put a
    // runner-owned wait on a terminal error. The defensive reader path still
    // must not cut the caller's deadline short when such a body arrives.
    let mut run: RunResult = sample(AWAITS, "terminal-final.after.run.result.json");
    run.awaits.as_mut().unwrap().party = AwaitParty::Runner;
    let client = Runner::ended(run);
    let started = tokio::time::Instant::now();
    assert!(matches!(
        send_error(&client, SendKind::TurnOne).await,
        SummaryError::Failed(_)
    ));
    assert_eq!(
        tokio::time::Instant::now() - started,
        Duration::from_secs(2)
    );
}

#[tokio::test(start_paused = true)]
async fn run_awaits_unknown_status_and_absent_status_keep_legacy_behavior() {
    for state in [states::PAUSED, states::ACTIVE] {
        for unknown in [true, false] {
            let mut status: RunStatus =
                sample(CODES, "auth-required-codeless.legacy.after.run.status.json");
            status.state = state.into();
            if unknown {
                let mut awaits = RunAwaits::new(AwaitParty::Unknown("future_party".into()), 1);
                awaits.next_ms = Some(u64::MAX);
                awaits.message = Some(AwaitMessage::new(
                    "Sign in to continue",
                    AwaitMessageFrom::Runner,
                ));
                status.awaits = Some(awaits);
            }
            let client = Runner::waiting(status);
            assert_eq!(
                send_error(&client, SendKind::TurnOne).await,
                SummaryError::Failed("the run did not finish in time".into())
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_unknown_result_and_absent_result_keep_legacy_behavior() {
    for unknown in [true, false] {
        let mut run = caller_account();
        run.awaits = unknown.then(|| {
            let mut awaits = RunAwaits::new(AwaitParty::Unknown("future_party".into()), 1);
            awaits.next_ms = Some(u64::MAX);
            awaits
        });
        let client = Runner::ended(run);
        let refusal = wait(send_error(&client, SendKind::TurnOne).await);
        assert_eq!(refusal.until_ms, refusal.at_ms + 120_000);
    }
}

fn transient(next: Option<u64>) -> RunResult {
    let mut run: RunResult = sample(CODES, "transient-codeless.store.after.run.result.json");
    run.awaits.as_mut().unwrap().next_ms = next;
    run
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_transient_direct_calls_wait_only_with_next_ms() {
    for send in [SendKind::TurnTwo, SendKind::FactCheck] {
        let next = (now_ms() + 600_000) as u64;
        let client = Runner::ended(transient(Some(next)));
        let refusal = wait(send_error(&client, send).await);
        assert_eq!(refusal.until_ms, next as i64);
        assert_eq!(refusal.send, send);
        let client = Runner::ended(transient(None));
        assert!(matches!(
            send_error(&client, send).await,
            SummaryError::Failed(_)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_transient_status_keeps_a_named_wait_at_the_deadline() {
    for state in [states::PAUSED, states::ACTIVE] {
        let next = (now_ms() + 600_000) as u64;
        let run = transient(Some(next));
        let mut status = RunStatus::new(state).with_awaits(run.awaits.unwrap());
        status.error = run.error;
        assert_eq!(
            wait(send_error(&Runner::waiting(status), SendKind::TurnOne).await).until_ms,
            next as i64
        );
    }
}

async fn attempt_on(
    client: &Runner,
    deadline: tokio::time::Instant,
) -> Result<(String, Child), SummaryError> {
    let target = Target {
        model: ModelRef::new("test", "model"),
        decision_id: "decision".into(),
        output_tokens: 1000,
        route_key: "test/model".into(),
    };
    let call_on = Call {
        prompts: &crate::summary::prompts::SummaryPrompts::bundled(),
        references: &[],
        keep_child: false,
        target: &target,
        child_harness: "pi",
        window: fit::Window {
            counter: crate::count::Counter::for_model(None),
            context_window: 400_000,
        },
        deadline,
        system: "system",
        attribution: None,
    };
    attempt(
        client,
        &account_wait_send_tests::job(),
        "summary",
        "prompt",
        &call_on,
        &mut Vec::new(),
        None,
        None,
    )
    .await
    .map_err(|failure| match failure {
        Failure::AccountWait(wait) => SummaryError::AccountWait(wait),
        Failure::Failed(error) => SummaryError::Failed(error),
        _ => panic!("unexpected retry outcome"),
    })
}

#[tokio::test(start_paused = true)]
async fn summary_model_retry_honors_the_structured_run_floor() {
    let failed = RunResult::new("r1", states::ERROR).with_error(
        RunError::new("transient", "Please try again.", "provider_error")
            .with_retry_after_secs(12.0),
    );
    let client = Runner::ended(failed);
    let mut completed = RunResult::new("r1", states::COMPLETED);
    completed.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
        ordinal: 1,
        mid: "answer".into(),
        text: "summary".into(),
    });
    client.results.lock().unwrap().push_back(completed);
    let started = tokio::time::Instant::now();
    let (text, _) = attempt_on(&client, started + Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(text, "summary");
    assert_eq!(started.elapsed(), Duration::from_secs(12));
    assert_eq!(*client.sends.lock().unwrap(), 2);
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_transient_retry_honors_next_and_existing_backoff() {
    for floor_ms in [0, 10_000] {
        let planned = std::time::Instant::now();
        let client = Runner::ended(transient(Some((now_ms() + floor_ms) as u64)));
        let mut completed = RunResult::new("r1", states::COMPLETED);
        completed.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
            ordinal: 1,
            mid: "answer".into(),
            text: "summary".into(),
        });
        client.results.lock().unwrap().push_back(completed);
        let started = tokio::time::Instant::now();
        let (text, _) = attempt_on(&client, started + Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(text, "summary");
        let elapsed = tokio::time::Instant::now() - started;
        if floor_ms == 0 {
            // The first backoff is 2 s plus up to a full second of jitter, so
            // exactly 3 s is a legal wait and the range includes it.
            assert!((Duration::from_secs(2)..=Duration::from_secs(3)).contains(&elapsed));
        } else {
            // The floor is a wall-clock time, so the wait is the 10 s less the
            // real time that passed before the retry was planned. Measure that
            // time instead of assuming the machine is fast; 2 ms cover the two
            // readings' rounding to whole milliseconds.
            let least = Duration::from_secs(10)
                .saturating_sub(planned.elapsed() + Duration::from_millis(2));
            assert!((least..=Duration::from_secs(10)).contains(&elapsed));
        }
        assert_eq!(*client.sends.lock().unwrap(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_transient_past_the_run_deadline_is_not_an_attempt() {
    let next = (now_ms() + 600_000) as u64;
    let client = Runner::ended(transient(Some(next)));
    let started = tokio::time::Instant::now();
    let refusal = wait(
        attempt_on(&client, started + Duration::from_secs(2))
            .await
            .unwrap_err(),
    );
    assert_eq!(refusal.until_ms, next as i64);
    assert_eq!(
        tokio::time::Instant::now(),
        started,
        "do not sleep towards an unusable floor"
    );
    assert_eq!(*client.sends.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn run_awaits_caller_transient_next_keeps_the_existing_retry_count() {
    let client = Runner::ended(transient(Some(0)));
    let error = attempt_on(
        &client,
        tokio::time::Instant::now() + Duration::from_secs(60),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, SummaryError::Failed(_)));
    assert_eq!(*client.sends.lock().unwrap(), 1 + MAX_RETRIES);
}

#[test]
fn run_awaits_real_bodies_match_their_published_hashes() {
    use sha2::{Digest, Sha256};
    for set in [AWAITS, CODES] {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(set);
        for line in std::fs::read_to_string(root.join("SHA256SUMS"))
            .unwrap()
            .lines()
        {
            let (expected, name) = line.split_once("  ").unwrap();
            let bytes = std::fs::read(root.join(name)).unwrap();
            if name.ends_with("run.status.json") {
                let _: RunStatus = serde_json::from_slice(&bytes).unwrap();
            } else {
                let _: RunResult = serde_json::from_slice(&bytes).unwrap();
            }
            assert_eq!(
                format!("{:x}", Sha256::digest(bytes)),
                expected,
                "{set}/{name}"
            );
        }
    }
}
