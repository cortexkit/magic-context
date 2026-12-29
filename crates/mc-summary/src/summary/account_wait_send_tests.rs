//! Runner refusals at send or run admission, and the summarizer's re-select.

use super::*;
use crate::client::ClientError;
use crate::routing::RouteError;
use cortexkit_role_compaction::part::{Part, PartBody};
use cortexkit_role_compaction::read::{Entry, Head, ReadPage, ReadRequest, Role, Select};
use cortexkit_role_compaction::view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest};
use cortexkit_role_llm_runner::run::RunStatus;
use cortexkit_role_llm_runner::send::SendReply;
use cortexkit_role_routing::report::ReportRequest;
use cortexkit_role_routing::select::{
    RouteRef, RunnerAuth, RunnerRef, SelectAnswer, SelectRequest,
};
use std::sync::Mutex;

fn sample(name: &str) -> Value {
    let path = format!(
        "{}/testdata/account-wait-1201/{name}",
        env!("MC_MODULE_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).expect(&path)).expect(&path)
}

/// A sample `session.send` refusal as the transport hands it over: the
/// error body's code, message and detail.
pub fn refused_send(name: &str) -> ClientError {
    let body = sample(name);
    let mut error = ClientError::refused(
        body["code"].as_str().unwrap(),
        body["message"].as_str().unwrap(),
    );
    error.detail = body.get("detail").cloned();
    error
}

/// The run a queued send would have started, ended by the refusal at its
/// own admission: a sample `run.status` answer.
pub fn refused_run(name: &str) -> RunResult {
    let status: RunStatus =
        serde_json::from_value(sample(name)["result"].clone()).expect("a run.status answer");
    let mut result = RunResult::new("run", status.state);
    result.error = status.error;
    result
}

/// How the stand-in runner answers a summarizer send.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Refuses the send itself: an account wait of 120 s (sample 1 of
    /// `testdata/account-wait-1201/`).
    RefuseSend,
    LongAccountLimit,
    Completed,
    EmptySummary,
    InvalidSummary,
    /// Starts a run that ends with an account wait of 120 s (sample 5, the limit).
    RunEndsRefused,
    RunEndsSelectionRefused,
    /// Refuses the send for good: `account_selection_final` (sample 4).
    RefuseSendFinal,
    /// Starts a run that ends refused for good (sample 5, final).
    RunEndsFinal,
    /// Starts a run the runner keeps paused for an account limit, with the
    /// limit's run error from sample 5 beside the pause.
    PausedForAccount,
    /// Starts a run the runner keeps paused for a spending limit that starts
    /// anew at the given time.
    PausedForSpendLimit(i64),
    RefuseSpend(i64),
    RefuseKeySpend {
        reset: i64,
        room: u64,
    },
    /// Refuses the send because routing has no free model slot until the
    /// given time: `concurrency_full`, with routing's reset as `resets_at_ms`.
    RefuseSendCapacity(i64),
    /// Starts a run that its own admission ends with `concurrency_full` and
    /// the given reset, the way an llm-runner 0.8.51 runner ends it.
    RunEndsCapacity(i64),
}

impl Answer {
    fn send_refusal(self) -> Option<ClientError> {
        match self {
            Self::RefuseSend => Some(refused_send(
                "1_account_limit_exhausted_retry_and_reset.new.plan.json",
            )),
            Self::LongAccountLimit => {
                let mut error = Self::RefuseSend.send_refusal().unwrap();
                error.detail = Some(serde_json::json!({ "retry_after_s": 3 * 3600 }));
                Some(error)
            }
            Self::RefuseSendFinal => Some(refused_send(
                "4_account_selection_final_no_hint.new.plan.json",
            )),
            Self::RefuseSpend(reset) => Some(crate::summary::spend_limit_fixture::refused(reset)),
            Self::RefuseKeySpend { reset, room } => {
                let mut error = crate::summary::spend_limit_fixture::refused(reset);
                let detail = error.detail.as_mut().unwrap();
                detail["limit"]["scope"] = "sign_in".into();
                detail["limit"]["id"] = "test-key".into();
                detail["limit"]["limit_nanos"] = 100.into();
                detail["limit"]["spent_nanos"] = (100 - room).into();
                detail["keys_exhausted"] = true.into();
                Some(error)
            }
            Self::RefuseSendCapacity(reset) => {
                let mut error = ClientError::refused(
                    cortexkit_role_llm_runner::errors::CONCURRENCY_FULL,
                    "every account on the route is at its concurrency cap",
                );
                error.detail = Some(serde_json::json!({ "resets_at_ms": reset }));
                Some(error)
            }
            Self::RunEndsRefused
            | Self::RunEndsSelectionRefused
            | Self::RunEndsFinal
            | Self::Completed
            | Self::EmptySummary
            | Self::InvalidSummary
            | Self::PausedForAccount
            | Self::PausedForSpendLimit(_)
            | Self::RunEndsCapacity(_) => None,
        }
    }

    fn run_end(self) -> RunResult {
        if let Self::PausedForSpendLimit(reset) = self {
            return crate::summary::spend_limit_fixture::paused(reset, None);
        }
        if self == Self::PausedForAccount {
            let mut paused = RunResult::new("run", states::PAUSED);
            paused.reason = Some("account_limit".into());
            paused.error = Self::RunEndsRefused.run_end().error;
            return paused;
        }
        if let Self::RunEndsCapacity(reset) = self {
            let error = cortexkit_role_llm_runner::run::RunError::new(
                "transient",
                "every account on the route is at its concurrency cap",
                cortexkit_role_llm_runner::errors::CONCURRENCY_FULL,
            )
            .with_resets_at_ms(reset as u64);
            let mut ended = RunResult::new("run", states::ERROR);
            ended.awaits = Some(cortexkit_role_llm_runner::errors::ending_awaits(
                &error,
                crate::summary::account_wait::now_ms() as u64,
            ));
            ended.error = Some(error);
            return ended;
        }
        refused_run(match self {
            Self::RunEndsFinal => "5_queued_account_selection_final.new.run_status.json",
            Self::RunEndsSelectionRefused => {
                "5_queued_account_selection_refused.new.run_status.json"
            }
            _ => "5_queued_account_limit_exhausted.new.run_status.json",
        })
    }
}

pub struct Client {
    answer: Answer,
    entries: Option<Vec<Entry>>,
    route_refusal: Option<RouteError>,
    route_refusal_after: usize,
    pub sends: Mutex<usize>,
    selects: Mutex<usize>,
    reports: Mutex<Vec<Outcome>>,
    pub scripted_answers: Vec<Answer>,
    scripted_models: Vec<(&'static str, Option<&'static str>)>,
    pub selected_answer: Option<SelectAnswer>,
    pub requests: Mutex<Vec<SelectRequest>>,
    pub sent: Mutex<Vec<(String, SendRequest)>>,
    pub covered_router: bool,
    pub covered_runner: bool,
    pub echo_cost: bool,
    pub spend_status: Mutex<Option<mc_ports::spend::limit_status::Status>>,
    pub spend_status_calls: Mutex<usize>,
    pub spend_discovery_fails: bool,
    cancelled: Mutex<Vec<String>>,
}

impl Client {
    pub fn new(answer: Answer) -> Self {
        Self {
            answer,
            entries: None,
            route_refusal: None,
            route_refusal_after: 0,
            sends: Mutex::new(0),
            selects: Mutex::new(0),
            reports: Mutex::new(Vec::new()),
            scripted_answers: Vec::new(),
            scripted_models: Vec::new(),
            selected_answer: None,
            requests: Mutex::default(),
            sent: Mutex::default(),
            covered_router: false,
            covered_runner: false,
            echo_cost: true,
            spend_status: Mutex::default(),
            spend_status_calls: Mutex::default(),
            spend_discovery_fails: false,
            cancelled: Mutex::default(),
        }
    }

    pub fn with_route_refusal_after(mut self, selects: usize, error: RouteError) -> Self {
        self.route_refusal = Some(error);
        self.route_refusal_after = selects;
        self
    }

    pub fn with_entries(mut self, entries: Vec<Entry>) -> Self {
        self.entries = Some(entries);
        self
    }

    fn answer_at(&self, index: usize) -> Answer {
        self.scripted_answers
            .get(index)
            .copied()
            .unwrap_or(self.answer)
    }
}

impl RunnerClient for Client {
    async fn decision_accounts_only(&self, _: &SessionRef) -> Option<bool> {
        Some(self.covered_runner)
    }

    async fn child_on_spend_limit(&self, _: &Child) -> bool {
        self.covered_runner
    }

    async fn read(&self, _: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        if let Some(entries) = &self.entries {
            let Select::After { after_ordinal, .. } = request.select else {
                panic!("expected a transcript range read");
            };
            let entries = entries
                .iter()
                .filter(|entry| entry.ordinal > after_ordinal.unwrap_or(0))
                .cloned()
                .collect();
            return Ok(ReadPage::new(entries, Head::new()));
        }
        let entries = (1..=4)
            .map(|ordinal| {
                let mut part = Part::new(
                    "p",
                    PartBody::Text {
                        text: format!("message {ordinal} about the build").into(),
                    },
                );
                part.tag = Some(ordinal);
                Entry::new(
                    ordinal,
                    format!("m{ordinal}"),
                    if ordinal % 2 == 1 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    ordinal,
                    vec![part],
                )
            })
            .collect();
        Ok(ReadPage::new(entries, Head::new()))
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
        let answer = self.answer_at(*sends);
        *sends += 1;
        self.sent
            .lock()
            .unwrap()
            .push((child.session.session.clone(), request));
        if let Some(refusal) = answer.send_refusal() {
            return Err(refusal);
        }
        let mut reply = SendReply::new(states::ACTIVE);
        reply.run_id = Some("run".into());
        Ok(reply)
    }
    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        let sent = self.sent.lock().unwrap();
        let answer = self.answer_at(sent.len().saturating_sub(1));
        if matches!(
            answer,
            Answer::Completed | Answer::EmptySummary | Answer::InvalidSummary
        ) {
            let prompt = sent.last().unwrap().1.prompt.as_deref().unwrap();
            let mut result = RunResult::new("run", states::COMPLETED);
            result.final_message = Some(cortexkit_role_llm_runner::run::FinalMessage {
                mid: "reply".into(),
                ordinal: 1,
                text: match answer {
                    Answer::Completed => mc_mock_runner::child::turn_one_reply(
                        &mc_mock_runner::child::summarize(prompt),
                    ),
                    Answer::EmptySummary => mc_mock_runner::child::turn_one_reply(
                        "<output><compartments></compartments></output>",
                    ),
                    _ => "not a summary".into(),
                },
            });
            return Ok(result);
        }
        Ok(answer.run_end())
    }

    async fn cancel_child_run(&self, child: &Child, _: &str) -> Result<bool, ClientError> {
        self.cancelled
            .lock()
            .unwrap()
            .push(child.session.session.clone());
        Ok(true)
    }
}

