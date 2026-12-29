//! Reader coverage for sends whose words never ran, and queued sends that
//! remain deliverable while a different turn ends.

use super::*;
use crate::client::ClientError;
use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::{FinalMessage, RunError, RunStatus, RunStatusRequest};
use cortexkit_role_llm_runner::send::{SendReply, REASON_WITHDRAWN};
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub struct Client {
    base: account_wait_send_tests::Client,
    replies: Mutex<VecDeque<SendReply>>,
    pub lose_ack_at: Option<usize>,
    pub refuse_first: Option<ClientError>,
    pub first_result_refusal: Option<ClientError>,
    refuse_second: Option<ClientError>,
    pub confirms_cancel: bool,
    pub reports_usage: bool,
    results: Mutex<VecDeque<RunResult>>,
    pub sends: Mutex<Vec<(Child, SendRequest)>>,
    pub reads: Mutex<Vec<String>>,
    pub read_started: tokio::sync::Notify,
    pub hold_result: bool,
    pub terminal_error_at: Option<usize>,
    pub terminal_error_after_status: bool,
    status_read: AtomicBool,
    pub result_release: tokio::sync::Notify,
    pub hold_workspace: bool,
    pub workspace_started: tokio::sync::Notify,
    pub workspace_release: tokio::sync::Notify,
    pub cancels: Mutex<Vec<String>>,
    reports: Mutex<Vec<Outcome>>,
    pub report_bodies: Mutex<Vec<Value>>,
    pub recorded_send_status: Option<SendReply>,
    pub child_send_status_answer: Option<SendReply>,
    pub status_ids: Mutex<Vec<String>>,
    pub selections: Mutex<Vec<SelectRequest>>,
    pub retracted: Mutex<Vec<String>>,
}

impl Client {
    pub fn with_entries(mut self, entries: Vec<cortexkit_role_compaction::read::Entry>) -> Self {
        self.base = self.base.with_entries(entries);
        self
    }

    pub fn new(replies: Vec<SendReply>, results: Vec<RunResult>) -> Self {
        assert!(!replies.is_empty());
        Self {
            base: account_wait_send_tests::Client::new(account_wait_send_tests::Answer::RefuseSend),
            replies: Mutex::new(replies.into()),
            lose_ack_at: None,
            refuse_first: None,
            first_result_refusal: None,
            refuse_second: None,
            confirms_cancel: false,
            reports_usage: false,
            results: Mutex::new(results.into()),
            sends: Mutex::new(Vec::new()),
            reads: Mutex::new(Vec::new()),
            read_started: tokio::sync::Notify::new(),
            hold_result: false,
            terminal_error_at: None,
            terminal_error_after_status: false,
            status_read: AtomicBool::new(false),
            result_release: tokio::sync::Notify::new(),
            hold_workspace: false,
            workspace_started: tokio::sync::Notify::new(),
            workspace_release: tokio::sync::Notify::new(),
            cancels: Mutex::new(Vec::new()),
            reports: Mutex::new(Vec::new()),
            report_bodies: Mutex::new(Vec::new()),
            recorded_send_status: None,
            child_send_status_answer: None,
            status_ids: Mutex::new(Vec::new()),
            selections: Mutex::new(Vec::new()),
            retracted: Mutex::new(Vec::new()),
        }
    }
}

impl RunnerClient for Client {
    async fn decision_accounts_only(&self, runner: &SessionRef) -> Option<bool> {
        self.base.decision_accounts_only(runner).await
    }

    async fn child_on_spend_limit(&self, child: &Child) -> bool {
        self.base.child_on_spend_limit(child).await
    }

    async fn send_status(
        &self,
        _: &SessionRef,
        request: cortexkit_role_llm_runner::send_status::SendStatusRequest,
    ) -> Result<SendReply, ClientError> {
        self.status_ids.lock().unwrap().push(request.send_id);
        self.recorded_send_status
            .clone()
            .ok_or_else(|| ClientError::new("no send status"))
    }

