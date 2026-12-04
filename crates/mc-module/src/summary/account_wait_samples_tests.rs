//! Thalamus child-run replies, from wire decoding through historian bookkeeping.

use super::{head, ready_history};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{RouteError, Router};
use crate::search::background::Background;
use crate::summary::account_wait::{DEFAULT_WAIT_MS, TEST_NOW_MS};
use crate::summary::{run, telemetry};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::awaits::{AwaitAction, AwaitParty};
use cortexkit_role_llm_runner::run::{
    states, FinalMessage, RunError, RunReason, RunResult, RunResultRequest, RunStatus,
    RunStatusRequest, RunUsage,
};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_llm_runner::wire::read_reply;
use cortexkit_role_routing::report::{Outcome, ReportRequest};
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use serde::de::DeserializeOwned;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::future::{poll_fn, Future};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::time::Instant;

use run::account_wait_send_tests::{Answer, Client};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/account-waits-v1");
const HARNESSES: [(&str, &str); 3] = [
    ("claude-code", "run_30185921a73a92ce2bd67fa2"),
    ("opencode2", "run_0c9ea265131e9fea60f7b9ae"),
    ("pi", "run_1d1c48d7f820312c73b2f868"),
];
const SIGN_IN: &str = "the account for the run's model request needs a new sign-in; continue the work once the person has signed in";
const PROVIDER_FAILURE: &str = "provider failed after one step";
const NOW_MS: i64 = 10_000_000;

#[path = "account_wait_samples_v2_tests.rs"]
mod v2;

fn recorded_sign_in_steps(harness: &str) -> u64 {
    match harness {
        "claude-code" | "pi" => 1,
        "opencode2" => 0,
        _ => unreachable!("no account recording for {harness}"),
    }
}

fn bytes(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(ROOT).join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn reply_at<T: DeserializeOwned>(root: &str, harness: &str, body: &str) -> T {
    let name = format!("{harness}-{body}.json");
    let bytes = std::fs::read(Path::new(root).join(&name))
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    decode_reply(&name, &bytes)
}

fn decode_reply<T: DeserializeOwned>(name: &str, body: &[u8]) -> T {
    // The capture contains the operation body; child_call passes the enclosing
    // runner reply to this same wire decoder.
    let mut envelope = br#"{"result":"#.to_vec();
    envelope.extend(body);
    envelope.push(b'}');
    read_reply(&envelope).unwrap_or_else(|error| panic!("{name}: {error:?}"))
}

#[test]
fn thalamus_account_recordings_match_the_published_sums() {
    let sums = bytes("SHA256SUMS");
    assert_eq!(
        format!("{:x}", Sha256::digest(&sums)),
        "52c675d6119cf79e3453b0453e54a663df281c92d169c574d8b663b05838a224"
    );
    let mut listed = BTreeSet::new();
    for line in std::str::from_utf8(&sums).unwrap().lines() {
        let (expected, name) = line.split_once("  ").unwrap();
        assert!(listed.insert(name.to_owned()), "duplicate hash for {name}");
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes(name))),
            expected,
            "{name}"
        );
    }
    let files: BTreeSet<_> = std::fs::read_dir(ROOT)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "SHA256SUMS")
        .collect();
    assert_eq!(files, listed);
    assert_eq!(files.len(), 22);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Capture {
    WaitStatus,
    SignInStatus,
    SignInStatusResultFails,
    SignInStatusResultActive,
    SignInResult,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recording {
    V1,
    V2,
}

impl Recording {
    fn root(self) -> &'static str {
        match self {
            Self::V1 => ROOT,
            Self::V2 => v2::ROOT,
        }
    }

    fn harnesses(self) -> [(&'static str, &'static str); 3] {
        match self {
            Self::V1 => HARNESSES,
            Self::V2 => [
                HARNESSES[0],
                HARNESSES[1],
                ("pi", "run_eb1910117f1f15515ab94662"),
            ],
        }
    }
}

