use cortexkit_role_llm_runner::{
    run::{states, FinalMessage, Finish, RunError, RunResult, RunUsage},
    send::{states as send_states, SendReply},
};
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::client::{ClientError, OUTCOME_UNKNOWN};

pub(super) const MODEL: &str = "personal.task_model";
pub(super) const RUN: &str = "personal.task_run";
pub(super) const RESULT: &str = "personal.task_result";
pub(super) const END: &str = "personal.task_end";
pub const FAILED_CLASS: &str = "own_app_failed";
pub const NEVER_STARTED: &str = "own_app_never_started";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Entry {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub sign_in: String,
}

#[derive(Deserialize)]
pub(super) struct Choice {
    #[serde(flatten)]
    pub entry: Entry,
    pub context: u64,
    pub output: u64,
    pub source: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct NoChoice {
    pub code: String,
    pub retryable: bool,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct Selection {
    pub choice: Option<Choice>,
    pub none: Option<NoChoice>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Started {
    No,
    Maybe,
}

impl<'de> Deserialize<'de> for Started {
    fn deserialize<D: Deserializer<'de>>(value: D) -> Result<Self, D::Error> {
        // Only an explicit "no" proves the owner did not ask a model.
        Ok(match Value::deserialize(value)?.as_str() {
            Some("no") => Self::No,
            _ => Self::Maybe,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Usage {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum TaskState {
    Running,
    Done {
        text: String,
        cut: bool,
        usage: Option<Usage>,
    },
    Failed {
        started: Started,
        code: String,
        message: String,
        retry_after_ms: Option<u64>,
    },
}

#[derive(Deserialize)]
pub(super) struct TaskReply {
    pub task_id: String,
    #[serde(flatten)]
    pub state: TaskState,
}

#[derive(Deserialize)]
pub(super) struct Ended {
    pub ended: bool,
}

pub(super) fn answer<T: DeserializeOwned>(method: &str, mut body: Value) -> Result<T, ClientError> {
    if let Some(result) = body.get_mut("result") {
        return serde_json::from_value(result.take()).map_err(|error| bad_answer(method, error));
    }
    if let (Some(code), Some(message)) = (body["code"].as_str(), body["message"].as_str()) {
        let mut error = ClientError::refused(code, message);
        error.detail = body.get("detail").cloned();
        return Err(error);
    }
    Err(bad_answer(method, "missing result"))
}

pub(super) fn bad_answer(method: &str, reason: impl std::fmt::Display) -> ClientError {
    ClientError::unanswered(format!("{method}: invalid answer: {reason}"))
}

pub(super) fn task_refusal(mut error: ClientError) -> ClientError {
    match error.code.as_deref() {
        Some("unknown_task" | OUTCOME_UNKNOWN) => {
            error.code = Some(OUTCOME_UNKNOWN.into());
            error.outcome_unknown = true;
        }
        Some("module_reloading" | "target_unavailable" | "unavailable" | "unknown_module")
            if !error.outcome_unknown =>
        {
            error.code = Some("routing_unavailable".into());
        }
        _ => {}
    }
    error
}

pub(super) fn failure_code(code: &str) -> &str {
    match code {
        "overloaded"
        | "offline"
        | "app_closed"
        | "routing_unavailable"
        | "inventory_incomplete"
        | "model_unavailable_now"
        | "limit"
        | "sign_in"
        | "too_long"
        | "refused"
        | "content_refused"
        | "timed_out"
        | "interrupted"
        | "ended"
        | "unknown_task"
        | "cost_unknown"
        | "not_runnable"
        | "tried_out"
        | "not_found"
        | "chat_deleted"
        | "conversation_busy"
        | "task_id_reuse" => code,
        _ => "failed",
    }
}

impl TaskReply {
    pub(super) fn receipt(&self) -> SendReply {
        let state = match self.state {
            TaskState::Running => send_states::ACTIVE,
            _ => send_states::FINISHED,
        };
        SendReply::new(state).with_run_id(&self.task_id)
    }

    pub(super) fn result(self) -> Result<RunResult, ClientError> {
        let id = self.task_id;
        match self.state {
            TaskState::Running => Ok(RunResult::new(id, states::ACTIVE)),
            TaskState::Done { text, cut, usage } => {
                let mut result = RunResult::new(&id, states::COMPLETED);
                result.finish = Some(if cut { Finish::Length } else { Finish::Stop });
                result.final_message = Some(FinalMessage {
                    ordinal: 0,
                    mid: id,
                    text,
                });
                result.usage = usage.map(|usage| {
                    let mut counts = RunUsage::default();
                    counts.steps = 1;
                    counts.input_tokens = usage.input;
                    counts.output_tokens = usage.output;
                    counts.cached_input_tokens = usage.cache_read;
                    counts.cache_write_tokens = usage.cache_write;
                    counts
                });
                Ok(result)
            }
            TaskState::Failed {
                started,
                code,
                message,
                retry_after_ms,
            } => {
                let code = failure_code(&code);
                if code == "unknown_task" || (code == "interrupted" && started != Started::No) {
                    return Err(task_refusal(ClientError::refused(OUTCOME_UNKNOWN, message)));
                }
                if code == "ended" {
                    let mut result = RunResult::new(id, states::CANCELLED);
                    result.reason = Some("own_app_ended".into());
                    return Ok(result);
                }
                let class = if started == Started::No {
                    NEVER_STARTED
                } else {
                    FAILED_CLASS
                };
                let mut error = RunError::new(class, message, code);
                if code != "chat_deleted" {
                    error.retry_after_secs = retry_after_ms.map(|ms| ms as f64 / 1_000.0);
                }
                let mut result = RunResult::new(id, states::ERROR);
                result.error = Some(error);
                Ok(result)
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Message {
    pub role: &'static str,
    pub text: String,
}

pub(super) fn wait_detail(harness: &str, retryable: bool, retry_after_ms: Option<u64>) -> Value {
    json!({"harness": harness, "retryable": retryable, "retry_after_ms": retry_after_ms})
}
