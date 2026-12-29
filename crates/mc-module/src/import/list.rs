//! Sealed import lists share the harness-move page protocol, not the move request envelope.

use std::future::Future;

use cortexkit_role_compaction::read::SessionRef;
use serde::Deserialize;

use super::wire::{Destination, ListRef, Refusal};
use crate::client::ClientError;
use crate::harness_switch;
use crate::move_renumber::HostMessage;

/// The format of the runner serving the list. Select it with the page route,
/// not by inspecting the unchecked response.
#[derive(Clone, Copy, Debug)]
pub enum ListFormat {
    Thalamus,
    ModelRunner,
}

#[derive(Debug)]
pub struct ImportList {
    pub messages: Vec<HostMessage>,
    pub tag_floor: Option<u64>,
    pub newest: Option<ListNewest>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ListNewest {
    pub ordinal: u64,
    pub mid: String,
    /// Only Model Runner's cursor carries a digest.
    pub digest: Option<String>,
}

#[derive(Deserialize)]
struct Envelope<N> {
    messages: Vec<HostMessage>,
    tag_floor: Option<u64>,
    newest: Option<N>,
}

pub(crate) struct Boundary {
    pub parts_from: Option<String>,
    pub numbers_before: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThalamusNewest {
    entry: u64,
    mid: String,
}

#[derive(Deserialize)]
struct PersonalNewest {
    entry: u64,
    mid: String,
}

#[derive(Deserialize)]
struct PersonalEnvelope {
    messages: Vec<HostMessage>,
    tag_floor: Option<u64>,
    newest: Option<PersonalNewest>,
    parts_from: Option<String>,
    numbers_before: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelRunnerNewest {
    ordinal: u64,
    mid: String,
    digest: String,
}

fn checked<N>(
    envelope: Envelope<N>,
    cursor: impl FnOnce(N) -> ListNewest,
) -> Result<ImportList, Refusal> {
    if envelope.newest.is_none() && envelope.messages.iter().any(|row| row.entry.is_some()) {
        return Err(Refusal::ListUnreadable {
            message: "The sealed list has numbered messages but no newest cursor.".into(),
        });
    }
    if envelope
        .messages
        .iter()
        .any(|row| !row.numbers.is_empty() && row.parts.is_empty())
    {
        return Err(Refusal::ListUnreadable {
            message: "A numbered row in the sealed list has no kept-part descriptors.".into(),
        });
    }
    Ok(ImportList {
        messages: envelope.messages,
        tag_floor: envelope.tag_floor,
        newest: envelope.newest.map(cursor),
    })
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, Refusal> {
    serde_json::from_slice(bytes).map_err(|error| Refusal::ListUnreadable {
        message: format!("The sealed list is not an import list: {error}"),
    })
}

fn parse(bytes: &[u8], format: ListFormat) -> Result<ImportList, Refusal> {
    match format {
        ListFormat::Thalamus => checked(decode(bytes)?, |cursor: ThalamusNewest| ListNewest {
            ordinal: cursor.entry,
            mid: cursor.mid,
            digest: None,
        }),
        ListFormat::ModelRunner => {
            checked(decode(bytes)?, |cursor: ModelRunnerNewest| ListNewest {
                ordinal: cursor.ordinal,
                mid: cursor.mid,
                digest: Some(cursor.digest),
            })
        }
    }
}

pub(crate) fn parse_personal(bytes: &[u8]) -> Result<(ImportList, Boundary), Refusal> {
    let PersonalEnvelope {
        messages,
        tag_floor,
        newest,
        parts_from,
        numbers_before,
    } = decode(bytes)?;
    let list = checked(
        Envelope {
            messages,
            tag_floor,
            newest,
        },
        |cursor| ListNewest {
            ordinal: cursor.entry,
            mid: cursor.mid,
            digest: None,
        },
    )?;
    Ok((
        list,
        Boundary {
            parts_from,
            numbers_before,
        },
    ))
}

/// Fetch `harness_move.list_page` on the destination runner and verify the
/// sealed bytes before decoding any rows. The caller supplies the page call:
/// Thalamus serves import lists on management, Model Runner on the chat route.
pub async fn read<F, Fut>(
    destination: &Destination,
    list: &ListRef,
    format: ListFormat,
    call_page: F,
) -> Result<ImportList, Refusal>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, ClientError>>,
{
    let chat = SessionRef::new(
        destination.runner.clone(),
        destination.harness.clone(),
        destination.session.clone(),
    );
    let list = harness_switch::ListRef {
        id: list.id.clone(),
        bytes: list.bytes,
        sha256: list.sha256.clone(),
        messages: list.messages,
        served_by: harness_switch::ServedBy::Destination,
    };
    let bytes = harness_switch::list::read_with(&chat, &list, call_page)
        .await
        .map_err(|error| Refusal::ListUnreadable {
            message: error.message,
        })?;
    parse(&bytes, format)
}
