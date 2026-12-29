//! Recovering a summary whose side chat can no longer use its billing scope.

use cortexkit_role_llm_runner::run::{states, RunResult, RunResultRequest};
use cortexkit_role_llm_runner::send::{states as send_states, SendReply};
use cortexkit_role_llm_runner::send_status::SendStatusRequest;
use serde::{Deserialize, Serialize};
use tokio::time::{timeout_at, Instant};

use crate::client::{Child, ClientError, RunnerClient};

pub const PENDING: &str = "scope_parent_pending";
pub const ENDED: &str = "scope_parent_ended";
pub const NOT_PERMITTED: &str = "scope_parent_not_permitted";
pub const IDENTITY_CHANGED: &str = "scope_billing_identity_changed";
pub const OWNER_CHANGED: &str = "billing_owner_changed";

pub(super) fn refusal(code: Option<&str>) -> Option<&'static str> {
    match code? {
        PENDING => Some(PENDING),
        ENDED => Some(ENDED),
        NOT_PERMITTED => Some(NOT_PERMITTED),
        IDENTITY_CHANGED => Some(IDENTITY_CHANGED),
        OWNER_CHANGED => Some(OWNER_CHANGED),
        _ => None,
    }
}

pub(super) async fn terminal<C: RunnerClient>(
    client: &C,
    child: &Child,
    result: &RunResult,
) -> Option<&'static str> {
    let code = result.error.as_ref()?.provider_code.as_str();
    if code == "scope_ended" && client.child_is_linked(child).await {
        Some(ENDED)
    } else {
        refusal(Some(code))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendIds {
    pub child: String,
    pub send: String,
    pub run: Option<String>,
}

impl SendIds {
    pub(super) fn new(child: &Child, send: &str, run: Option<&str>) -> Self {
        Self {
            child: child.session.session.clone(),
            send: send.to_owned(),
            run: run.map(str::to_owned),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// There is proof that no step was sent.
    Held {
        code: &'static str,
        ids: SendIds,
        retry_now: bool,
    },
    /// A read could not prove an answer or non-delivery. Keep the original IDs.
    Unreachable {
        changed: bool,
        by_person: bool,
        ids: SendIds,
    },
}

/// A summary gate kept with the dispatch so a restart cannot admit a duplicate.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Gate {
    Timed {
        until_ms: i64,
    },
    Setup,
    Resting,
    Lost {
        newest: u64,
        // Kept for stored rows. The current wrap-up target, not this flag, grants a retry.
        #[serde(default)]
        by_person: bool,
    },
}

impl Gate {
    pub fn from_exit(exit: &Exit, newest: u64) -> Self {
        match exit {
            Exit::Held {
                retry_now: true, ..
            } => Self::Timed {
                until_ms: super::run::now_ms(),
            },
            Exit::Held { .. } if exit.waits_for_setup() => Self::Setup,
            Exit::Held { .. } => Self::Timed {
                until_ms: super::run::now_ms()
                    + super::account_wait::UNTRUSTED_LIST_WAIT.as_millis() as i64,
            },
            Exit::Unreachable {
                changed, by_person, ..
            } if *changed || *by_person => Self::Lost {
                newest,
                by_person: *by_person,
            },
            Exit::Unreachable { .. } => Self::Resting,
        }
    }

    pub fn blocks(&self, now: i64, newest: u64) -> bool {
        match *self {
            Self::Timed { until_ms } => now < until_ms,
            Self::Setup | Self::Resting => true,
            Self::Lost { newest: lost, .. } => newest <= lost,
        }
    }

    pub(super) fn event(&self) -> &'static str {
        match self {
            Self::Timed { .. } | Self::Setup => "held",
            Self::Resting => "resting",
            Self::Lost { .. } => "lost",
        }
    }
}

impl Exit {
    pub(super) fn held(code: &'static str, ids: SendIds) -> Self {
        Self::Held {
            code,
            ids,
            retry_now: false,
        }
    }

    pub fn ids(&self) -> &SendIds {
        match self {
            Self::Held { ids, .. } | Self::Unreachable { ids, .. } => ids,
        }
    }

    pub fn waits_for_setup(&self) -> bool {
        matches!(
            self,
            Self::Held {
                code: ENDED | NOT_PERMITTED | IDENTITY_CHANGED,
                ..
            }
        )
    }
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Held { code, .. } => write!(f, "the summary waits for its payer ({code})"),
            Self::Unreachable { .. } => f.write_str("the summary's result is out of reach"),
        }
    }
}

pub(super) fn unsent(child: &Child, send: &str, run: Option<&str>, code: &'static str) -> Exit {
    Exit::held(code, SendIds::new(child, send, run))
}

pub(super) fn not_delivered(reply: &SendReply, run: Option<&str>) -> bool {
    reply.state == send_states::NOT_DELIVERED
        && match (run, reply.run_id.as_deref()) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => true,
        }
}

pub(super) enum Read {
    Finished(Box<RunResult>),
    Exit(Exit),
}

fn finished(answer: &RunResult, run: &str) -> bool {
    answer.run_id == run
        && answer.state == states::COMPLETED
        && answer
            .final_message
            .as_ref()
            .is_some_and(|message| !message.text.trim().is_empty())
}

