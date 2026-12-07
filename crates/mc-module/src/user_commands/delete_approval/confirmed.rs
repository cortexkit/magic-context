use super::{refusal, wire, Check, Command, DeleteTarget, Note, OwnerRef, RunReply, Targets};
use std::time::Duration;

/// A yes may be used only to delete the memories or notes named by that run.
/// The private fields keep construction inside the module that checks the reply.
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

    pub(in crate::user_commands) fn matches_notes(
        &self,
        request_id: &str,
        project: &str,
        rows: &[Note],
    ) -> bool {
        self.command == Command::Note
            && self.request_id == request_id
            && self.targets == Targets::Notes(project, rows)
    }
}

pub(in crate::user_commands) async fn ask<'a>(
    check: Check<'_>,
    command: Command,
    request_id: &'a str,
    targets: Targets<'a>,
) -> Result<Approval<'a>, RunReply> {
    let summary = command.summary(targets.count());
    // Read our own deadline before polling the SDK, which uses the same bound
    // but does not distinguish its timeout from other unavailable replies.
    let answer = tokio::select! {
        biased;
        _ = check.cancelled() => return Err(RunReply::new(wire::outcomes::APPROVAL_UNAVAILABLE)),
        _ = tokio::time::sleep(Duration::from_secs(290)) => {
            return Err(RunReply::new(wire::outcomes::APPROVAL_EXPIRED));
        }
        answer = check.request(summary, command.id()) => answer,
    };
    match answer {
        Ok(()) => Ok(Approval {
            command,
            request_id,
            targets,
        }),
        Err(error) => Err(RunReply::new(refusal(error))),
    }
}