    async fn retract_child_send(
        &self,
        _: &Child,
        submission: &str,
    ) -> Result<crate::client::ChildRetract, ClientError> {
        if self.recorded_send_status.is_some() {
            self.retracted.lock().unwrap().push(submission.into());
            Ok(crate::client::ChildRetract::Retracted)
        } else {
            Ok(crate::client::ChildRetract::NotPending)
        }
    }
    async fn child_send_status(
        &self,
        _: &Child,
        request: SendStatusRequest,
    ) -> Option<Result<SendReply, ClientError>> {
        self.status_ids.lock().unwrap().push(request.send_id);
        self.child_send_status_answer.clone().map(Ok)
    }
    async fn entorhinal_call(
        &self,
        _: &SessionRef,
        _: Vec<u8>,
    ) -> Option<Result<Vec<u8>, crate::client::EntorhinalRefusal>> {
        if self.hold_workspace {
            self.workspace_started.notify_one();
            self.workspace_release.notified().await;
            return Some(Ok(br#"{"result":{"projects":[],"workspaces":[]}}"#.to_vec()));
        }
        None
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
    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        let send_number = {
            let mut sends = self.sends.lock().unwrap();
            sends.push((child.clone(), request));
            sends.len()
        };
        if self.lose_ack_at == Some(send_number) {
            return Err(ClientError::unanswered(
                "timeout receiving session.send reply",
            ));
        }
        if let Some(error) = match send_number {
            1 => &self.refuse_first,
            2 => &self.refuse_second,
            _ => &None,
        } {
            return Err(error.clone());
        }
        let mut replies = self.replies.lock().unwrap();
        Ok(if replies.len() == 1 {
            replies[0].clone()
        } else {
            replies.pop_front().unwrap()
        })
    }
    async fn cancel_child_run(&self, _: &Child, id: &str) -> Result<bool, ClientError> {
        self.cancels.lock().unwrap().push(id.into());
        Ok(self.confirms_cancel)
    }

    async fn child_status(&self, _: &Child, _: RunStatusRequest) -> Result<RunStatus, ClientError> {
        if self.terminal_error_at == Some(self.sends.lock().unwrap().len()) {
            self.status_read.store(true, Ordering::SeqCst);
            Ok(RunStatus::new(states::ERROR))
        } else {
            Err(ClientError::new("run.status unavailable"))
        }
    }
    async fn report_child_usage(&self, request: ReportRequest) {
        self.report(request).await;
    }
    async fn child_result(
        &self,
        _: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.reads.lock().unwrap().push(request.run_id.clone());
        self.read_started.notify_one();
        if self.sends.lock().unwrap().len() == 1 {
            if let Some(error) = &self.first_result_refusal {
                return Err(error.clone());
            }
        }
        if self.terminal_error_at == Some(self.sends.lock().unwrap().len()) {
            if self.terminal_error_after_status && !self.status_read.load(Ordering::SeqCst) {
                return Ok(RunResult::new(request.run_id, states::ACTIVE));
            }
            return Ok(
                RunResult::new(request.run_id, states::ERROR).with_error(RunError::new(
                    "permanent",
                    "the child failed on its own",
                    "provider_error",
                )),
            );
        }
        if self.hold_result {
            self.result_release.notified().await;
        }
        let result = {
            let mut results = self.results.lock().unwrap();
            if self.confirms_cancel && results.len() == 1 {
                results.front().cloned()
            } else {
                results.pop_front()
            }
        };
        if let Some(mut result) = result {
            result.run_id = request.run_id;
            return Ok(result);
        }
        let sends = self.sends.lock().unwrap();
        let prompt = sends.last().unwrap().1.prompt.as_deref().unwrap();
        let mut result = RunResult::new(request.run_id, states::COMPLETED);
        if self.reports_usage {
            let mut usage = cortexkit_role_llm_runner::run::RunUsage::new();
            usage.input_tokens = Some(100);
            usage.cached_input_tokens = Some(20);
            usage.output_tokens = Some(10);
            result.usage = Some(usage);
        }
        result.final_message = Some(FinalMessage {
            ordinal: 1,
            mid: "answer".into(),
            text: mc_mock_runner::child::turn_one_reply(&mc_mock_runner::child::summarize(prompt)),
        });
        Ok(result)
    }
}

impl Router for Client {
    async fn cost_nothing_extra(&self) -> Option<bool> {
        self.base.cost_nothing_extra().await
    }

    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, routing::RouteError> {
        self.selections.lock().unwrap().push(request.clone());
        self.base.select(request).await
    }
    async fn report(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push(request.outcome.clone());
        self.report_bodies
            .lock()
            .unwrap()
            .push(serde_json::to_value(request).unwrap());
    }
}

fn vectors() -> Value {
    serde_json::from_str(include_str!(
        "../../../mc-module/testdata/llm-runner-0.8.54/send.json"
    ))
    .unwrap()
}

pub fn not_delivered() -> Vec<SendReply> {
    let mut replies: Vec<SendReply> = vectors()["replies"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|case| case["reply"]["state"] == send_states::NOT_DELIVERED)
        .map(|case| serde_json::from_value(case["reply"].clone()).unwrap())
        .collect();
    assert_eq!(replies.len(), 3);
    replies.push(
        SendReply::new(send_states::NOT_DELIVERED)
            .with_reason(REASON_WITHDRAWN)
            .with_run_id("withdrawn-run"),
    );
    replies
}

pub fn handover(cause: &str) -> RunResult {
    RunResult::new("run", states::ERROR).with_error(
        RunError::new(
            cortexkit_role_llm_runner::errors::run_error_classes::HANDOVER_FAILED,
            "prompt hand-over failed",
            cortexkit_role_llm_runner::errors::provider_codes::PROVIDER_ERROR,
        )
        .with_cause(cause),
    )
}

pub fn active() -> SendReply {
    SendReply::new(states::ACTIVE).with_run_id("run")
}

#[tokio::test(start_paused = true)]
async fn a_cost_restriction_after_non_delivery_is_new_for_each_summary() {
    use cortexkit_role_llm_runner::errors::SPEND_LIMIT_REACHED;
    use cortexkit_role_llm_runner::send::REASON_SPEND_LIMIT_REACHED;
    let receipt = SendReply::new(send_states::NOT_DELIVERED)
        .with_reason(REASON_SPEND_LIMIT_REACHED)
        .with_run_id("refused-run");
    let mut error = RunError::new("permanent", "the limit is reached", SPEND_LIMIT_REACHED);
    error.detail = crate::summary::spend_limit_fixture::refused(now_ms() + 60_000).detail;
    let ended = RunResult::new("refused-run", states::ERROR).with_error(error);
    let mut client = Client::new(vec![receipt, active()], vec![ended]);
    client.base.covered_router = true;
    client.base.covered_runner = true;
    let job = account_wait_send_tests::job();
    assert!(run(&client, None, &job).await.unwrap().is_some());
    assert!(run(&client, None, &job).await.unwrap().is_some());
    let requests = client.selections.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].cost.is_none());
    assert_eq!(
        requests[1].cost.as_ref().map(|cost| cost.as_str()),
        Some("nothing_extra")
    );
    assert!(requests[2].cost.is_none());
    assert!(client.cancels.lock().unwrap().is_empty());
}