struct Runner {
    base: Client,
    harness: &'static str,
    run_id: &'static str,
    capture: Capture,
    recording: Recording,
    succeeds_on: Option<usize>,
    fails_on: Option<usize>,
    sends: Mutex<Vec<(Instant, String)>>,
    prompt: Mutex<Option<String>>,
    results: Mutex<usize>,
    results_after_status: Mutex<Vec<Instant>>,
    statuses: Mutex<Vec<Instant>>,
    cancels: Mutex<Vec<Instant>>,
    reports: Mutex<Vec<Outcome>>,
}

impl Runner {
    fn new((harness, run_id): (&'static str, &'static str), capture: Capture) -> Self {
        Self {
            base: Client::new(Answer::RunEndsFinal).with_entries(ready_history()),
            harness,
            run_id,
            capture,
            recording: Recording::V1,
            succeeds_on: None,
            fails_on: None,
            sends: Mutex::default(),
            prompt: Mutex::default(),
            results: Mutex::default(),
            results_after_status: Mutex::default(),
            statuses: Mutex::default(),
            cancels: Mutex::default(),
            reports: Mutex::default(),
        }
    }

    fn sign_in_result(&self) -> RunResult {
        let result: RunResult = reply_at(
            self.recording.root(),
            self.harness,
            "sign-in-needed-run-result",
        );
        assert_eq!(result.state, states::ERROR);
        let error = result.error.as_ref().unwrap();
        assert_eq!(error.provider_code, "auth_required");
        assert_eq!(error.class, "auth_required");
        if self.recording == Recording::V2 {
            let wait = result.awaits.as_ref().unwrap();
            assert_eq!(wait.party, AwaitParty::Person);
            assert_eq!(wait.person.as_ref().unwrap().action, AwaitAction::SignIn);
        } else {
            assert!(result.awaits.is_none());
        }
        let usage = result.usage.as_ref().unwrap();
        let steps = recorded_sign_in_steps(self.harness);
        assert_eq!((usage.steps, usage.unreported_steps), (steps, steps));
        assert_eq!(
            [
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.cache_write_tokens,
                usage.output_tokens,
                usage.reasoning_tokens
            ],
            [None; 5]
        );
        result
    }
}

