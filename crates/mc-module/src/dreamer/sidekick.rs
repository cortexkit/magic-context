//! Prefrontal's reader-management wire types for dreamer child sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::client::{CoreRefusal, RunnerClient};

const POLL_INTERVAL: Duration = Duration::from_secs(15);
const STOP_BUDGET: Duration = Duration::from_secs(10);
const LIST: &str = "sidekick.module_requests";
const STOP: &str = "sidekick.module_stop";

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct ModuleRequests {
    requests: Vec<ReaderRequest>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ReaderRequest {
    caller_session: String,
    request_id: String,
    started_at_ms: u64,
    tasks: Vec<ReaderTask>,
    title: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ReaderTask {
    task: u64,
    kind: String,
    model: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_progress_at_ms: Option<u64>,
}

impl ReaderTask {
    fn unfinished(&self) -> bool {
        // A state added by Prefrontal may still be active. Exclude only states
        // known to have ended so an older module does not leave a reader running.
        !matches!(self.state.as_str(), "answered" | "stopped")
    }

    fn over_limit(&self, limit: u64) -> bool {
        // Prefrontal reports disjoint token counts. Even an incomplete total
        // can exceed the limit, but missing counts remain unknown in the report.
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_tokens,
        ]
        .into_iter()
        .flatten()
        .map(u128::from)
        .sum::<u128>()
            > u128::from(limit)
    }

    fn fill_missing_from(&mut self, older: &Self) {
        self.steps = self.steps.or(older.steps);
        self.input_tokens = self.input_tokens.or(older.input_tokens);
        self.cached_input_tokens = self.cached_input_tokens.or(older.cached_input_tokens);
        self.cache_write_tokens = self.cache_write_tokens.or(older.cache_write_tokens);
        self.last_progress_at_ms = self.last_progress_at_ms.or(older.last_progress_at_ms);
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Refusal {
    code: RefusalCode,
    message: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum RefusalCode {
    NotFound,
    NotPermitted,
    InvalidRequest,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply<T> {
    Result { result: T },
    Error { error: Refusal },
}

async fn call<T: DeserializeOwned>(
    client: &impl RunnerClient,
    method: &str,
    params: Value,
) -> Result<Option<T>, String> {
    match client.core_call(method, params, STOP_BUDGET).await {
        Ok(value) => match serde_json::from_value(value) {
            Ok(Reply::Result { result }) => Ok(Some(result)),
            Ok(Reply::Error { error }) if error.code == RefusalCode::NotFound => Ok(None),
            Ok(Reply::Error { error }) => {
                Err(format!("{method}: {:?}: {}", error.code, error.message))
            }
            Err(error) => Err(format!("{method}: could not decode the reply: {error}")),
        },
        Err(CoreRefusal { code, .. }) if code == "not_found" => Ok(None),
        Err(error) => Err(format!("{method}: {}: {}", error.code, error.message)),
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum StopReason {
    ReviewEnded,
    TokenLimit,
}

#[derive(Serialize)]
struct Stopped {
    caller_session: String,
    request_id: String,
    reason: StopReason,
    #[serde(flatten)]
    task: ReaderTask,
}

#[derive(Default, Serialize)]
pub(super) struct Readers {
    #[serde(skip)]
    sessions: BTreeSet<String>,
    #[serde(skip)]
    pending: BTreeMap<String, BTreeMap<u64, ReaderTask>>,
    stopped: Vec<Stopped>,
    errors: BTreeSet<String>,
}

impl Readers {
    pub(super) fn offered(&mut self, session: &str) {
        self.sessions.insert(session.into());
    }

    pub(super) fn was_offered(&self) -> bool {
        !self.sessions.is_empty()
    }

    pub(super) async fn during<T>(
        &mut self,
        client: &impl RunnerClient,
        session: &str,
        limit: u64,
        review: impl Future<Output = T>,
    ) -> T {
        if !self.sessions.contains(session) {
            return review.await;
        }
        let monitor = async {
            let mut ticks = tokio::time::interval_at(
                tokio::time::Instant::now() + POLL_INTERVAL,
                POLL_INTERVAL,
            );
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                if tokio::time::timeout(STOP_BUDGET, self.sweep(client, session, Some(limit)))
                    .await
                    .is_err()
                {
                    self.errors
                        .insert(format!("{session}: Sidekick token check timed out"));
                }
            }
        };
        tokio::select! {
            biased;
            result = review => result,
            () = monitor => unreachable!("the reader monitor only ends with the review"),
        }
    }

    pub(super) async fn finish(&mut self, client: &impl RunnerClient) {
        if !self.was_offered() {
            return;
        }
        let sessions = self.sessions.clone();
        let sweep = async {
            for session in sessions {
                self.sweep(client, &session, None).await;
            }
        };
        if tokio::time::timeout(STOP_BUDGET, sweep).await.is_err() {
            self.errors.insert("Sidekick cleanup timed out".into());
        }
    }

    async fn sweep(&mut self, client: &impl RunnerClient, session: &str, limit: Option<u64>) {
        let requests =
            match call::<ModuleRequests>(client, LIST, json!({"caller_session": session})).await {
                Ok(Some(reply)) => reply.requests,
                Ok(None) => return,
                Err(error) => {
                    self.errors.insert(format!("{session}: {error}"));
                    return;
                }
            };
        // The module can manage requests from several labs at once. Check the
        // owner even though the query asked Prefrontal to filter by session.
        for request in requests.into_iter().filter(|r| r.caller_session == session) {
            self.stop_selected(client, request, limit).await;
        }
    }

    async fn stop_selected(
        &mut self,
        client: &impl RunnerClient,
        request: ReaderRequest,
        limit: Option<u64>,
    ) {
        let ReaderRequest {
            caller_session,
            request_id,
            tasks,
            ..
        } = request;
        let mut selected = BTreeMap::new();
        for mut task in tasks {
            if self
                .stopped
                .iter()
                .any(|entry| entry.request_id == request_id && entry.task.task == task.task)
            {
                continue;
            }
            let pending = self
                .pending
                .get_mut(&request_id)
                .and_then(|tasks| tasks.remove(&task.task));
            if let Some(older) = pending {
                task.fill_missing_from(&older);
                // The review can end while the token stop is awaiting its
                // reply. A later list can still confirm the stop and its usage.
                if task.state == "stopped" {
                    self.stopped.push(Stopped {
                        caller_session: caller_session.clone(),
                        request_id: request_id.clone(),
                        reason: StopReason::TokenLimit,
                        task,
                    });
                    continue;
                }
            }
            if task.unfinished() && limit.is_none_or(|limit| task.over_limit(limit)) {
                selected.insert(task.task, task);
            }
        }
        if selected.is_empty() {
            return;
        }

        let reason = match limit {
            Some(_) => {
                self.pending.insert(request_id.clone(), selected.clone());
                StopReason::TokenLimit
            }
            None => StopReason::ReviewEnded,
        };
        let nums: Vec<_> = selected.keys().copied().collect();
        let params = json!({"request_id":request_id, "tasks":nums});
        let reply = match call::<ReaderRequest>(client, STOP, params).await {
            Ok(reply) => reply,
            Err(error) => {
                self.errors
                    .insert(format!("{caller_session}, {request_id}: {error}"));
                return;
            }
        };
        self.pending.remove(&request_id);
        let Some(reply) = reply else { return };
        if reply.caller_session != caller_session || reply.request_id != request_id {
            self.errors.insert(format!(
                "{caller_session}, {request_id}: Sidekick stop replied for a different request"
            ));
            return;
        }
        for (num, from_list) in selected {
            match reply.tasks.iter().find(|task| task.task == num) {
                Some(task) if task.state == "stopped" => {
                    let mut task = task.clone();
                    task.fill_missing_from(&from_list);
                    self.stopped.push(Stopped {
                        caller_session: caller_session.clone(),
                        request_id: request_id.clone(),
                        reason,
                        task,
                    });
                }
                // An answer may arrive between listing and stopping a task.
                Some(task) if !task.unfinished() => (),
                _ => {
                    self.errors.insert(format!(
                        "{caller_session}, {request_id}: Sidekick stop did not end task {num}"
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "sidekick_tests.rs"]
mod tests;