pub fn restart_reply() -> SendReply {
    SendReply::new("paused")
        .with_run_id("run")
        .with_pause_reason("restart")
}

pub fn restart_result() -> RunResult {
    let mut result = RunResult::new("run", states::PAUSED);
    result.reason = Some("restart".into());
    result
}

pub fn completed(text: impl Into<String>) -> RunResult {
    let mut result = RunResult::new("run", states::COMPLETED);
    result.final_message = Some(FinalMessage {
        ordinal: 1,
        mid: "answer".into(),
        text: text.into(),
    });
    result
}

pub fn child() -> Child {
    Child {
        session: SessionRef::new("runner", "pi", "summary-child"),
        payer: crate::client::Payer::Unnamed,
        project_root: None,
    }
}

pub fn direct_model(model: &ModelRef, send: SendKind) -> Model<'_> {
    Model {
        model,
        decision_id: "decision",
        output_tokens: 1_000,
        system: "system",
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
        continuation: send != SendKind::TurnOne,
        creates_child: send != SendKind::TurnTwo,
        attribution: None,
        keep_child: false,
        cache_ttl: cortexkit_role_llm_runner::cache::Ttl::Short,
        send,
        plan: None,
    }
}

#[cfg(test)]
#[path = "never_ran_case_tests.rs"]
mod cases;
