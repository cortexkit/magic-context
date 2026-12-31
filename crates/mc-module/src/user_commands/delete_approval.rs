//! Require the person's approval before an owner command permanently deletes data.

use super::{notes::Note, wire, RunReply};
use crate::memory_writes::person::{DeleteTarget, OwnerRef};
use subc_client_rs::{OperatorConfirmError, RequestClass, RequestCtx, RequestPools};

mod confirmed;
pub(crate) use confirmed::LeftoversApproval;
pub(super) use confirmed::{ask, Approval, NoteApproval};
pub(super) use wire::outcomes::{APPROVAL_BUSY, APPROVAL_UNAVAILABLE};

const DELETE_SLOTS: usize = 9;

fn refusal(error: OperatorConfirmError) -> &'static str {
    use OperatorConfirmError as Error;
    match error {
        Error::Declined => wire::outcomes::APPROVAL_DECLINED,
        Error::Backoff { .. } => APPROVAL_BUSY,
        Error::PresenceUnsupportedPlatform => APPROVAL_UNAVAILABLE,
        // A check that did not get a decision still leaves the delete unavailable.
        Error::PresenceUnavailable => APPROVAL_UNAVAILABLE,
        Error::SummaryInvalid => APPROVAL_UNAVAILABLE,
        Error::OperationInvalid => APPROVAL_UNAVAILABLE,
        Error::NotPermitted => APPROVAL_UNAVAILABLE,
        Error::Unsupported => APPROVAL_UNAVAILABLE,
        _ => APPROVAL_UNAVAILABLE,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    GlobalMemory,
    WorkspaceMemory,
    ProjectMemory,
    ProjectLeftovers,
    AgentMemory,
    Note,
}

impl Command {
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "global_memory_delete" => Self::GlobalMemory,
            "workspace_memory_delete" => Self::WorkspaceMemory,
            "project_memory_delete" => Self::ProjectMemory,
            super::leftovers::ID => Self::ProjectLeftovers,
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

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::GlobalMemory => "global_memory_delete",
            Self::WorkspaceMemory => "workspace_memory_delete",
            Self::ProjectMemory => "project_memory_delete",
            Self::ProjectLeftovers => super::leftovers::ID,
            Self::AgentMemory => "agent_memory_delete",
            Self::Note => "note_delete",
        }
    }

    pub(super) fn row_kind(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::ProjectLeftovers => "leftover",
            _ => "memory",
        }
    }

    fn summary(self, count: usize) -> String {
        let (prefix, noun) = match self {
            Self::GlobalMemory => ("global ", super::Noun::Memory),
            Self::WorkspaceMemory => ("workspace ", super::Noun::Memory),
            Self::ProjectMemory => ("project ", super::Noun::Memory),
            Self::AgentMemory => ("agent ", super::Noun::Memory),
            Self::Note => ("", super::Noun::Note),
            Self::ProjectLeftovers => {
                unreachable!("leftovers ask with the reviewed counts and scopes")
            }
        };
        format!(
            "Delete {count} {prefix}{} for good",
            noun.for_count(count as u64)
        )
    }
}

pub(crate) fn request_pools() -> RequestPools {
    // Keep a slot for the handler to answer while eight requests are in flight.
    // Beyond that, don't queue deletes behind a check that waits for a person.
    RequestPools::new()
        .with_long_held(DELETE_SLOTS, classify)
        .with_long_held_wait_limit(0, |_| super::owner::unavailable_error())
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
    Leftovers(&'a super::leftovers::Target),
}

impl Targets<'_> {
    pub(super) fn count(&self) -> usize {
        match self {
            Self::Memories(_, rows) => rows.len(),
            Self::Notes(_, rows) => rows.len(),
            Self::Leftovers(target) => target.count,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Check<'a> {
    Daemon(&'a RequestCtx),
    #[cfg(test)]
    Fake(&'a FakeCheck),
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
                module.confirm_operation(&summary, &route, operation).await
            }
            #[cfg(test)]
            Self::Fake(check) => check(summary, operation).await,
            Self::NoRoute => Err(OperatorConfirmError::NotPermitted),
        }
    }

    pub(super) async fn cancelled(self) {
        match self {
            Self::Daemon(ctx) => ctx.cancelled().await,
            Self::NoRoute => std::future::pending().await,
            #[cfg(test)]
            Self::Fake(_) => std::future::pending().await,
        }
    }
}

#[cfg(test)]
pub(crate) async fn approve_memories_for_test<'a>(
    owner: &'a OwnerRef,
    rows: &'a [DeleteTarget],
    request_id: &'a str,
) -> crate::memory_writes::person::Approval<'a> {
    let Approval::Memories(approval) = ask(
        Check::Fake(&|_, _| Box::pin(async { Ok(()) })),
        Command::for_memory_level(&owner.level).unwrap(),
        request_id,
        Targets::Memories(owner, rows),
    )
    .await
    .unwrap() else {
        panic!("the check approved a different target kind");
    };
    approval
}

/// The question names the level, so a yes to another one approves nothing.
#[cfg(test)]
#[tokio::test]
async fn a_yes_to_the_question_for_another_level_approves_no_memory() {
    let subject = crate::memory_writes::person::global();
    for (command, approved) in [
        (Command::ProjectMemory, false),
        (Command::GlobalMemory, true),
    ] {
        let answer = ask(
            Check::Fake(&|_, _| Box::pin(async { Ok(()) })),
            command,
            "run",
            Targets::Memories(&subject, &[]),
        )
        .await;
        match answer {
            Ok(_) => assert!(approved, "a yes for a project deleted a global memory"),
            Err(reply) => {
                assert!(!approved);
                assert_eq!(reply.outcome, "preview_stale");
            }
        }
    }
}

#[test]
#[cfg(test)]
fn leftovers_run_is_long_held_but_preview_is_not() {
    let envelope = |method| {
        serde_json::to_vec(
            &serde_json::json!({"method": method, "params": {"id": "project_leftovers_delete"}}),
        )
        .unwrap()
    };
    assert_eq!(
        classify(&envelope("commands.run")),
        RequestClass::long_held().with_op("project_leftovers_delete")
    );
    assert_eq!(
        classify(&envelope("commands.preview")),
        RequestClass::default_pool()
    );
}
