//! Project and session context used to resolve memory profiles.

use cortexkit_project_identity::RefusalCode;
use serde_json::Value;

pub(crate) type ProjectContext = cortexkit_agent_identity::ContextProjectReply;
pub(crate) type SessionContext = cortexkit_agent_identity::ContextSessionReply;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContextAnswer<T> {
    Answer(T),
    Refused {
        code: RefusalCode,
        message: String,
        detail: Value,
    },
    NotAnswering,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkspaceHead {
    pub agent: String,
    pub workspace: String,
}
