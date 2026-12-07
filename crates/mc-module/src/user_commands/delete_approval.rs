//! Require the computer's approval for an owner command to delete memories or notes.

use super::{notes::Note, wire, RunReply};
use crate::memory_writes::person::{DeleteTarget, OwnerRef};
use subc_client_rs::{OperatorConfirmError, RequestClass, RequestCtx, RequestPools};

pub(super) const APPROVAL_UNAVAILABLE: &str = "approval_unavailable";
pub(super) const APPROVAL_BUSY: &str = "approval_busy";

fn refusal(error: OperatorConfirmError) -> &'static str {
    use OperatorConfirmError as Error;
    match error {
        Error::Declined => wire::outcomes::APPROVAL_DECLINED,
        Error::Backoff { .. } => APPROVAL_BUSY,
        Error::PresenceUnsupportedPlatform => APPROVAL_UNAVAILABLE,
        Error::PresenceUnavailable => APPROVAL_UNAVAILABLE,
        Error::SummaryInvalid => APPROVAL_UNAVAILABLE,
        Error::OperationInvalid => APPROVAL_UNAVAILABLE,
        Error::NotPermitted => APPROVAL_UNAVAILABLE,
        Error::Unsupported => APPROVAL_UNAVAILABLE,
        // PresenceTimedOut => approval_expired when the SDK separates timeout.
        // PresenceSetupRequired => approval_unavailable.
        // PresenceBusy => approval_busy.
        // ConnectionLost => approval_unavailable.
        _ => APPROVAL_UNAVAILABLE,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    GlobalMemory,
    WorkspaceMemory,
    ProjectMemory,
    AgentMemory,
    Note,
}

impl Command {
    pub(super) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "global_memory_delete" => Self::GlobalMemory,
            "workspace_memory_delete" => Self::WorkspaceMemory,
            "project_memory_delete" => Self::ProjectMemory,
            "agent_memory_delete" => Self::AgentMemory,
            "note_delete" => Self::Note,
            _ => return None,
        })
    }

    fn for_memory_level(level: &str) -> Option<Self> {
        Some(match level {
            "global" => Self::GlobalMemory,
            "workspace" => Self::WorkspaceMemory,
            "project" => Self::ProjectMemory,
            "agent" => Self::AgentMemory,
            _ => return None,
        })
    }

    fn id(self) -> &'static str {
        match self {
            Self::GlobalMemory => "global_memory_delete",
            Self::WorkspaceMemory => "workspace_memory_delete",
            Self::ProjectMemory => "project_memory_delete",
            Self::AgentMemory => "agent_memory_delete",
            Self::Note => "note_delete",
        }
    }

    fn summary(self, count: usize) -> String {
        let noun = match (self, count == 1) {
            (Self::GlobalMemory, true) => "global memory",
            (Self::GlobalMemory, false) => "global memories",
            (Self::WorkspaceMemory, true) => "workspace memory",
            (Self::WorkspaceMemory, false) => "workspace memories",
            (Self::ProjectMemory, true) => "project memory",
            (Self::ProjectMemory, false) => "project memories",
            (Self::AgentMemory, true) => "agent memory",
            (Self::AgentMemory, false) => "agent memories",
            (Self::Note, true) => "note",
            (Self::Note, false) => "notes",
        };
        format!("Delete {count} {noun} for good")
    }
}

pub(crate) fn request_pools() -> RequestPools {
    // Only the five deletion runs may spend these eight slots waiting. The
    // SDK queues excess runs in this pool; a different delete is answered
    // busy as soon as its handler is admitted while another check is pending.
    RequestPools::new().with_long_held(8, classify)
}