impl RunnerClient for Runner {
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
        assert_eq!(child.session.harness, self.harness);
        assert_eq!(request.send_id, child.session.session);
        *self.prompt.lock().unwrap() = request.prompt;
        self.sends
            .lock()
            .unwrap()
            .push((Instant::now(), request.send_id));
        Ok(SendReply::new(states::ACTIVE).with_run_id(self.run_id))
    }
    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        assert_eq!(request.run_id, self.run_id);
        *self.results.lock().unwrap() += 1;
        let sends = self.sends.lock().unwrap().len();
        if self.succeeds_on == Some(sends) {
            let prompt = self.prompt.lock().unwrap();
            let mut result = RunResult::new(self.run_id, states::COMPLETED);
            result.final_message = Some(FinalMessage {
                mid: "reply".into(),
                ordinal: 1,
                text: mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(
                    prompt.as_deref().unwrap(),
                )),
            });
            return Ok(result);
        }
        if self.fails_on == Some(sends) {
            let mut result = RunResult::new(self.run_id, states::ERROR).with_error(RunError::new(
                "provider",
                PROVIDER_FAILURE,
                "provider_error",
            ));
            let mut usage = RunUsage::new();
            usage.steps = 1;
            usage.output_tokens = Some(12);
            result.usage = Some(usage);
            return Ok(result);
        }
        if self.capture == Capture::SignInResult {
            let result = self.sign_in_result();
            assert_eq!(result.run_id, request.run_id);
            return Ok(result);
        }
        if !self.statuses.lock().unwrap().is_empty() {
            self.results_after_status
                .lock()
                .unwrap()
                .push(Instant::now());
            match self.capture {
                Capture::SignInStatus => return Ok(self.sign_in_result()),
                Capture::SignInStatusResultFails => return Err(ClientError::new("lost result")),
                _ => {}
            }
        }
        // To exercise status at cleanup, keep the preceding result active.
        Ok(RunResult::new(self.run_id, states::ACTIVE))
    }
    async fn child_status(
        &self,
        _: &Child,
        request: RunStatusRequest,
    ) -> Result<RunStatus, ClientError> {
        assert_eq!(request.run_id.as_deref(), Some(self.run_id));
        self.statuses.lock().unwrap().push(Instant::now());
        let body = match self.capture {
            Capture::WaitStatus => "waiting-for-account-run-status",
            Capture::SignInStatus
            | Capture::SignInStatusResultFails
            | Capture::SignInStatusResultActive => "sign-in-needed-run-status",
            Capture::SignInResult => panic!("terminal result should not need a status read"),
        };
        let status: RunStatus = reply_at(self.recording.root(), self.harness, body);
        if self.capture == Capture::WaitStatus {
            assert_eq!(status.state, states::ACTIVE);
            let wait = status.awaits.as_ref().unwrap();
            assert_eq!(wait.party, AwaitParty::Runner);
            assert_eq!(
                wait.reason,
                Some(RunReason::Unknown("account_selection_unavailable".into()))
            );
            assert!(wait.next_ms.is_some());
        } else {
            assert_eq!(status.state, states::ERROR);
            let error = status.error.as_ref().unwrap();
            assert_eq!(error.provider_code, "auth_required");
            assert_eq!(error.message, SIGN_IN);
        }
        Ok(status)
    }
    async fn cancel_child_run(&self, _: &Child, run_id: &str) -> Result<bool, ClientError> {
        assert_eq!(run_id, self.run_id);
        self.cancels.lock().unwrap().push(Instant::now());
        Ok(true)
    }
}

impl Router for Runner {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        self.base.select(request).await
    }

    async fn report(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push(request.outcome);
    }
}

#[tokio::test(start_paused = true)]
async fn thalamus_wait_status_keeps_the_named_run_until_the_summary_deadline() {
    for (harness, _) in HARNESSES {
        let client = Runner::new((harness, "waiting-run"), Capture::WaitStatus);
        let (mut session, _, settings) = head(ready_history());
        let mut job = session
            .decide_notice(&settings)
            .summary
            .expect("summary due");
        job.child_harness = Some(harness.into());

        let started = Instant::now();
        let timeout = Duration::from_secs(20 * 60);
        let deadline = started + timeout;
        let mut running = std::pin::pin!(run::run(&client, None, &job));
        poll_fn(|cx| {
            assert!(running.as_mut().poll(cx).is_pending(), "{harness}");
            Poll::Ready(())
        })
        .await;
        tokio::time::advance(timeout - Duration::from_millis(1)).await;
        poll_fn(|cx| {
            assert!(running.as_mut().poll(cx).is_pending(), "{harness}");
            Poll::Ready(())
        })
        .await;
        let meta = session.app_snapshot().meta;
        assert_eq!(meta["compartment_in_progress"], true);
        assert_eq!(meta["historian_failure_count"], 0);
        assert_eq!(meta["historian_last_error"], Value::Null);
        assert!(session.decide_notice(&settings).summary.is_none());
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert!(*client.results.lock().unwrap() > 1, "{harness}");
        assert!(client.statuses.lock().unwrap().is_empty());
        assert!(client.cancels.lock().unwrap().is_empty());
        assert!(client.reports.lock().unwrap().is_empty());

        let result = running.await;
        assert!(
            matches!(&result, Err(run::SummaryError::Failed(error)) if error.starts_with("the run did not finish in time")),
            "{harness}: {result:?}"
        );
        assert_eq!(Instant::now(), deadline);
        assert_eq!(*client.statuses.lock().unwrap(), [deadline]);
        assert_eq!(*client.cancels.lock().unwrap(), [deadline]);
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!(client.base.requests.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Failed]);
        session
            .summary_finished(&client, &settings, result, run::now_ms())
            .await;
        let meta = session.app_snapshot().meta;
        assert_eq!(meta["compartment_in_progress"], false);
        assert_eq!(
            meta["historian_failure_count"], 1,
            "the timeout, not the wait"
        );
        assert!(!session.summaries_wait_for_account());
    }
}

