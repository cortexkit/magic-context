//! Commands a person runs from the apps. What the relay says about the caller
//! is kept for the audit record only; authorization uses the caller the daemon
//! attested for the route.

use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_user_commands as wire;
use serde_json::Value;
use wire::{Command, ErrorBody, ModulePreviewRequest, ModuleRunRequest, RunReply, Subject};

pub(crate) mod delete_approval;
mod docs;
pub(crate) mod dreamer;
pub(crate) mod leftovers;
mod memories;
mod notes;
pub(crate) mod owner;

const MAX_COMMAND_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Noun {
    Memory,
    Note,
    Part,
    Message,
    Change,
    Proposal,
    Observation,
    Character,
    Entry,
}

impl Noun {
    pub(crate) fn for_count(self, count: u64) -> &'static str {
        let (one, many) = match self {
            Self::Memory => ("memory", "memories"),
            Self::Note => ("note", "notes"),
            Self::Part => ("part", "parts"),
            Self::Message => ("message", "messages"),
            Self::Change => ("change", "changes"),
            Self::Proposal => ("proposal", "proposals"),
            Self::Observation => ("observation", "observations"),
            Self::Character => ("character", "characters"),
            Self::Entry => ("entry", "entries"),
        };
        if count == 1 {
            one
        } else {
            many
        }
    }
}

#[cfg(test)]
mod noun_tests {
    use super::Noun;

    #[test]
    fn count_nouns_at_zero_one_and_two() {
        for (noun, one, many) in [
            (Noun::Memory, "memory", "memories"),
            (Noun::Note, "note", "notes"),
            (Noun::Part, "part", "parts"),
            (Noun::Message, "message", "messages"),
            (Noun::Change, "change", "changes"),
            (Noun::Proposal, "proposal", "proposals"),
            (Noun::Observation, "observation", "observations"),
            (Noun::Character, "character", "characters"),
            (Noun::Entry, "entry", "entries"),
        ] {
            assert_eq!(noun.for_count(0), many);
            assert_eq!(noun.for_count(1), one);
            assert_eq!(noun.for_count(2), many);
        }
    }
}

/// Every command this build declares: the session commands, then the
/// person's commands on memories, observations, the dreamer and notes, whose
/// subjects (computer, workspace, project, agent) user-commands 0.1.2 added.
/// Built once: the category choices come from the bundled profile.
pub(crate) fn describe() -> wire::DescribeReply {
    static ALL: std::sync::OnceLock<wire::DescribeReply> = std::sync::OnceLock::new();
    ALL.get_or_init(|| {
        let mut commands = session_commands();
        commands.extend(owner::declarations());
        wire::DescribeReply::new(commands).expect("static command declarations")
    })
    .clone()
}

/// Commands the apps offer on a session.
fn session_commands() -> Vec<Command> {
    let flush = Command::new(
        "flush",
        "Flush context",
        "Lands queued drops, routine cleanup and new context in one rebuild at the next request.",
        wire::SubjectKind::Session,
        vec![],
        vec!["reversible".into(), "context_change".into()],
        Some(wire::Run::new()),
    );
    let mut keep = wire::Arg::new(
        "messages_to_keep",
        wire::ArgKind::Number,
        "Keep the newest N messages",
    );
    keep.default = Some(20.into());
    let wrapup = Command::new(
        "wrapup",
        "Summarize history",
        "Summarizes older history with a model, keeping the newest N messages as they are (default 20). The original text stays recoverable; summaries appear on the next rebuild.",
        wire::SubjectKind::Session,
        vec![keep],
        vec!["reversible".into(), "context_change".into()],
        Some(wire::Run::new()),
    );
    vec![flush, wrapup]
}

pub(crate) fn messages_to_keep(args: &serde_json::Map<String, Value>) -> Result<u64, ErrorBody> {
    let n = match args.get("messages_to_keep") {
        None => 20.0,
        Some(value) => value
            .as_f64()
            .ok_or_else(|| invalid("args.messages_to_keep"))?,
    };
    if !n.is_finite() || n < 0.0 || n.fract() != 0.0 || n > 9_007_199_254_740_991.0 {
        return Err(invalid("args.messages_to_keep"));
    }
    Ok(n as u64)
}

pub(crate) fn invalid(field: &str) -> ErrorBody {
    wire::ValidationError::new(field).refusal()
}