fn classify(body: &[u8]) -> RequestClass {
    if body.len() <= super::MAX_COMMAND_BYTES {
        #[derive(serde::Deserialize)]
        struct Envelope<'a> {
            method: String,
            #[serde(borrow)]
            params: &'a serde_json::value::RawValue,
        }
        if let Ok(envelope) = serde_json::from_slice::<Envelope<'_>>(body) {
            // Use the same JSON object semantics as the actual decoder, so
            // escaped IDs or repeated keys cannot put a valid run in the short pool.
            if envelope.method == "commands.run" {
                if let Ok(params) = serde_json::from_str::<serde_json::Value>(envelope.params.get())
                {
                    if let Some(command) = params["id"].as_str().and_then(Command::from_id) {
                        return RequestClass::long_held().with_op(command.id());
                    }
                }
            }
        }
    }
    RequestClass::default_pool()
}

#[derive(PartialEq, Eq)]
pub(super) enum Targets<'a> {
    Memories(&'a OwnerRef, &'a [DeleteTarget]),
    Notes(&'a str, &'a [Note]),
}

impl Targets<'_> {
    fn count(&self) -> usize {
        match self {
            Self::Memories(_, rows) => rows.len(),
            Self::Notes(_, rows) => rows.len(),
        }
    }
}

/// A yes may be used only to delete the memories or notes named by that run.
pub(crate) struct Approval<'a> {
    command: Command,
    request_id: &'a str,
    targets: Targets<'a>,
}

impl Approval<'_> {
    pub(crate) fn matches_memories(
        &self,
        request_id: &str,
        owner: &OwnerRef,
        rows: &[DeleteTarget],
    ) -> bool {
        Some(self.command) == Command::for_memory_level(&owner.level)
            && self.request_id == request_id
            && self.targets == Targets::Memories(owner, rows)
    }

    pub(super) fn matches_notes(&self, request_id: &str, project: &str, rows: &[Note]) -> bool {
        self.command == Command::Note
            && self.request_id == request_id
            && self.targets == Targets::Notes(project, rows)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Check<'a> {
    Daemon(&'a RequestCtx),
    #[cfg(test)]
    Fake(&'a FakeCheck),
    #[cfg(test)]
    NoRoute,
}

#[cfg(test)]
pub(crate) type FakeCheck = dyn Fn(String, &'static str) -> FakeReply + Sync;
#[cfg(test)]
pub(crate) type FakeReply =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), OperatorConfirmError>> + Send>>;

impl Check<'_> {
    async fn request(
        self,
        summary: String,
        operation: &'static str,
    ) -> Result<(), OperatorConfirmError> {
        match self {
            Self::Daemon(ctx) => {
                let module = ctx.module_handle();
                let route = ctx.route_handle();
                tokio::select! {
                    biased;
                    _ = ctx.cancelled() => Err(OperatorConfirmError::PresenceUnavailable),
                    answer = module.confirm_operation(&summary, &route, operation) => answer,
                }
            }
            #[cfg(test)]
            Self::Fake(check) => check(summary, operation).await,
            #[cfg(test)]
            Self::NoRoute => Err(OperatorConfirmError::NotPermitted),
        }
    }

    pub(super) async fn cancelled(self) {
        match self {
            Self::Daemon(ctx) => ctx.cancelled().await,
            #[cfg(test)]
            _ => std::future::pending().await,
        }
    }
}

pub(super) async fn ask<'a>(
    check: Check<'_>,
    command: Command,
    request_id: &'a str,
    targets: Targets<'a>,
) -> Result<Approval<'a>, RunReply> {
    let summary = command.summary(targets.count());
    match check.request(summary, command.id()).await {
        Ok(()) => Ok(Approval {
            command,
            request_id,
            targets,
        }),
        Err(error) => Err(RunReply::new(refusal(error))),
    }
}

#[cfg(test)]
pub(crate) async fn approve_memories_for_test<'a>(
    owner: &'a OwnerRef,
    rows: &'a [DeleteTarget],
    request_id: &'a str,
) -> Approval<'a> {
    ask(
        Check::Fake(&|_, _| Box::pin(async { Ok(()) })),
        Command::for_memory_level(&owner.level).unwrap(),
        request_id,
        Targets::Memories(owner, rows),
    )
    .await
    .unwrap()
}