#[tokio::test(start_paused = true)]
async fn thalamus_sign_in_status_reads_the_result_once_at_the_deadline() {
    for (recording, case) in [Recording::V1, Recording::V2]
        .into_iter()
        .flat_map(|recording| recording.harnesses().map(|case| (recording, case)))
    {
        let mut client = Runner::new(case, Capture::SignInStatus);
        client.recording = recording;
        let mut job = run::account_wait_send_tests::job();
        job.child_harness = Some(client.harness.into());
        let deadline = Instant::now() + run::RUN_TIMEOUT;
        let error = TEST_NOW_MS
            .scope(NOW_MS, run::run(&client, None, &job))
            .await
            .unwrap_err();

        // A terminal status proves there is nothing to cancel, but the
        // decision to wait comes from the terminal result, not status text.
        assert_person_wait(&error, NOW_MS);
        assert_eq!(telemetry::summary_error_class(&error), "account_wait");
        assert_eq!(Instant::now(), deadline);
        assert_eq!(*client.statuses.lock().unwrap(), [deadline]);
        assert_eq!(*client.results_after_status.lock().unwrap(), [deadline]);
        assert!(client.cancels.lock().unwrap().is_empty());
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Cancelled]);
    }
}

#[tokio::test(start_paused = true)]
async fn account_wait_terminal_status_without_a_terminal_result_still_times_out() {
    for capture in [
        Capture::SignInStatusResultFails,
        Capture::SignInStatusResultActive,
    ] {
        let client = Runner::new(HARNESSES[0], capture);
        let mut job = run::account_wait_send_tests::job();
        job.child_harness = Some(client.harness.into());
        let deadline = Instant::now() + run::RUN_TIMEOUT;
        let error = run::run(&client, None, &job).await.unwrap_err();

        assert!(
            matches!(&error, run::SummaryError::Failed(message) if message.starts_with("the run did not finish in time") && !message.contains(SIGN_IN)),
            "{error}"
        );
        assert_eq!(telemetry::summary_error_class(&error), "timeout");
        assert_eq!(Instant::now(), deadline);
        assert_eq!(*client.statuses.lock().unwrap(), [deadline]);
        assert_eq!(*client.results_after_status.lock().unwrap(), [deadline]);
        assert!(client.cancels.lock().unwrap().is_empty());
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Failed]);
    }
}

fn assert_person_wait(error: &run::SummaryError, now: i64) {
    let run::SummaryError::AccountWait(wait) = error else {
        panic!("expected a person wait, got {error:?}");
    };
    assert_eq!(wait.person_ending.as_deref(), Some(SIGN_IN));
    assert_eq!(wait.at_ms, now);
    assert_eq!(wait.until_ms, now + DEFAULT_WAIT_MS);
    assert!(wait.refusal.is_none());
}

#[tokio::test(start_paused = true)]
async fn thalamus_sign_in_results_fall_back_then_wait_without_spending_an_attempt() {
    assert_all_sign_in_routes_wait(Recording::V1).await;
}

#[tokio::test(start_paused = true)]
async fn thalamus_v2_sign_in_results_are_recorded_as_a_summary_wait() {
    assert_all_sign_in_routes_wait(Recording::V2).await;
}

