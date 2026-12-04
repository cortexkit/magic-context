//! Reading a move list by reference. The runner that sealed the list
//! (Thalamus for the old chat, Model Runner for the new one) serves it in
//! pages over `harness_move.list_page` on that chat's own route. The pages
//! are put back together and checked against the length and SHA-256 the
//! caller named before anything is parsed. The whole is the same
//! `MoveRequest` JSON that `ck-mc move-in` reads on standard input.

use base64::Engine;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::wire::Refusal;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Chat, ListRef};
use crate::client::RunnerClient;
use crate::move_in::MoveRequest;

/// The runner method that serves one page of a sealed move list.
pub const LIST_PAGE: &str = "harness_move.list_page";
/// The most bytes one page may carry, and what every request asks for.
pub const PAGE_LIMIT: u64 = 1_048_576;
/// The largest list this module reads. A 60,000-message chat's list is
/// about 10 MB; a declared size past this bound is refused before any page
/// is read, so a wrong size can't make the module hold an unbounded buffer.
pub const LIST_LIMIT: u64 = 128 * 1024 * 1024;
/// The runner's refusal for a list it no longer has.
pub const RUNNER_LIST_GONE: &str = "harness_move_list_gone";

/// The runner no longer has the list.
pub const LIST_GONE: &str = "list_gone";
/// The list's length or checksum differs from the request, or it names
/// other chats.
pub const LIST_MISMATCH: &str = "list_mismatch";
/// The list could not be read or is not a move list.
pub const LIST_UNREADABLE: &str = "list_unreadable";

/// One page as the runner answers it.
#[derive(Deserialize)]
struct Page {
    list_id: String,
    offset: u64,
    data_base64: String,
    /// `null` on the last page.
    next_offset: Option<u64>,
}

fn unreadable(message: impl Into<String>, detail: Option<serde_json::Value>) -> Refusal {
    Refusal::new(LIST_UNREADABLE, message, detail)
}

fn mismatch(message: impl Into<String>) -> Refusal {
    Refusal::new(LIST_MISMATCH, message, None)
}

/// Read the whole list from `chat`'s runner, page by page, and check its
/// length and SHA-256 against `list`. Pages may split the list at any byte.
pub(crate) async fn read<C: RunnerClient>(
    client: &C,
    chat: &SessionRef,
    list: &ListRef,
) -> Result<Vec<u8>, Refusal> {
    if list.bytes > LIST_LIMIT {
        return Err(unreadable(
            format!(
                "The list is declared as {} bytes; this module reads lists of at most {LIST_LIMIT} bytes.",
                list.bytes
            ),
            None,
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(list.bytes).unwrap_or(0));
    let mut offset = 0u64;
    loop {
        let request = json!({"list_id": list.id, "offset": offset, "limit": PAGE_LIMIT});
        let reply =
            client
                .harness_move_list_page(chat, request)
                .await
                .map_err(|error| match error.code.as_deref() {
                    Some(RUNNER_LIST_GONE) => Refusal::new(
                        LIST_GONE,
                        format!("The runner {} no longer has list {}.", chat.runner, list.id),
                        None,
                    ),
                    code => unreadable(
                        format!(
                            "The runner {} did not serve the page of list {} at byte {offset}.",
                            chat.runner, list.id
                        ),
                        Some(json!({"cause": code.unwrap_or("no_answer")})),
                    ),
                })?;
        let page: Page = serde_json::from_slice(&reply).map_err(|error| {
            unreadable(
                format!("The page at byte {offset} is not a list page: {error}"),
                None,
            )
        })?;
        if page.list_id != list.id || page.offset != offset {
            return Err(unreadable(
                format!(
                    "The runner answered another page than byte {offset} of the list asked for."
                ),
                None,
            ));
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(page.data_base64.as_bytes())
            .map_err(|_| unreadable(format!("The page at byte {offset} is not base64."), None))?;
        let length = data.len() as u64;
        if length > PAGE_LIMIT {
            return Err(unreadable(
                format!("The page at byte {offset} holds {length} bytes, more than the {PAGE_LIMIT} asked for."),
                None,
            ));
        }
        bytes.extend_from_slice(&data);
        if bytes.len() as u64 > list.bytes {
            return Err(mismatch(format!(
                "The list is longer than the {} bytes the request names.",
                list.bytes
            )));
        }
        match page.next_offset {
            None => break,
            // An empty page that promises more would never end.
            Some(next) if length > 0 && next == offset + length => offset = next,
            Some(next) => {
                return Err(unreadable(
                    format!("The page at byte {offset} names {next} as the next page, which does not follow it."),
                    None,
                ))
            }
        }
    }
    if bytes.len() as u64 != list.bytes {
        return Err(mismatch(format!(
            "The list holds {} bytes, not the {} the request names.",
            bytes.len(),
            list.bytes
        )));
    }
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if digest != list.sha256 {
        return Err(mismatch(
            "The list's SHA-256 differs from the one the request names.",
        ));
    }
    Ok(bytes)
}

/// Parse checked list bytes as a move request and check that the list moves
/// exactly the call's `source` chat to its `destination` chat.
pub(crate) fn parse(
    bytes: &[u8],
    source: &Chat,
    destination: &Chat,
) -> Result<MoveRequest, Refusal> {
    let request: MoveRequest = serde_json::from_slice(bytes)
        .map_err(|error| unreadable(format!("The list is not a move request: {error}"), None))?;
    if !request.source_runner_entries {
        return Err(unreadable(
            "The list is not a move between two runners' chats (source_runner_entries is not set).",
            None,
        ));
    }
    let from_harness = request
        .source_harness
        .as_deref()
        .unwrap_or(&request.session.harness);
    let from_session = request
        .source_session
        .as_deref()
        .unwrap_or(&request.session.session);
    if request.session != destination.session_ref()
        || from_harness != source.harness
        || from_session != source.session
    {
        return Err(mismatch(
            "The list moves other chats than the request's source and destination.",
        ));
    }
    Ok(request)
}

#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;
