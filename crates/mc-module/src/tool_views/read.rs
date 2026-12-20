use cortexkit_role_tool_display::{InvalidParams, DISPLAY_READ_DENIED};
use cortexkit_role_tool_provider::views::{ViewRead, ViewReadFrom, ViewReadIds};
use serde::{ser::SerializeStruct, Serialize, Serializer};
use subc_protocol::ErrorBody;

use super::record::ItemIds;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Read {
    Memories,
    Notes,
}

impl Read {
    pub(crate) fn declaration(self) -> ViewRead {
        let (name, op) = match self {
            Self::Memories => ("memories", "view.memories"),
            Self::Notes => ("notes", "view.notes"),
        };
        ViewRead::new(op).with_ids(
            name,
            ViewReadIds::new(ViewReadFrom::Record, ItemIds::READ_IDS),
        )
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct MemoryFacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) level: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct NoteFacts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReadReply<F> {
    /// One item per requested id, in request order, including misses.
    pub(crate) items: Vec<ReadItem<F>>,
}

#[derive(Debug, Clone)]
pub(crate) enum ReadItem<F> {
    Found { id: String, text: String, facts: F },
    Missing { id: String },
}

impl<F: Serialize> Serialize for ReadItem<F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Found { id, text, facts } => {
                let mut item = serializer.serialize_struct("ReadItem", 4)?;
                item.serialize_field("id", id)?;
                item.serialize_field("found", &true)?;
                item.serialize_field("text", text)?;
                item.serialize_field("facts", facts)?;
                item.end()
            }
            Self::Missing { id } => {
                let mut item = serializer.serialize_struct("ReadItem", 2)?;
                item.serialize_field("id", id)?;
                item.serialize_field("found", &false)?;
                item.end()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ReadError {
    Denied,
    ScopeUnavailable,
    TooLarge,
    InvalidParams(InvalidParams),
}

impl From<ReadError> for ErrorBody {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Denied => ErrorBody::new(DISPLAY_READ_DENIED, "Display read denied."),
            ReadError::ScopeUnavailable => {
                ErrorBody::new("view_scope_unavailable", "The call's scope is unavailable.")
            }
            ReadError::TooLarge => ErrorBody::new(
                "view_read_too_large",
                "The view read exceeds its size limit.",
            ),
            ReadError::InvalidParams(error) => error.refusal(),
        }
    }
}