async fn assert_all_sign_in_routes_wait(recording: Recording) {
    for case in recording.harnesses() {
        // The app replica reads the wall clock on its own thread. Start the
        // simulated run at the same time so the wait is live for that read.
        let now = crate::summary::account_wait::now_ms();
        let mut client = Runner::new(case, Capture::SignInResult);
        client.recording = recording;
        client.succeeds_on = Some(4);
        let client = Arc::new(client);
        let (mut session, parent, settings) = head(ready_history());
        *parent.entries.lock().unwrap() = ready_history();
        let mut job = session
            .decide_notice(&settings)
            .summary
            .expect("summary due");
        job.child_harness = Some(client.harness.into());
        let spent = session.drain.spent;
        assert!(spent > 0);
        session.app.failures = 5;
        session.app.failures_since_success = 2;
        session.app.last_error = Some("earlier failure".into());
        session.app.last_error_at_ms = Some(now - DEFAULT_WAIT_MS);
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let writer = Background::new(client.clone(), db.path.clone(), db.message_index.clone());
        let record =
            telemetry::Record::start(writer.historian_writer(), job.session.clone(), job.trigger);

        let started = Instant::now();
        let result = TEST_NOW_MS
            .scope(
                now,
                run::run_tracked(client.as_ref(), Some(&db), &job, Some(record)),
            )
            .await;
        assert_person_wait(result.as_ref().unwrap_err(), now);
        {
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), 3);
            assert!(
                sends.iter().all(|(at, _)| *at == started),
                "no same-route retry delay"
            );
            assert_eq!(
                sends
                    .iter()
                    .map(|(_, id)| id)
                    .collect::<BTreeSet<_>>()
                    .len(),
                3
            );
            let requests = client.base.requests.lock().unwrap();
            let excluded: Vec<Vec<&str>> = requests
                .iter()
                .map(|request| {
                    request
                        .exclude
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(String::as_str)
                        .collect()
                })
                .collect();
            assert_eq!(
                excluded,
                [
                    vec![],
                    vec!["test/model-1"],
                    vec!["test/model-1", "test/model-2"]
                ]
            );
        }
        assert_eq!(*client.results.lock().unwrap(), 3);
        assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Cancelled; 3]);
        assert!(client.statuses.lock().unwrap().is_empty());
        assert!(client.cancels.lock().unwrap().is_empty());

        TEST_NOW_MS
            .scope(now, async {
                assert!(session
                    .summary_finished(client.as_ref(), &settings, result, now)
                    .await
                    .is_none());
                assert!(session.summaries_wait_for_account());
                let app = crate::app_read::AppRead::new(None, None);
                session.app_publish_update(&app, false);
                let read = app
                    .read(
                        "session_data.read",
                        serde_json::json!({"session":session.key,"section":"summarizer"}),
                    )
                    .await
                    .unwrap();
                let summarizer = &read["row"]["summarizer"];
                assert_eq!(summarizer["state"], "waiting");
                assert_eq!(summarizer["on"], "person");
                assert!(
                    session.account_wait_admits(95.0).is_none(),
                    "a person has to act before retrying"
                );
            })
            .await;
        let meta = session.app_snapshot().meta;
        assert_eq!(meta["compartment_in_progress"], false);
        assert_eq!(meta["compartment_count"], 0);
        assert_eq!(meta["historian_failure_count"], 5);
        assert_eq!(meta["historian_failures_since_success"], 2);
        assert_eq!(meta["historian_last_error"], "earlier failure");
        assert_eq!(meta["historian_last_error_at_ms"], now - DEFAULT_WAIT_MS);
        assert_eq!(session.drain.failure_at, 0, "no failure backoff");
        assert_eq!(session.drain.spent, 0, "the wait releases its reservation");

        let floor = Duration::from_millis(DEFAULT_WAIT_MS as u64);
        tokio::time::advance(floor - Duration::from_millis(1)).await;
        let wall_now = || now + started.elapsed().as_millis() as i64;
        TEST_NOW_MS
            .scope(wall_now(), async {
                assert!(session.decide_notice(&settings).summary.is_none());
                assert!(session.decide_notice(&settings).summary.is_none());
            })
            .await;
        assert_eq!(client.sends.lock().unwrap().len(), 3);

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(wall_now(), now + DEFAULT_WAIT_MS);
        TEST_NOW_MS
            .scope(wall_now(), async {
                let mut fresh = session
                    .decide_notice(&settings)
                    .summary
                    .expect("summary due at its wait floor");
                fresh.child_harness = Some(client.harness.into());
                let result = run::run(client.as_ref(), None, &fresh).await;
                assert!(matches!(&result, Ok(Some(_))), "{result:?}");
                session
                    .summary_finished(&parent, &settings, result, wall_now())
                    .await;
                assert!(session.account_wait.is_none());
            })
            .await;
        assert!(!session.summaries.is_empty());
        {
            let sends = client.sends.lock().unwrap();
            assert_eq!(sends.len(), 4);
            assert_eq!(sends[3].0, started + floor);
            assert!(sends[..3].iter().all(|(_, id)| id != &sends[3].1));
        }

        assert_eq!(writer.historian_idle().await, Some(Ok(())));
        let requests = if recorded_sign_in_steps(client.harness) == 0 {
            0
        } else {
            3
        };
        assert_sign_in_record(&db, &job.session, "noop", "account_wait", requests);
    }
}

