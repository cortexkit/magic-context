use std::ops::Deref;

use cortexkit_role_compaction::move_list;
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{closed, MoveRequest};
use crate::move_renumber::{HostMessage, Numbering, PartNumber};
use crate::route::Project;

/// A checked wire shape, with the rows the existing mover uses for numbering.
#[derive(Debug)]
pub struct MoveList {
    request: MoveRequest,
    sealed: Option<Sealed>,
}

#[derive(Debug)]
pub(super) struct Sealed {
    pub closed: closed::Closed,
    pub has_view: bool,
    pub checksum: String,
}

impl Deref for MoveList {
    type Target = MoveRequest;

    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

impl From<MoveRequest> for MoveList {
    fn from(request: MoveRequest) -> Self {
        Self {
            request,
            sealed: None,
        }
    }
}

impl MoveList {
    /// Say what the source chat may see (see
    /// [`MoveRequest::source_memories`]).
    pub(crate) fn with_source_memories(
        mut self,
        memories: Option<crate::memory_profile::MemoryContext>,
    ) -> Self {
        self.request.source_memories = memories;
        self
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self, String> {
        // Inspect the version before decoding messages: their shape differs
        // between versions. Then decode the common fields with the same rules.
        let probe: Probe = serde_json::from_slice(bytes).map_err(read_error)?;
        if !probe.is_closed() {
            return serde_json::from_slice::<MoveRequest>(bytes)
                .map(Into::into)
                .map_err(read_error);
        }
        // The version comes first: a newer list may have a form that this
        // reader can't decode, and the caller should hear that instead.
        let version = probe
            .list_version
            .as_ref()
            .and_then(Value::as_number)
            .filter(|number| number.is_i64() || number.is_u64())
            .ok_or("list_unreadable: closed history requires an integer list_version")?;
        if version.as_u64() != Some(move_list::LIST_VERSION) {
            return Err(format!(
                "list_version_unsupported: closed-history list version {version}"
            ));
        }
        let list: move_list::MoveList = serde_json::from_slice(bytes).map_err(read_error)?;
        move_list::check(&list).map_err(|error| error.to_string())?;
        let border = list.border().cloned();
        if border.as_ref().is_some_and(|border| border.mid.is_empty()) {
            return Err("list_unreadable: the border must name a numbered message".into());
        }
        let has_view = list.view.is_some();
        let closed = closed::Closed {
            border,
            view: list
                .view
                .unwrap_or_else(|| cortexkit_role_compaction::view::View::seal(0, Vec::new())),
            kept: list.messages,
        };
        let mut request = MoveRequest {
            session: list.session,
            preset: list.preset,
            project: list.project.map(|project| Project {
                id: project.id,
                root: project.root,
            }),
            model: list.model,
            context_window: list.context_window,
            output_reserve: list.output_reserve,
            rules: list.rules,
            newest: list.newest,
            now: list.now,
            messages: None,
            source_harness: Some(list.source_harness),
            source_session: Some(list.source_session),
            source_runner_entries: true,
            tag_floor: list.tag_floor,
            before_newest: None,
            source_memories: None,
        };
        if !request.changes_name() {
            return Err(
                "list_unreadable: closed history requires a move that changes the chat's name"
                    .into(),
            );
        }
        request.messages = Some(host_rows(&closed));
        request.tag_floor = Some(
            request.tag_floor.unwrap_or(0).max(
                closed
                    .border
                    .as_ref()
                    .map_or(0, |border| border.tag_checkpoint),
            ),
        );
        Ok(Self {
            request,
            sealed: Some(Sealed {
                closed,
                has_view,
                checksum: format!("closed:{:x}", Sha256::digest(bytes)),
            }),
        })
    }

    pub(super) fn sealed(&self) -> Option<&Sealed> {
        self.sealed.as_ref()
    }

    pub(crate) fn messages_checksum(&self) -> Option<String> {
        self.sealed
            .as_ref()
            .map(|sealed| sealed.checksum.clone())
            .or_else(|| self.messages.as_deref().map(Numbering::runner_checksum))
    }
}

#[derive(Deserialize)]
struct Probe {
    #[serde(default, deserialize_with = "present")]
    list_version: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    sealed_through: Option<IgnoredAny>,
    #[serde(default, deserialize_with = "present")]
    view: Option<IgnoredAny>,
    #[serde(default, deserialize_with = "present")]
    source_newest: Option<IgnoredAny>,
}

impl Probe {
    fn is_closed(&self) -> bool {
        self.list_version.is_some()
            || self.sealed_through.is_some()
            || self.view.is_some()
            || self.source_newest.is_some()
    }
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn read_error(error: serde_json::Error) -> String {
    format!("list_unreadable: {error}")
}

fn host_rows(closed: &closed::Closed) -> Vec<HostMessage> {
    let mut rows = Vec::new();
    let mut previous = None;
    for message in &closed.kept {
        let entry = &message.entry;
        let sources = closed::sources(message);
        let owner = sources.first();
        // A continuation extends its previous source row without creating
        // another numbered source. Merges still point at that source's first
        // numbered destination; the continued row has no source entry.
        let continued =
            owner.and_then(|owner| previous.filter(|(source, _)| *source == owner.ordinal));
        let destination = continued.map_or(entry.ordinal, |(_, first)| first);
        if let Some(owner) = owner {
            previous = Some((owner.ordinal, destination));
        }
        rows.push(HostMessage {
            mid: entry.mid.clone(),
            source_mid: owner
                .filter(|source| continued.is_none() && source.mid != entry.mid)
                .map(|source| source.mid.clone()),
            merged_into: None,
            entry: Some(entry.ordinal),
            source_entry: Some(
                owner
                    .filter(|_| continued.is_none())
                    .map(|source| source.ordinal),
            ),
            finished_summary: false,
            added: owner.is_none(),
            pi: None,
            numbers: entry
                .parts
                .iter()
                .enumerate()
                .filter_map(|(part, p)| p.tag.map(|number| PartNumber { part, number }))
                .collect(),
            parts: Vec::new(),
            source_parts: None,
        });
        for source in sources.iter().skip(1) {
            previous = Some((source.ordinal, destination));
            rows.push(HostMessage {
                mid: source.mid.clone(),
                source_mid: None,
                merged_into: Some(destination),
                entry: None,
                source_entry: Some(Some(source.ordinal)),
                finished_summary: false,
                added: false,
                pi: None,
                numbers: Vec::new(),
                parts: Vec::new(),
                source_parts: None,
            });
        }
    }
    rows
}
