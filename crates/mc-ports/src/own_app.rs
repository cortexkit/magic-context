//! Background text tasks run by the owner of a person's app. The ordinary
//! client still serves the transcript and unrelated management calls.

use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::BuildHasher,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use cortexkit_role_compaction::{
    read::{ReadPage, ReadRequest, SessionRef},
    view::{AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest},
};
use cortexkit_role_llm_runner::{
    retract::{RetractReply, RetractRequest},
    run::{RunResult, RunResultRequest, RunStatus, RunStatusRequest},
    send::{SendReply, SendRequest},
    send_status::{SendStatusReply, SendStatusRequest},
};
use cortexkit_role_routing::{
    report::ReportRequest,
    select::{RouteRef, RunnerRef, SelectAnswer, SelectRequest},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{
    child_scopes::WorkerScope,
    client::{
        Child, ChildCancel, ClientError, CoreRefusal, DispatchCheck, DoorRefusal,
        EntorhinalRefusal, RunnerClient, INPUT_NOT_ADMITTED,
    },
    role_leases::RoleLeases,
    routing::{RouteError, Router},
};

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
#[cfg(test)]
mod tests;
mod wire;
use wire::{Entry, Message, TaskReply, TaskState};
pub use wire::{FAILED_CLASS, NEVER_STARTED};

const APP: &str = "app:";
const OWNER: &str = "thalamus-harness";
const QUESTION_TIMEOUT_MS: u64 = 20 * 60 * 1_000;
const RESULT_WAIT_MS: u64 = 25_000;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const END_TIMEOUT: Duration = Duration::from_secs(5);
const MESSAGE_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Target {
    Chat(SessionRef),
}

impl Target {
    fn harness(&self) -> &str {
        match self {
            Self::Chat(chat) => &chat.harness,
        }
    }

    fn name_in(&self, params: &mut Value) {
        match self {
            Self::Chat(chat) => params["chat"] = json!(chat.session),
        }
    }
}

/// One work item and its continuations. The same sign-in can serve different
/// tasks, so a send must not guess its task name from the latest selection.
pub struct OwnApp<C> {
    client: Arc<C>,
    target: Target,
    task: String,
    conversations: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Conversation>>>>,
    chat_deleted: std::sync::atomic::AtomicBool,
}

impl<C> OwnApp<C> {
    pub fn new(client: Arc<C>, target: Target, task: impl Into<String>) -> Self {
        Self {
            client,
            target,
            task: task.into(),
            conversations: Mutex::default(),
            chat_deleted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn chat_deleted(&self) -> bool {
        self.chat_deleted.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn note_refusal(&self, code: Option<&str>) {
        if code == Some("chat_deleted") {
            self.chat_deleted
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn note_ending(&self, reply: &TaskReply) {
        if let TaskState::Failed { code, .. } = &reply.state {
            self.note_refusal(Some(code));
        }
    }

    fn conversation(&self, id: &str) -> Arc<tokio::sync::Mutex<Conversation>> {
        self.conversations
            .lock()
            .expect("own app conversations")
            .entry(id.to_owned())
            .or_default()
            .clone()
    }
}

#[derive(Default)]
struct Conversation {
    rounds: Vec<Round>,
    owner_used: bool,
    read_ending: bool,
    ended: bool,
}

struct Round {
    id: String,
    entry: Entry,
    system: String,
    messages: Vec<Message>,
    output: u64,
    outcome: RoundOutcome,
}

enum RoundOutcome {
    Running,
    Done(String),
    NeverStarted,
    Failed,
}

impl Conversation {
    fn remember(&mut self, reply: &TaskReply) {
        if let Some(round) = self
            .rounds
            .iter_mut()
            .find(|round| round.id == reply.task_id)
        {
            round.outcome = match &reply.state {
                TaskState::Running => RoundOutcome::Running,
                TaskState::Done { text, .. } => RoundOutcome::Done(text.clone()),
                TaskState::Failed {
                    started: wire::Started::No,
                    ..
                } => RoundOutcome::NeverStarted,
                TaskState::Failed { .. } => RoundOutcome::Failed,
            };
        }
    }
}

fn id(kind: &str, child: &Child, send_id: Option<&str>) -> String {
    // Hash an unambiguous tuple: a child's name and send ID can contain any
    // delimiters, and a process has to find the same result after a restart.
    let bytes =
        serde_json::to_vec(&(&child.session.session, send_id)).expect("serializing task identity");
    format!("{kind}-{:x}", Sha256::digest(bytes))
}

fn decision_id(sign_in: &str) -> String {
    static SEED: OnceLock<RandomState> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = SEED
        .get_or_init(RandomState::new)
        .hash_one(NEXT.fetch_add(1, Ordering::Relaxed));
    format!("{APP}{nonce:016x}:{sign_in}")
}

fn sign_in(decision: &str) -> Option<&str> {
    let (nonce, sign_in) = decision.strip_prefix(APP)?.split_once(':')?;
    (nonce.len() == 16 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) && !sign_in.is_empty())
        .then_some(sign_in)
}

/// A managed exclusion is model-wide; an app exclusion is one exact sign-in.
pub fn exclusion_key(answer: &SelectAnswer) -> String {
    let Some(sign_in) = sign_in(&answer.decision_id) else {
        return answer.route.route_key();
    };
    let entry = Entry {
        provider: answer.route.provider.clone(),
        model: answer.route.model.clone(),
        effort: answer.route.variant.clone(),
        sign_in: sign_in.to_owned(),
    };
    format!(
        "{APP}{}",
        serde_json::to_string(&entry).expect("serializing an app entry")
    )
}

fn request_entry(request: &SendRequest) -> Option<Entry> {
    let model = request.runner_params.get("model")?;
    Some(Entry {
        provider: model["provider"].as_str()?.to_owned(),
        model: model["model"].as_str()?.to_owned(),
        effort: match model.get("variant") {
            Some(effort) => Some(effort.as_str()?.to_owned()),
            None => None,
        },
        sign_in: sign_in(request.route_decision_id.as_deref()?)?.to_owned(),
    })
}

fn local_error(code: &str, reason: &str) -> ClientError {
    ClientError::refused(code, reason)
}

fn fault(code: &str, task: &str) -> ClientError {
    tracing::error!(target: "mc_module::own_app", %code, %task,
        "ck-mc: own app task violated its request identity");
    local_error(code, "the app task identity does not match the request")
}

impl<C: RunnerClient> OwnApp<C> {
    /// Once the last publication is durable, close conversations whose last
    /// answer has been read. Leave a possibly running question for recovery.
    pub async fn finish_work(&self) {
        self.end_work(true).await;
    }

    /// End even an unanswered question when its caller will never recover
    /// the result. The app cancels any question still running.
    pub async fn abandon_work(&self) {
        self.end_work(false).await;
    }

    async fn end_work(&self, terminal_only: bool) {
        let ids: Vec<_> = self
            .conversations
            .lock()
            .expect("own app conversations")
            .keys()
            .cloned()
            .collect();
        for id in ids {
            let _ = self.end_conversation(&id, false, terminal_only).await;
        }
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, ClientError> {
        self.client
            .own_app_call(method, params, timeout, None)
            .await
            .and_then(|payload| wire::answer(method, payload))
            .inspect_err(|error| self.note_refusal(error.code.as_deref()))
    }

    async fn run_task(
        &self,
        params: Value,
        check: Option<DispatchCheck>,
    ) -> Result<TaskReply, ClientError> {
        self.client
            .own_app_call(wire::RUN, params, CALL_TIMEOUT, check)
            .await
            .and_then(|payload| wire::answer(wire::RUN, payload))
            .inspect_err(|error| self.note_refusal(error.code.as_deref()))
    }

    async fn read_task(&self, task_id: &str, wait_ms: u64) -> Result<TaskReply, ClientError> {
        let reply: TaskReply = self
            .call(
                wire::RESULT,
                json!({"task_id": task_id, "wait_ms": wait_ms}),
                CALL_TIMEOUT,
            )
            .await
            .map_err(wire::task_refusal)?;
        if reply.task_id != task_id {
            return Err(wire::bad_answer(wire::RESULT, "task ID differs"));
        }
        self.note_ending(&reply);
        if matches!(&reply.state, TaskState::Failed { code, .. } if code == "task_id_reuse") {
            let _ = fault("task_id_reuse", &self.task);
        }
        Ok(reply)
    }

    async fn wait_for_round(
        &self,
        state: &mut Conversation,
        task: &str,
    ) -> Result<(), ClientError> {
        loop {
            let reply = self.read_task(task, RESULT_WAIT_MS).await?;
            let running = matches!(reply.state, TaskState::Running);
            state.remember(&reply);
            if !running {
                return Ok(());
            }
            // A conforming owner normally waited; yield with a bound even
            // if it answered immediately.
            tokio::time::sleep(crate::run_ends::FAST_POLL).await;
        }
    }

    fn route_error(&self, error: ClientError) -> RouteError {
        if error.code.as_deref() == Some("unknown_method") {
            return RouteError {
                code: "not_runnable".into(),
                message: "This app does not support background tasks yet.".into(),
                detail: None,
            };
        }
        let code = error
            .code
            .as_deref()
            .filter(|code| {
                matches!(
                    *code,
                    "not_found"
                        | "chat_deleted"
                        | "tools_unsupported"
                        | "wrong_task"
                        | "app_closed"
                        | "inventory_incomplete"
                        | "cost_unknown"
                        | "not_runnable"
                )
            })
            .unwrap_or("routing_unavailable");
        RouteError {
            code: code.into(),
            message: error.message,
            detail: error.detail,
        }
    }
}

impl<C: RunnerClient> Router for OwnApp<C> {
    async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouteError> {
        if request.consumer != self.task {
            return Err(self.route_error(fault("wrong_task", &self.task)));
        }
        let tried: Vec<Entry> = request
            .exclude
            .into_iter()
            .flatten()
            .filter_map(|key| serde_json::from_str(key.strip_prefix(APP)?).ok())
            .collect();
        let mut params = json!({"task": self.task, "tried": tried});
        self.target.name_in(&mut params);
        let selection: wire::Selection = self
            .call(wire::MODEL, params, CALL_TIMEOUT)
            .await
            .map_err(|error| self.route_error(error))?;
        match (selection.choice, selection.none) {
            (Some(choice), None) if choice.context > 0 && choice.output > 0 => {
                let entry = choice.entry;
                let mut route = RouteRef::new(entry.provider, entry.model);
                route.variant = entry.effort;
                let mut runner = RunnerRef::new(OWNER, route.clone());
                runner.harness = Some(self.target.harness().to_owned());
                let source = choice
                    .source
                    .as_ref()
                    .and_then(Value::as_str)
                    .filter(|source| matches!(*source, "configured" | "chat" | "covered"))
                    .unwrap_or("other");
                tracing::debug!(target: "mc_module::own_app", task = %self.task, %source,
                    "ck-mc: own app selected the task model");
                Ok(SelectAnswer::new(
                    decision_id(&entry.sign_in),
                    route,
                    runner,
                    choice.context,
                    choice.output,
                    u64::MAX,
                    "selected by the app owner",
                ))
            }
            (None, Some(none)) => {
                self.note_refusal(Some(&none.code));
                Err(RouteError {
                    code: wire::failure_code(&none.code).to_owned(),
                    message: none.message,
                    detail: Some(wire::wait_detail(
                        self.target.harness(),
                        none.retryable,
                        none.retry_after_ms,
                    )),
                })
            }
            _ => {
                Err(self.route_error(wire::bad_answer(wire::MODEL, "expected one choice or none")))
            }
        }
    }

    async fn report(&self, _request: ReportRequest) {}
}

impl<C: RunnerClient> OwnApp<C> {
    async fn dispatch(
        &self,
        child: &Child,
        request: SendRequest,
        creates_child: bool,
        check: Option<DispatchCheck>,
    ) -> Result<SendReply, ClientError> {
        if request.plan.is_some()
            || request.content.is_some()
            || request
                .runner_params
                .get("tools")
                .is_some_and(|tools| tools.as_array().is_none_or(|list| !list.is_empty()))
        {
            return Err(local_error(
                "tools_unsupported",
                "The app runs text-only tasks.",
            ));
        }
        let Some(prompt) = request.prompt.as_ref().filter(|prompt| !prompt.is_empty()) else {
            return Err(local_error(
                "invalid_request",
                "The app task needs a text question.",
            ));
        };
        let entry = request_entry(&request).ok_or_else(|| fault("wrong_entry", &self.task))?;
        let system = request
            .runner_params
            .get("system")
            .and_then(Value::as_str)
            .ok_or_else(|| local_error("invalid_request", "The app task needs a system prompt."))?;
        let output = request
            .runner_params
            .get("generation")
            .and_then(|value| value["max_output_tokens"].as_u64())
            .filter(|&output| output > 0)
            .ok_or_else(|| local_error("invalid_request", "The app task needs an output limit."))?;

        let conversation = id("conv", child, None);
        let task_id = id("task", child, Some(&request.send_id));
        let state = self.conversation(&conversation);
        let mut state = state.lock().await;
        if state.ended {
            return Err(local_error(
                NEVER_STARTED,
                "The app conversation has already ended.",
            ));
        }
        let existing = state.rounds.iter().position(|round| round.id == task_id);
        let earlier = existing
            .unwrap_or(state.rounds.len())
            .checked_sub(1)
            .map(|index| state.rounds[index].id.clone());
        let messages = if let Some(position) = existing {
            let round = &state.rounds[position];
            if round.entry != entry
                || round.system != system
                || round.output != output
                || round.messages.last().map(|message| message.text.as_str())
                    != Some(prompt.as_str())
            {
                return Err(fault("task_id_reuse", &self.task));
            }
            round.messages.clone()
        } else {
            // A second question must extend an answer, never replace one. Do
            // not try to rebuild the original request from today's transcript.
            if !creates_child && state.rounds.is_empty() {
                // A caller asking a continuation already has the first answer,
                // even though our prefix was lost with the previous process.
                state.owner_used = true;
                return Err(local_error(
                    NEVER_STARTED,
                    "The earlier app question is not in memory.",
                ));
            }
            if let Some(previous) = state.rounds.last() {
                if matches!(previous.outcome, RoundOutcome::Running) {
                    let previous_id = previous.id.clone();
                    self.wait_for_round(&mut state, &previous_id).await?;
                }
            }
            let last_answer = state
                .rounds
                .iter()
                .rev()
                .find(|round| !matches!(round.outcome, RoundOutcome::NeverStarted));
            let mut messages = match last_answer {
                None if creates_child => Vec::new(),
                Some(round) if !creates_child && round.entry == entry && round.system == system => {
                    let RoundOutcome::Done(text) = &round.outcome else {
                        return Err(local_error(
                            NEVER_STARTED,
                            "The earlier app question has no answer.",
                        ));
                    };
                    let mut messages = round.messages.clone();
                    messages.push(Message {
                        role: "assistant",
                        text: text.clone(),
                    });
                    messages
                }
                _ => {
                    return Err(local_error(
                        NEVER_STARTED,
                        "The earlier app question cannot be continued.",
                    ))
                }
            };
            messages.push(Message {
                role: "user",
                text: prompt.clone(),
            });
            messages
        };
        if system.len() > MESSAGE_LIMIT
            || messages
                .iter()
                .any(|message| message.text.len() > MESSAGE_LIMIT)
        {
            return Err(local_error(
                "too_long",
                "An app task message exceeds 64 MB.",
            ));
        }
        if check.as_ref().is_some_and(|check| !check()) {
            return Err(local_error(INPUT_NOT_ADMITTED, "input authority changed"));
        }

        let mut params = json!({
            "conversation": conversation,
            "task_id": task_id,
            "task": self.task,
            "entry": entry,
            "system": system,
            "messages": messages,
            "max_output_tokens": output,
            "timeout_ms": QUESTION_TIMEOUT_MS,
        });
        self.target.name_in(&mut params);
        if existing.is_none() {
            state.rounds.push(Round {
                id: task_id.clone(),
                entry,
                system: system.to_owned(),
                messages,
                output,
                outcome: RoundOutcome::Running,
            });
        }
        let previous_ending = std::mem::replace(&mut state.read_ending, false);
        // A dropped wait does not prove the request stayed home. Save its
        // exact prefix before dispatch, and leave the question readable by ID.
        let previously_used = std::mem::replace(&mut state.owner_used, true);
        let mut reply = self.run_task(params.clone(), check.clone()).await;
        if matches!(&reply, Err(error) if error.code.as_deref() == Some("conversation_busy")) {
            if let Some(earlier) = earlier {
                reply = match self.wait_for_round(&mut state, &earlier).await {
                    Err(error) => Err(error),
                    Ok(()) if check.as_ref().is_some_and(|check| !check()) => {
                        Err(local_error(INPUT_NOT_ADMITTED, "input authority changed"))
                    }
                    Ok(()) => self.run_task(params, check).await,
                };
            }
        }
        let reply: TaskReply = match reply {
            Ok(reply) => reply,
            // The ID is already known here, unlike an ordinary runner's
            // server-assigned run ID. Read it without sending the question again.
            Err(error)
                if error.outcome_unknown
                    && error.code.as_deref() != Some(crate::client::OUTCOME_UNKNOWN) =>
            {
                return Ok(
                    SendReply::new(cortexkit_role_llm_runner::send::states::ACTIVE)
                        .with_run_id(task_id),
                );
            }
            Err(error) => {
                if existing.is_none() && !error.outcome_unknown {
                    state.rounds.pop();
                    state.owner_used = previously_used;
                    state.read_ending = previous_ending;
                }
                if error.code.as_deref() == Some("task_id_reuse") {
                    let _ = fault("task_id_reuse", &self.task);
                }
                return Err(wire::task_refusal(error));
            }
        };
        if reply.task_id != task_id {
            return Err(wire::bad_answer(wire::RUN, "task ID differs"));
        }
        self.note_ending(&reply);
        state.remember(&reply);
        Ok(reply.receipt())
    }

    async fn result(
        &self,
        child: &Child,
        task_id: &str,
        wait_ms: u64,
    ) -> Result<TaskReply, ClientError> {
        let conversation = id("conv", child, None);
        let state = self.conversation(&conversation);
        let mut state = state.lock().await;
        if state.ended {
            return Err(wire::task_refusal(local_error(
                "unknown_task",
                "The app conversation has ended.",
            )));
        }
        state.owner_used = true;
        let reply = self.read_task(task_id, wait_ms).await?;
        if state.rounds.last().is_none_or(|round| round.id == task_id) {
            state.read_ending = !matches!(reply.state, TaskState::Running);
        }
        state.remember(&reply);
        Ok(reply)
    }

    async fn end(&self, child: &Child, cancel: bool) -> Result<bool, ClientError> {
        self.end_conversation(&id("conv", child, None), cancel, false)
            .await
    }

    async fn end_conversation(
        &self,
        conversation: &str,
        cancel: bool,
        terminal_only: bool,
    ) -> Result<bool, ClientError> {
        let state = self.conversation(conversation);
        let mut state = state.lock().await;
        if state.ended || (!state.owner_used && !cancel) || (terminal_only && !state.read_ending) {
            return Ok(false);
        }
        state.ended = true;
        state.rounds.clear();
        let result: Result<wire::Ended, _> = self
            .call(
                wire::END,
                json!({"conversation": conversation}),
                END_TIMEOUT,
            )
            .await;
        if let Err(error) = &result {
            tracing::debug!(target: "mc_module::own_app", %conversation, %error,
                "ck-mc: own app conversation could not be ended");
        }
        result.map(|reply| reply.ended)
    }
}

macro_rules! forward_async {
    ($(fn $name:ident($($arg:ident: $ty:ty),*) $(-> $output:ty)?;)*) => {
        $(async fn $name(&self, $($arg: $ty),*) $(-> $output)? {
            self.client.$name($($arg),*).await
        })*
    };
}

impl<C: RunnerClient> RunnerClient for OwnApp<C> {
    fn own_app_harness(&self) -> Option<&str> {
        Some(self.target.harness())
    }

    fn own_app_deleted_chat(&self) -> Option<&SessionRef> {
        let Target::Chat(chat) = &self.target;
        self.chat_deleted().then_some(chat)
    }

    fn runner_setup(&self, runner: &str) {
        self.client.runner_setup(runner);
    }

    fn runner_connection_epoch(&self) -> u64 {
        self.client.runner_connection_epoch()
    }

    fn role_leases(&self) -> Arc<dyn RoleLeases> {
        self.client.role_leases()
    }

    fn door_stream(&self) -> String {
        self.client.door_stream()
    }

    async fn send_child(
        &self,
        child: &Child,
        request: SendRequest,
    ) -> Result<SendReply, ClientError> {
        self.dispatch(child, request, true, None).await
    }

    async fn send_child_guarded(
        &self,
        child: &Child,
        request: SendRequest,
        check: DispatchCheck,
    ) -> Result<SendReply, ClientError> {
        self.dispatch(child, request, true, Some(check)).await
    }

    async fn send_child_task(
        &self,
        child: &Child,
        request: SendRequest,
        creates_child: bool,
        check: Option<DispatchCheck>,
    ) -> Result<SendReply, ClientError> {
        self.dispatch(child, request, creates_child, check).await
    }

    async fn child_send_status(
        &self,
        child: &Child,
        request: SendStatusRequest,
    ) -> Option<Result<SendStatusReply, ClientError>> {
        let task = id("task", child, Some(&request.send_id));
        Some(
            self.result(child, &task, 0)
                .await
                .map(|reply| reply.receipt()),
        )
    }

    async fn child_result(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.result(child, &request.run_id, RESULT_WAIT_MS)
            .await?
            .result()
    }

    async fn child_status(
        &self,
        child: &Child,
        request: RunStatusRequest,
    ) -> Result<RunStatus, ClientError> {
        let task = request
            .run_id
            .as_deref()
            .ok_or_else(|| local_error("invalid_request", "An app status read needs a task ID."))?;
        let result = self.result(child, task, 0).await?.result()?;
        let mut status = RunStatus::new(result.state);
        status.error = result.error;
        status.finish = result.finish;
        status.usage = result.usage;
        Ok(status)
    }

    async fn child_result_unscoped(
        &self,
        child: &Child,
        request: RunResultRequest,
    ) -> Result<RunResult, ClientError> {
        self.child_result(child, request).await
    }

    async fn child_send_status_unscoped(
        &self,
        child: &Child,
        request: SendStatusRequest,
    ) -> Result<SendStatusReply, ClientError> {
        let task = id("task", child, Some(&request.send_id));
        self.result(child, &task, 0)
            .await
            .map(|reply| reply.receipt())
    }

    async fn cancel_child_run(&self, child: &Child, run_id: &str) -> Result<bool, ClientError> {
        Ok(matches!(
            self.cancel_child_run_outcome(child, run_id).await?,
            ChildCancel::Accepted
        ))
    }

    async fn cancel_child_run_outcome(
        &self,
        child: &Child,
        run_id: &str,
    ) -> Result<ChildCancel, ClientError> {
        // A terminal answer still belongs to the reader. Don't delete it
        // merely because a cancellation raced the provider's final response.
        if !matches!(
            self.result(child, run_id, 0).await?.state,
            TaskState::Running
        ) {
            return Ok(ChildCancel::NotActive);
        }
        self.end(child, true).await.map(|ended| {
            if ended {
                ChildCancel::Accepted
            } else {
                ChildCancel::Refused
            }
        })
    }

    async fn child_done(&self, child: &Child) {
        let _ = self.end(child, false).await;
    }

    forward_async! {
        fn own_app_call(method: &str, params: Value, timeout: Duration, check: Option<DispatchCheck>) -> Result<Value, ClientError>;
        fn note_chat_scope(session: &SessionRef, scope: &crate::route::ChatScope);
        fn notice_keep(session: &SessionRef) -> bool;
        fn turn_system_cleared(session: &SessionRef) -> bool;
        fn send_status_available(session: &SessionRef) -> Option<bool>;
        fn clock_note_delivery(session: &SessionRef) -> Option<Vec<cortexkit_role_llm_runner::delivery_order::Mode>>;
        fn end_worker_scope(scope: &WorkerScope) -> Result<(), ClientError>;
        fn read(session: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError>;
        fn harness_move_list_page(session: &SessionRef, request: Value) -> Result<Vec<u8>, ClientError>;
        fn apply_view(session: &SessionRef, request: ApplyViewRequest) -> Result<ApplyViewAnswer, ClientError>;
        fn applied_view(session: &SessionRef) -> Result<AppliedViewAnswer, ClientError>;
        fn send(session: &SessionRef, request: SendRequest) -> Result<SendReply, ClientError>;
        fn send_status(session: &SessionRef, request: SendStatusRequest) -> Result<SendStatusReply, ClientError>;
        fn retract_own_send(session: &SessionRef, request: RetractRequest) -> Result<RetractReply, ClientError>;
        fn synapse_call(session: &SessionRef, module: &str, method: &str, params: Value) -> Result<Value, String>;
        fn synapse_lab_call(session: &SessionRef, module: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, String>;
        fn synapse_embedding_call(module: &str, method: &str, params: Value, timeout: Duration) -> Result<Value, crate::embedding::synapse::Refusal>;
        fn entorhinal_call(session: &SessionRef, body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>>;
        fn catalog_call(body: Vec<u8>) -> Option<Result<Vec<u8>, EntorhinalRefusal>>;
        fn ready_participants(capability: &str) -> Result<Vec<String>, String>;
        fn door_call(method: &str, params: Value, deadline: Duration) -> Result<Value, DoorRefusal>;
        fn core_call(method: &str, params: Value, deadline: Duration) -> Result<Value, CoreRefusal>;
    }
}