#[tokio::test(start_paused = true)]
async fn account_wait_sign_in_then_success_publishes_without_a_wait_or_failure() {
    let mut client = Runner::new(HARNESSES[1], Capture::SignInResult);
    client.succeeds_on = Some(2);
    let (mut session, parent, settings) = head(ready_history());
    *parent.entries.lock().unwrap() = ready_history();
    let mut job = session
        .decide_notice(&settings)
        .summary
        .expect("summary due");
    job.child_harness = Some(client.harness.into());

    let result = run::run(&client, None, &job).await;
    assert!(matches!(&result, Ok(Some(_))), "{result:?}");
    session
        .summary_finished(&parent, &settings, result, run::now_ms())
        .await;
    let meta = session.app_snapshot().meta;
    assert!(!session.summaries.is_empty());
    assert_eq!(meta["historian_failure_count"], 0);
    assert_eq!(meta["historian_failures_since_success"], 0);
    assert_eq!(meta["historian_last_error"], Value::Null);
    assert!(session.account_wait.is_none());
    assert_eq!(client.sends.lock().unwrap().len(), 2);
    assert_eq!(
        *client.reports.lock().unwrap(),
        [Outcome::Cancelled, Outcome::Completed]
    );
}

#[tokio::test(start_paused = true)]
async fn account_wait_sign_in_and_a_provider_failure_count_only_the_real_failure() {
    for failed_route in [1, 2, 3] {
        let mut client = Runner::new(HARNESSES[1], Capture::SignInResult);
        client.fails_on = Some(failed_route);
        let client = Arc::new(client);
        let (mut session, _, settings) = head(ready_history());
        let mut job = session
            .decide_notice(&settings)
            .summary
            .expect("summary due");
        job.child_harness = Some(client.harness.into());
        let spent = session.drain.spent;
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let writer = Background::new(client.clone(), db.path.clone(), db.message_index.clone());
        let record =
            telemetry::Record::start(writer.historian_writer(), job.session.clone(), job.trigger);

        let result = run::run_tracked(client.as_ref(), Some(&db), &job, Some(record)).await;
        assert!(
            matches!(&result, Err(run::SummaryError::Failed(error)) if error.starts_with(&format!("the run ended error: {PROVIDER_FAILURE}")) && error.contains(SIGN_IN)),
            "expected the real failure with sign-in context, got {result:?}"
        );
        session
            .summary_finished(client.as_ref(), &settings, result, run::now_ms())
            .await;
        let meta = session.app_snapshot().meta;
        assert_eq!(meta["compartment_count"], 0);
        assert_eq!(meta["historian_failure_count"], 1);
        assert_eq!(meta["historian_failures_since_success"], 1);
        let last_error = meta["historian_last_error"].as_str().unwrap();
        assert!(last_error.contains(PROVIDER_FAILURE) && last_error.contains(SIGN_IN));
        assert_eq!(
            session.drain.spent, spent,
            "a real failure spends the reservation"
        );
        assert!(session
            .drain
            .in_failure_backoff(session.drain.failure_at + 59_999));
        assert!(session.account_wait.is_none());
        let mut reports = vec![Outcome::Cancelled; 3];
        reports[failed_route - 1] = Outcome::Failed;
        assert_eq!(*client.reports.lock().unwrap(), reports);

        assert_eq!(writer.historian_idle().await, Some(Ok(())));
        assert_sign_in_record(&db, &job.session, "failed", "provider_error", 1);
        assert_eq!(
            telemetry::first_invocation(&db, &job.session)["output_tokens"],
            12
        );
    }
}

