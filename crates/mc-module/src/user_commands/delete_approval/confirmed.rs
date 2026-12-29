use super::{refusal, wire, Check, Command, Note, RunReply, Targets};
use crate::memory_writes::person;
use std::time::Duration;

pub(in crate::user_commands) enum Approval<'a> {
    Memories(person::Approval<'a>),
    Notes(NoteApproval<'a>),
    Leftovers(LeftoversApproval<'a>),
}

/// A yes to one deletion never authorizes a different project, review or selection.
pub(crate) struct LeftoversApproval<'a> {
    request_id: &'a str,
    target: &'a crate::user_commands::leftovers::Target,
}

impl LeftoversApproval<'_> {
    pub(crate) fn matches(
        &self,
        request_id: &str,
        project: &str,
        digest: &str,
        groups: &[String],
    ) -> bool {
        self.request_id == request_id
            && self.target.project == project
            && self.target.digest == digest
            && self.target.groups == groups
    }
}

/// A yes may be used only to delete the notes named by that request.
/// The private fields keep construction inside the module that checks the reply.
pub(in crate::user_commands) struct NoteApproval<'a> {
    command: Command,
    request_id: &'a str,
    project: &'a str,
    rows: &'a [Note],
}

impl NoteApproval<'_> {
    pub(in crate::user_commands) fn matches_notes(
        &self,
        request_id: &str,
        project: &str,
        rows: &[Note],
    ) -> bool {
        self.command == Command::Note
            && self.request_id == request_id
            && self.project == project
            && self.rows == rows
    }
}

pub(in crate::user_commands) async fn ask<'a>(
    check: Check<'_>,
    command: Command,
    request_id: &'a str,
    targets: Targets<'a>,
) -> Result<Approval<'a>, RunReply> {
    let summary = if let Targets::Leftovers(target) = &targets {
        if command != Command::ProjectLeftovers {
            return Err(RunReply::new("preview_stale"));
        }
        target.summary.clone()
    } else {
        if command == Command::ProjectLeftovers {
            return Err(RunReply::new("preview_stale"));
        }
        command.summary(targets.count())
    };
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
        Ok(()) => match targets {
            Targets::Memories(owner, rows)
                if Some(command) == Command::for_memory_level(&owner.level) =>
            {
                Ok(Approval::Memories(
                    person::Approval::approved_by_operator_confirm(owner, request_id, rows),
                ))
            }
            Targets::Memories(..) => Err(RunReply::new("preview_stale")),
            Targets::Notes(project, rows) => Ok(Approval::Notes(NoteApproval {
                command,
                request_id,
                project,
                rows,
            })),
            Targets::Leftovers(target) => Ok(Approval::Leftovers(LeftoversApproval {
                request_id,
                target,
            })),
        },
        Err(error) => Err(RunReply::new(refusal(error))),
    }
}