/// A wake gets one read on the original scope before trying the unscoped route.
pub(super) async fn wake<C: RunnerClient>(
    client: &C,
    child: &Child,
    mut ids: SendIds,
    observed: Option<&'static str>,
) -> Read {
    let mut code = observed.unwrap_or(ENDED);
    let mut read_receipt = false;
    if ids.run.is_none() {
        read_receipt = true;
        if let Ok(Some(receipt)) = timeout_at(
            Instant::now() + super::run::CLEANUP_GRACE,
            client.child_send_status(child, SendStatusRequest::new(&ids.send)),
        )
        .await
        {
            match receipt {
                Ok(reply) if not_delivered(&reply, None) => {
                    ids.run = reply.run_id;
                    return Read::Exit(Exit::held(
                        refusal(reply.reason.as_deref()).unwrap_or(code),
                        ids,
                    ));
                }
                Ok(reply) => ids.run = reply.run_id,
                Err(error) => code = refusal(error.code.as_deref()).unwrap_or(code),
            }
        }
    }
    if let Some(run) = &ids.run {
        match timeout_at(
            Instant::now() + super::run::CLEANUP_GRACE,
            client.child_result(child, RunResultRequest::new(run)),
        )
        .await
        {
            Ok(Ok(answer)) if finished(&answer, run) => {
                return Read::Finished(Box::new(answer));
            }
            Ok(Ok(answer)) => {
                if code != IDENTITY_CHANGED {
                    code = refusal(
                        answer
                            .error
                            .as_ref()
                            .map(|error| error.provider_code.as_str()),
                    )
                    .unwrap_or(code);
                }
                if !read_receipt {
                    if let Ok(Some(Ok(receipt))) = timeout_at(
                        Instant::now() + super::run::CLEANUP_GRACE,
                        client.child_send_status(child, SendStatusRequest::new(&ids.send)),
                    )
                    .await
                    {
                        if not_delivered(&receipt, Some(run)) {
                            return Read::Exit(Exit::held(
                                refusal(receipt.reason.as_deref()).unwrap_or(code),
                                ids,
                            ));
                        }
                    }
                }
            }
            Ok(Err(error)) if code != IDENTITY_CHANGED => {
                code = refusal(error.code.as_deref()).unwrap_or(code)
            }
            _ => {}
        }
    }
    unscoped(client, child, ids, code).await
}

/// A lost scope cannot authorize another send, but the child owner's unscoped
/// route may still give us the original answer or receipt. Read each ID once.
pub(super) async fn unscoped<C: RunnerClient>(
    client: &C,
    child: &Child,
    mut ids: SendIds,
    code: &'static str,
) -> Read {
    let deadline = Instant::now() + super::run::CLEANUP_GRACE;
    let mut changed = code == IDENTITY_CHANGED;
    let mut result = if let Some(run) = &ids.run {
        match timeout_at(
            deadline,
            client.child_result_unscoped(child, RunResultRequest::new(run)),
        )
        .await
        {
            Ok(Ok(answer)) if finished(&answer, run) => {
                return Read::Finished(Box::new(answer));
            }
            Ok(Ok(answer)) => Some(answer),
            Ok(Err(error)) => {
                changed |= changed_identity(&error);
                None
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let receipt_deadline = Instant::now() + super::run::CLEANUP_GRACE;
    match timeout_at(
        receipt_deadline,
        client.child_send_status_unscoped(child, SendStatusRequest::new(&ids.send)),
    )
    .await
    {
        Ok(Ok(reply)) if not_delivered(&reply, ids.run.as_deref()) => {
            if ids.run.is_none() {
                ids.run = reply.run_id;
            }
            return Read::Exit(Exit::held(
                refusal(reply.reason.as_deref()).unwrap_or(code),
                ids,
            ));
        }
        Ok(Ok(reply)) if ids.run.is_none() => {
            if let Some(run) = &reply.run_id {
                if let Ok(Ok(answer)) = timeout_at(
                    Instant::now() + super::run::CLEANUP_GRACE,
                    client.child_result_unscoped(child, RunResultRequest::new(run)),
                )
                .await
                {
                    if finished(&answer, run) {
                        return Read::Finished(Box::new(answer));
                    }
                    result = Some(answer);
                }
            }
            ids.run = reply.run_id;
        }
        Ok(Err(error)) => changed |= changed_identity(&error),
        _ => {}
    }
    if let Some(result) = result {
        // A live result is not a failed read. It can still finish under the
        // original IDs; a changed scope alone does not close it as lost.
        if matches!(
            result.state.as_str(),
            states::ACTIVE | states::PAUSED | send_states::PENDING
        ) {
            changed = false;
        }
        changed |= result
            .error
            .as_ref()
            .is_some_and(|error| error.provider_code == IDENTITY_CHANGED);
    }
    Read::Exit(Exit::Unreachable {
        changed,
        by_person: false,
        ids,
    })
}

fn changed_identity(error: &ClientError) -> bool {
    error.code.as_deref() == Some(IDENTITY_CHANGED)
}