impl Router for Client {
    async fn spend_limit_status(&self) -> mc_ports::spend::limit_status::Status {
        *self.spend_status_calls.lock().unwrap() += 1;
        self.spend_status
            .lock()
            .unwrap()
            .take()
            .unwrap_or(mc_ports::spend::limit_status::Status::Unavailable)
    }

    async fn cost_nothing_extra(&self) -> Option<bool> {
        (!self.spend_discovery_fails).then_some(self.covered_router)
    }

    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        self.requests.lock().unwrap().push(request.clone());
        let mut selects = self.selects.lock().unwrap();
        *selects += 1;
        if *selects > self.route_refusal_after {
            if let Some(error) = &self.route_refusal {
                return Err(error.clone());
            }
        }
        let scripted = self.scripted_models.get(*selects - 1);
        let route = RouteRef::new(
            "test",
            scripted.map_or_else(
                || format!("model-{selects}"),
                |(model, _)| (*model).to_owned(),
            ),
        );
        let mut runner = RunnerRef::new(
            request.runners.unwrap_or_default()[0].clone(),
            route.clone(),
        );
        if let Some((_, Some(credential))) = scripted {
            runner = runner.with_auth(RunnerAuth {
                pool: None,
                credential_id: Some((*credential).to_owned()),
            });
        }
        if let Some(answer) = &self.selected_answer {
            return Ok(answer.clone());
        }
        let mut answer = SelectAnswer::new(
            format!("decision-{selects}"),
            route,
            runner,
            400_000,
            32_000,
            u64::MAX,
            "test",
        );
        if self.echo_cost && request.cost.is_some() {
            answer = answer.with_cost(crate::routing::NOTHING_EXTRA);
        }
        Ok(answer)
    }

    async fn report(&self, request: ReportRequest) {
        self.reports.lock().unwrap().push(request.outcome);
    }
}

pub fn job() -> Request {
    Request {
        newest_at_send: 0,
        payer_replacement: false,
        ask_spend_limit_now: false,
        read_wait: Default::default(),
        trigger: None,
        limits: crate::reads::Limits::default(),
        session: SessionRef::new("runner", "pi", "head"),
        child_harness: None,
        from: 1,
        until: 5,
        summaries: Default::default(),
        project_root: Some("/project".into()),
        project: None,
        language: None,
        memory_enabled: false,
        auto_promote: false,
        observes_person: true,
        emergency: false,
        force_keep_last_compartment: false,
        memory_context: None,
        keep_subagents: false,
        agent_id: None,
        follow: None,
        floor_lift: None,
        payer: crate::client::Payer::Unnamed,
    }
}

#[cfg(test)]
#[path = "account_wait_send_case_tests.rs"]
mod cases;