#[tokio::test(start_paused = true)]
async fn account_wait_after_paid_route_failure_does_not_hold_the_chat() {
    let mut client = Runner::new(HARNESSES[1], Capture::SignInResult);
    client.fails_on = Some(1);
    let reset = NOW_MS + 5 * 60 * 60_000;
    client.base = client.base.with_route_refusal_after(
        1,
        RouteError {
            code: "no_route".into(),
            message: "fixture fallback account is unavailable".into(),
            detail: Some(serde_json::json!({"reason":"quota_or_cooldown","reset_at_ms":reset})),
        },
    );
    let (mut session, _, settings) = head(ready_history());
    let mut job = session
        .decide_notice(&settings)
        .summary
        .expect("summary due");
    job.child_harness = Some(client.harness.into());
    let spent = session.drain.spent;
    TEST_NOW_MS.scope(NOW_MS, async {
        let result = run::run(&client, None, &job).await;
        assert!(matches!(&result, Err(run::SummaryError::Failed(error)) if error.starts_with(&format!("the run ended error: {PROVIDER_FAILURE}"))), "{result:?}");
        assert_eq!(client.base.requests.lock().unwrap().len(), 2);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Failed]);
        session.summary_finished(&client, &settings, result, NOW_MS).await;
        assert!(!session.summaries_wait_for_account());
        assert!(session.account_wait.is_none());
        assert_eq!(session.app_snapshot().meta["historian_failure_count"], 1);
        assert_eq!(session.drain.spent, spent);
        let failure = session.drain.failure_at;
        assert!(session.drain.in_failure_backoff(failure + 59_999));
        assert!(!session.drain.in_failure_backoff(failure + 60_000));
    }).await;
}

fn assert_sign_in_record(
    db: &ContextDb,
    owner: &SessionRef,
    expected_status: &str,
    expected_reason: &str,
    expected_requests: i64,
) {
    let (status, reason, requests, compartments): (String, String, i64, i64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT status, failure_reason, json_extract(facts_by_category_json, '$.requests'),
                        compartments_produced FROM historian_runs WHERE session_id = ?1 AND harness = ?2",
                [&owner.session, &owner.harness],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
        })
        .unwrap();
    assert_eq!(
        (status.as_str(), reason.as_str(), requests, compartments),
        (expected_status, expected_reason, expected_requests, 0)
    );
    let invocations: (i64, i64) = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT COUNT(*), COUNT(CASE WHEN status = 'failed' AND error = ?3 THEN 1 END)
                    FROM subagent_invocations WHERE session_id = ?1 AND harness = ?2",
                [
                    owner.session.as_str(),
                    owner.harness.as_str(),
                    expected_reason,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!(invocations, (expected_requests, expected_requests));
}
