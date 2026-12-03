//! Thalamus child-run replies, from wire decoding through historian bookkeeping.

use super::{head, ready_history};
use crate::client::{Child, ClientError, RunnerClient};
use crate::context_db::ContextDb;
use crate::routing::{RouteError, Router};
use crate::search::background::Background;
use crate::summary::{run, telemetry};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::awaits::AwaitParty;
use cortexkit_role_llm_runner::run::{
    states, RunReason, RunResult, RunResultRequest, RunStatus, RunStatusRequest,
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

fn bytes(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(ROOT).join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn reply<T: DeserializeOwned>(harness: &str, body: &str) -> T {
    let name = format!("{harness}-{body}.json");
    // The capture contains the operation body; child_call passes the enclosing
    // runner reply to this same wire decoder.
    let mut envelope = br#"{"result":"#.to_vec();
    envelope.extend(bytes(&name));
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
    SignInResult,
}

struct Runner {
    base: Client,
    harness: &'static str,
    run_id: &'static str,
    capture: Capture,
    sends: Mutex<Vec<(Instant, String)>>,
    results: Mutex<usize>,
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
            sends: Mutex::default(),
            results: Mutex::default(),
            statuses: Mutex::default(),
            cancels: Mutex::default(),
            reports: Mutex::default(),
        }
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
        if self.capture == Capture::SignInResult {
            // Every selected route in this scripted run ends the same way.
            let result: RunResult = reply(self.harness, "sign-in-needed-run-result");
            assert_eq!(result.run_id, request.run_id);
            assert_eq!(result.state, states::ERROR);
            let error = result.error.as_ref().unwrap();
            assert_eq!(error.provider_code, "auth_required");
            assert_eq!(error.class, "auth_required");
            Ok(result)
        } else {
            // To exercise status at cleanup, keep the preceding result active.
            Ok(RunResult::new(self.run_id, states::ACTIVE))
        }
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
            Capture::SignInStatus => "sign-in-needed-run-status",
            Capture::SignInResult => panic!("terminal result should not need a status read"),
        };
        let status: RunStatus = reply(self.harness, body);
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
async fn thalamus_sign_in_status_prevents_cancel_but_does_not_replace_the_result() {
    for case in HARNESSES {
        let client = Runner::new(case, Capture::SignInStatus);
        let mut job = run::account_wait_send_tests::job();
        job.child_harness = Some(client.harness.into());
        let deadline = Instant::now() + run::RUN_TIMEOUT;
        let error = run::run(&client, None, &job).await.unwrap_err();

        // The last result was active. A terminal status at cleanup proves
        // there is nothing to cancel; its diagnostics are not a run result.
        assert!(
            matches!(&error, run::SummaryError::Failed(message) if message.starts_with("the run did not finish in time") && !message.contains(SIGN_IN)),
            "{}: {error}",
            client.harness
        );
        assert_eq!(telemetry::summary_error_class(&error), "timeout");
        assert_eq!(Instant::now(), deadline);
        assert_eq!(*client.statuses.lock().unwrap(), [deadline]);
        assert!(client.cancels.lock().unwrap().is_empty());
        assert_eq!(client.sends.lock().unwrap().len(), 1);
        assert_eq!(*client.reports.lock().unwrap(), [Outcome::Failed]);
    }
}

#[tokio::test(start_paused = true)]
async fn thalamus_sign_in_result_is_a_provider_failure_and_falls_back_without_retry() {
    for case in HARNESSES {
        let client = Arc::new(Runner::new(case, Capture::SignInResult));
        let (mut session, _, settings) = head(ready_history());
        let mut job = session
            .decide_notice(&settings)
            .summary
            .expect("summary due");
        job.child_harness = Some(client.harness.into());
        let spent = session.drain.spent;
        assert!(spent > 0);
        let dir = tempfile::tempdir().unwrap();
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let writer = Background::new(client.clone(), db.path.clone(), db.message_index.clone());
        let record =
            telemetry::Record::start(writer.historian_writer(), job.session.clone(), job.trigger);

        let started = Instant::now();
        let result = run::run_tracked(client.as_ref(), Some(&db), &job, Some(record)).await;
        let Err(run::SummaryError::Failed(error)) = &result else {
            panic!(
                "{}: expected a failed summary, got {result:?}",
                client.harness
            );
        };
        assert!(
            error.starts_with(&format!("the run ended error: {SIGN_IN}")),
            "{error}"
        );
        let last_error = error.clone();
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
        assert_eq!(*client.reports.lock().unwrap(), vec![Outcome::Failed; 3]);
        assert!(client.statuses.lock().unwrap().is_empty());
        assert!(client.cancels.lock().unwrap().is_empty());

        assert!(session
            .summary_finished(client.as_ref(), &settings, result, run::now_ms())
            .await
            .is_none());
        let meta = session.app_snapshot().meta;
        assert_eq!(meta["compartment_in_progress"], false);
        assert_eq!(meta["compartment_count"], 0);
        assert_eq!(meta["historian_failure_count"], 1);
        assert_eq!(meta["historian_failures_since_success"], 1);
        assert_eq!(meta["historian_last_error"], last_error);
        assert!(!session.summaries_wait_for_account());
        assert_eq!(
            session.drain.spent, spent,
            "the failed summary keeps its reservation"
        );
        let failed_at = session.drain.failure_at;
        assert!(failed_at > 0);
        assert_eq!(meta["historian_last_error_at_ms"], failed_at);
        assert!(session.drain.in_failure_backoff(failed_at + 59_999));
        assert!(!session.drain.in_failure_backoff(failed_at + 60_000));

        assert_eq!(writer.historian_idle().await, Some(Ok(())));
        assert_sign_in_record(&db, &job.session);
    }
}

fn assert_sign_in_record(db: &ContextDb, owner: &SessionRef) {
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
        ("failed", "provider_error", 3, 0)
    );
    let invocation = telemetry::first_invocation(db, owner);
    assert_eq!(invocation["status"], "failed");
    assert_eq!(invocation["error"], "provider_error");
}
