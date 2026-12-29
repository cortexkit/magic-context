//! Real Broca reader bodies and typed variants for each wait owner.

use super::*;
use crate::client::{ChildCancel, ChildRetract, ClientError};
use cortexkit_role_compaction::read::{ReadPage, ReadRequest};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::RunStatus;
use cortexkit_role_llm_runner::send::SendReply;
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{SelectAnswer, SelectRequest};
use std::collections::VecDeque;
use std::sync::Mutex;

pub fn sample<T: serde::de::DeserializeOwned>(set: &str, name: &str) -> T {
    let path = format!("{}/testdata/{set}/{name}", env!("MC_MODULE_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path)
}

pub struct Runner {
    pub base: account_wait_send_tests::Client,
    pub results: Mutex<VecDeque<RunResult>>,
    pub result_after_status: Mutex<Option<RunResult>>,
    pub status: Option<RunStatus>,
    pub result_refusal: Option<ClientError>,
    pub status_refusal: Option<ClientError>,
    pub cancels: bool,
    /// `run.cancel` answers that the run has already ended.
    pub cancel_finds_no_run: bool,
    pub cancelled: Mutex<usize>,
    pub cancel_calls: Mutex<Vec<(String, tokio::time::Instant)>>,
    pub sends: Mutex<usize>,
    pub reads: Mutex<usize>,
    pub failed_reads: usize,
    pub reports: Mutex<Vec<Outcome>>,
    pub report_bytes: Mutex<Vec<String>>,
    pub selects: Mutex<usize>,
    pub selection_limit: usize,
    pub queued: bool,
    pub send_answers: Mutex<VecDeque<Result<SendReply, ClientError>>>,
    pub sent_ids: Mutex<Vec<String>>,
    pub sent_bodies: Mutex<Vec<Vec<u8>>>,
    pub send_status_answer: Option<Result<SendReply, ClientError>>,
    /// Answered before `send_status_answer`.
    pub status_answers: Mutex<VecDeque<SendReply>>,
    pub queried_sends: Mutex<Vec<String>>,
    pub cache_policy: bool,
    /// Declares `on_spend_limit`.
    pub refuses_at_limit: bool,
    pub polled_ids: Mutex<Vec<String>>,
    pub status_ids: Mutex<Vec<Option<String>>>,
    pub withdrawn: Mutex<Vec<String>>,
    pub already_started: bool,
    pub withdrawal_refused: bool,
    pub result_delay: Duration,
    pub select_delay: Duration,
    pub report_delay: Duration,
}

impl Runner {
    pub fn ended(result: RunResult) -> Self {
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

    pub fn waiting(status: RunStatus) -> Self {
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
    async fn decision_accounts_only(&self, session: &SessionRef) -> Option<bool> {
        self.base.decision_accounts_only(session).await
    }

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

impl Router for Runner {
    async fn cost_nothing_extra(&self) -> Option<bool> {
        self.base.cost_nothing_extra().await
    }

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

pub fn child() -> Child {
    Child {
        session: SessionRef::new("runner", "pi", "summary"),
        payer: crate::client::Payer::Unnamed,
        project_root: None,
    }
}

pub async fn send_error(client: &Runner, send: SendKind) -> SummaryError {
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

pub fn wait(error: SummaryError) -> AccountWait {
    match error {
        SummaryError::AccountWait(wait) => wait,
        error => panic!("the wait counted as a failure: {error:?}"),
    }
}