/// Read caller and session labels only after handling the call. They explain
/// who opened a command, but cannot grant admission or change its result.
/// Never log command arguments.
pub(crate) fn audit(body: &[u8], result: &Result<Value, ErrorBody>) {
    let envelope = (body.len() <= MAX_COMMAND_BYTES)
        .then(|| serde_json::from_slice::<Value>(body).ok())
        .flatten()
        .unwrap_or(Value::Null);
    let label = |path| envelope.pointer(path).and_then(Value::as_str).unwrap_or("");
    let outcome = match result {
        Err(error) => error.code.as_str(),
        Ok(reply) => reply
            .get("reason")
            .or_else(|| reply.get("outcome"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| match reply.get("available").and_then(Value::as_bool) {
                Some(true) => "available",
                Some(false) => "unavailable",
                None => "ok",
            }),
    };
    tracing::info!(
        op = label("/method"),
        command_id = label("/params/id"),
        subject = label("/params/subject/kind"),
        runner = label("/params/subject/session/runner"),
        harness = label("/params/subject/session/harness"),
        session = label("/params/subject/session/session"),
        project = label("/params/subject/project_id"),
        workspace = label("/params/subject/workspace_id"),
        agent = label("/params/subject/agent_id"),
        app = label("/params/caller/app"),
        admission = label("/params/caller/admission"),
        device = label("/params/caller/device"),
        outcome,
        "ck-mc: user command"
    );
}

pub(crate) enum Request {
    Preview(ModulePreviewRequest),
    Run(ModuleRunRequest),
}

/// Select by method alone; skipped params are never decoded into command data
/// until the module has checked the daemon-attested caller.
pub(crate) fn method(body: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Method {
        method: String,
    }
    serde_json::from_slice::<Method>(body)
        .ok()
        .map(|m| m.method)
}

impl Request {
    fn subject(&self) -> &Subject {
        match self {
            Self::Preview(r) => &r.subject,
            Self::Run(r) => &r.subject,
        }
    }

    /// The session a session command names; `None` for a command on
    /// memories, observations, the dreamer or notes.
    pub(crate) fn key(&self) -> Option<SessionRef> {
        match self.subject() {
            Subject::Session { session } => Some(SessionRef::new(
                session.runner.clone(),
                session.harness.clone(),
                session.session.clone(),
            )),
            _ => None,
        }
    }
}

pub(crate) fn decode(body: &[u8]) -> Result<Option<Request>, ErrorBody> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Envelope {
        method: String,
        params: Value,
    }
    if body.len() > MAX_COMMAND_BYTES {
        return Err(invalid("request"));
    }
    let envelope: Envelope = serde_json::from_slice(body).map_err(|_| invalid("request"))?;
    if envelope.method == "commands.describe" {
        serde_json::from_value::<wire::DescribeRequest>(envelope.params)
            .map_err(|_| invalid("params"))?;
        return Ok(None);
    }
    let declarations = describe();
    let id = envelope
        .params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("id"))?;
    let command = declarations
        .commands
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| ErrorBody::new(wire::UNKNOWN_COMMAND, "Unknown command."))?;
    match envelope.method.as_str() {
        "commands.preview" => {
            let request: ModulePreviewRequest =
                serde_json::from_value(envelope.params).map_err(|_| invalid("params"))?;
            request.check(command).map_err(|e| e.refusal())?;
            if request.id == "wrapup" {
                messages_to_keep(&request.args)?;
            }
            Ok(Some(Request::Preview(request)))
        }
        "commands.run" => {
            let request: ModuleRunRequest =
                serde_json::from_value(envelope.params).map_err(|_| invalid("params"))?;
            request.check(command).map_err(|e| e.refusal())?;
            if request.id == "wrapup" {
                messages_to_keep(&request.args)?;
            }
            Ok(Some(Request::Run(request)))
        }
        _ => Err(ErrorBody::new("unknown_method", "Unknown command method.")),
    }
}

pub(crate) async fn execute<C: crate::client::RunnerClient>(
    session: Option<&mut crate::session::Session>,
    client: &C,
    settings: &crate::pass::Settings,
    request: Request,
) -> Result<Value, ErrorBody> {
    match request {
        Request::Preview(request) => {
            let preview = match session {
                Some(session) if request.id == "wrapup" => {
                    session.wrapup_preview(settings, messages_to_keep(&request.args)?)
                }
                Some(session) => session.command_preview(settings, &request.id),
                None => unavailable(),
            };
            preview.check().map_err(|e| e.refusal())?;
            serde_json::to_value(preview).map_err(|_| invalid("reply"))
        }
        Request::Run(request) => {
            let reply = match session {
                Some(session) => session.command_run(client, settings, &request).await?,
                None => RunReply::new(if request.preview_version == "unmanaged" {
                    "not_managed"
                } else {
                    "preview_stale"
                }),
            };
            reply.check().map_err(|e| e.refusal())?;
            serde_json::to_value(reply).map_err(|_| invalid("reply"))
        }
    }
}

/// A run's reply as the command route answers it, checked as every reply is.
pub(crate) fn run_reply_value(reply: Result<RunReply, ErrorBody>) -> Result<Value, ErrorBody> {
    let reply = reply?;
    reply.check().map_err(|e| e.refusal())?;
    serde_json::to_value(reply).map_err(|_| invalid("reply"))
}

/// A preview as the command route answers it, checked as every preview is.
pub(crate) fn preview_value(preview: wire::Preview) -> Result<Value, ErrorBody> {
    preview.check().map_err(|e| e.refusal())?;
    serde_json::to_value(preview).map_err(|_| invalid("reply"))
}

pub(crate) fn unavailable() -> wire::Preview {
    let mut preview = wire::Preview::new("unmanaged", false);
    preview.reason = Some("not_managed".into());
    preview
}

#[cfg(test)]
mod contract_tests;
