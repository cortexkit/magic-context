//! Shared wire bindings for Magic Context's tool display records and pages.

pub(crate) mod detail;
pub(crate) mod read;
pub(crate) mod record;
pub(crate) mod summary;

#[cfg(test)]
pub(crate) mod fixtures;
#[cfg(test)]
mod tests;

use cortexkit_role_tool_display::{FieldKind, RecordSchema};
use cortexkit_role_tool_provider::views::{Summary, ViewRead};

use self::{read::Read, record::*};

pub(crate) const TEMPLATE_REVISION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolView {
    Reduce,
    Keep,
    Expand,
    Search,
    Memory,
    Note,
}

impl ToolView {
    pub(crate) fn record_schema(self) -> RecordSchema {
        type Fields = &'static [(&'static str, FieldKind)];
        let (name, tool_fields): (&str, &[Fields]) = match self {
            Self::Reduce => ("mc_ctx_reduce", &[Ranges::FIELDS, ReduceFields::FIELDS]),
            Self::Keep => ("mc_ctx_keep", &[Ranges::FIELDS, KeepFields::FIELDS]),
            Self::Expand => (
                "mc_ctx_expand",
                &[ExpandSelector::FIELDS, ExpandPage::FIELDS],
            ),
            Self::Search => ("mc_ctx_search", &[Search::FIELDS]),
            Self::Memory => ("mc_ctx_memory", &[ItemIds::FIELDS, MemoryFields::FIELDS]),
            Self::Note => ("mc_ctx_note", &[ItemIds::FIELDS, NoteFields::FIELDS]),
        };
        let fields = [Common::<()>::FIELDS, Label::FIELDS]
            .into_iter()
            .chain(tool_fields.iter().copied())
            .flatten()
            .map(|&(name, kind)| (name.to_owned(), kind))
            .collect();
        RecordSchema::new(name, 1, fields)
    }

    pub(crate) fn summary(self) -> Summary {
        summary::for_tool(self)
    }

    pub(crate) fn reads(self) -> Vec<ViewRead> {
        match self {
            Self::Memory => vec![Read::Memories.declaration()],
            Self::Note => vec![Read::Notes.declaration()],
            _ => Vec::new(),
        }
    }
}
