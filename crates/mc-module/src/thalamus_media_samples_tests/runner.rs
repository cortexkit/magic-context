use std::sync::atomic::{AtomicBool, Ordering};

use cortexkit_role_compaction::read::{ReadPage, ReadRequest, SessionRef};
use cortexkit_role_compaction::setup::ModelRef;
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::cache::Ttl;
use cortexkit_role_llm_runner::live::LiveEvent;
use cortexkit_role_llm_runner::run::{states, RunError, RunResult, RunResultRequest, RunStatus};
use cortexkit_role_llm_runner::send::{SendReply, SendRequest};
use cortexkit_role_llm_runner::wire::read_reply;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::client::{Child, ClientError, RunnerClient};
use crate::summary::account_wait::SendKind;
use crate::summary::run::{send_and_wait_stepped, Model, SummaryError, RUN_TIMEOUT};

use super::{sample, RUNNER};

const RUNS: [(&str, &str, &str); 3] = [
    ("opencode2", "run_00000000000000000000000000000001", "count"),
    (
        "pi",
        "run_00000000000000000000000000000002",
        "request_bytes",
    ),
    (
        "claude-code",
        "run_00000000000000000000000000000003",
        "long_edge_above",
    ),
];

fn reply<T: DeserializeOwned>(harness: &str, operation: &str) -> T {
    let name = format!("{harness}-run-{operation}.json");
    // The samples record the answer only. Put those bytes inside the reply
    // envelope consumed by SubcRunnerClient::child_call.
    let mut envelope = b"{\"result\":".to_vec();
    envelope.extend(sample(RUNNER, &name));
    envelope.push(b'}');
    read_reply(&envelope).unwrap_or_else(|error| panic!("{name}: {error:?}"))
}

fn assert_media_failure(error: &RunError, harness: &str, limit: &str) {
    assert_eq!(error.provider_code, "media_limit_exceeded", "{harness}");
    assert_eq!(error.class, "permanent", "{harness}");
    assert_eq!(error.detail, Some(json!({"limit": limit})), "{harness}");
}

#[test]
fn run_status_keeps_the_permanent_error_and_its_open_detail() {
    for (harness, _, limit) in RUNS {
        let status: RunStatus = reply(harness, "status");
        assert_eq!(status.state, states::ERROR, "{harness}");
        assert_media_failure(&status.error.expect("status error"), harness, limit);
        assert_eq!(status.usage.expect("status usage").steps, 0, "{harness}");
    }
}

#[tokio::test(start_paused = true)]
async fn run_results_stop_the_child_wait_without_a_transient_retry() {
    for (harness, id, limit) in RUNS {
        let result: RunResult = reply(harness, "result");
        assert_eq!(result.run_id, id, "{harness}");
        assert_eq!(result.state, states::ERROR, "{harness}");
        assert!(result.final_message.is_none(), "{harness}");
        assert_eq!(
            result.usage.as_ref().expect("result usage").steps,
            0,
            "{harness}"
        );
        let error = child_wait_error(result, harness).await;
        assert!(
            matches!(error, SummaryError::RunFailed(_)),
            "{harness}: {error:?}"
        );
        assert_media_failure(
            error.run_policy_error().expect("failed run policy error"),
            harness,
            limit,
        );
        assert_eq!(error.retry_delay(0), None, "{harness}");
    }
}

/// Feeds one ended run into the real child-run wait and returns how the wait
/// ended. A run that ended in an error can only end the wait with an error.
pub(super) async fn child_wait_error(result: RunResult, harness: &str) -> SummaryError {
    let client = TerminalRunner {
        result,
        sent: AtomicBool::new(false),
        read: AtomicBool::new(false),
    };
    let child = Child {
        session: SessionRef::new("thalamus-harness", harness, "summary-child"),
        payer: crate::client::Payer::Unnamed,
        project_root: None,
    };
    let how = Model {
        model: &ModelRef::new("provider", "model"),
        decision_id: "decision",
        output_tokens: 1000,
        system: "system",
        deadline: tokio::time::Instant::now() + RUN_TIMEOUT,
        continuation: false,
        creates_child: true,
        keep_child: false,
        cache_ttl: Ttl::None,
        send: SendKind::Dream,
        plan: None,
        attribution: None,
    };
    let Err(error) =
        send_and_wait_stepped(&client, &child, "send", "prompt", &how, &mut None).await
    else {
        panic!("{harness}: a refused run cannot complete");
    };
    error
}

#[test]
fn run_finished_is_the_contract_event_for_the_same_run() {
    for (harness, id, _) in RUNS {
        let name = format!("{harness}-run-finished.json");
        let body: Value = serde_json::from_slice(&sample(RUNNER, &name)).unwrap();
        // Child waits use the bus wake and then fetch the result. They do not
        // read the session.subscribe event body.
        let event =
            LiveEvent::decode_strict(&body).unwrap_or_else(|error| panic!("{name}: {error}"));
        let LiveEvent::RunFinished(ref ended) = event else {
            panic!("{name}: expected run_finished, got {event:?}");
        };
        assert_eq!(ended.run_id, id, "{name}");
        assert_eq!(ended.reason, "error", "{name}");
        assert_eq!(serde_json::to_value(event).unwrap(), body, "{name}");
    }
}

struct TerminalRunner {
    result: RunResult,
    sent: AtomicBool,
    read: AtomicBool,
}

impl RunnerClient for TerminalRunner {
    async fn read(&self, _: &SessionRef, _: ReadRequest) -> Result<ReadPage, ClientError> {
        unreachable!("waiting for a run does not read transcript entries")
    }

    async fn apply_view(
        &self,
        _: &SessionRef,
        _: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        unreachable!("waiting for a run does not apply compaction views")
    }

    async fn applied_view(&self, _: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        unreachable!("waiting for a run does not read compaction views")
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("the send goes to the child route")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        assert!(
            !self.sent.swap(true, Ordering::Relaxed),
            "the child send was repeated"
        );
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some(self.result.run_id.clone());
        Ok(reply)
    }

    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        assert_eq!(request.run_id, self.result.run_id);
        assert!(
            !self.read.swap(true, Ordering::Relaxed),
            "the terminal result was polled again"
        );
        Ok(self.result.clone())
    }
}
