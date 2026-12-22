//! Reading a move list by reference. The runner that sealed the list
//! (Thalamus for the old chat, Model Runner for the new one) serves it in
//! pages over `harness_move.list_page` on that chat's own route. The pages
//! are put back together and checked against the length and SHA-256 the
//! caller named before anything is parsed. The whole is the same
//! `MoveRequest` JSON that `ck-mc move-in` reads on standard input for a
//! harness switch. Imports reuse the page protocol but decode their own lists.

use std::future::Future;

use base64::Engine;
use cortexkit_role_compaction::move_list;
use cortexkit_role_compaction::read::SessionRef;
use cortexkit_role_compaction::wire::Refusal;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Chat, ListRef};
use crate::client::{ClientError, RunnerClient};
use crate::move_in::MoveList;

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
/// How long one read of a list may take in all, whatever the runner does.
pub const READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
/// The most pages one read of a list asks for.
pub const PAGE_CEILING: usize = 4_096;
/// The longest base64 text a page of [`PAGE_LIMIT`] bytes can have.
const MAX_ENCODED_PAGE: usize = (PAGE_LIMIT as usize).div_ceil(3) * 4;

/// The runner does not let this module read the list.
pub const LIST_FORBIDDEN: &str = "list_forbidden";

/// The runner no longer has the list.
pub const LIST_GONE: &str = "list_gone";
/// The list's length or checksum differs from the request, or it names
/// other chats.
pub const LIST_MISMATCH: &str = "list_mismatch";
/// The list could not be read or is not a move list.
pub const LIST_UNREADABLE: &str = "list_unreadable";

/// One page as the runner answers it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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
/// One read ends after [`READ_DEADLINE`] and after [`PAGE_CEILING`] pages,
/// whatever the runner does; memory grows as pages arrive, the declared
/// length only caps it.
pub(crate) async fn read<C: RunnerClient>(
    client: &C,
    chat: &SessionRef,
    list: &ListRef,
) -> Result<Vec<u8>, Refusal> {
    read_with(chat, list, |request| {
        client.harness_move_list_page(chat, request)
    })
    .await
}

/// Read and verify pages independently of the route that serves them.
pub(crate) async fn read_with<F, Fut>(
    chat: &SessionRef,
    list: &ListRef,
    call_page: F,
) -> Result<Vec<u8>, Refusal>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, ClientError>>,
{
    if list.bytes > LIST_LIMIT {
        return Err(unreadable(
            format!(
                "The list is declared as {} bytes; this module reads lists of at most {LIST_LIMIT} bytes.",
                list.bytes
            ),
            None,
        ));
    }
    let bytes = tokio::time::timeout(READ_DEADLINE, read_pages(chat, list, call_page))
        .await
        .map_err(|_| {
            unreadable(
                format!(
                    "The runner {} did not serve all of list {} within {} seconds.",
                    chat.runner,
                    list.id,
                    READ_DEADLINE.as_secs()
                ),
                Some(json!({"cause": "deadline"})),
            )
        })??;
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

async fn read_pages<F, Fut>(
    chat: &SessionRef,
    list: &ListRef,
    mut call_page: F,
) -> Result<Vec<u8>, Refusal>
where
    F: FnMut(serde_json::Value) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, ClientError>>,
{
    let mut bytes = Vec::new();
    let mut offset = 0u64;
    for _ in 0..PAGE_CEILING {
        let request = json!({"list_id": list.id, "offset": offset, "limit": PAGE_LIMIT});
        let reply = call_page(request)
            .await
            .map_err(|error| runner_refusal(chat, list, offset, error.code.as_deref()))?;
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
        // Refused before it is decoded: base64 of a full page is at most
        // this long.
        if page.data_base64.len() > MAX_ENCODED_PAGE {
            return Err(unreadable(
                format!(
                    "The page at byte {offset} holds more than the {PAGE_LIMIT} bytes asked for."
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
        if bytes.len() as u64 + length > list.bytes {
            return Err(mismatch(format!(
                "The list is longer than the {} bytes the request names.",
                list.bytes
            )));
        }
        bytes.extend_from_slice(&data);
        match page.next_offset {
            None => return Ok(bytes),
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
    Err(unreadable(
        format!("List {} did not end within {PAGE_CEILING} pages.", list.id),
        Some(json!({"cause": "page_ceiling"})),
    ))
}

/// A runner's refusal of a page as this service's refusal (the codes of
/// `harness_move.list_page` in the compaction contract, W5.8): a list it no
/// longer has is gone; a refusal of this caller is forbidden; anything else
/// means the list could not be read. The runner's code is kept as the cause.
fn runner_refusal(chat: &SessionRef, list: &ListRef, offset: u64, code: Option<&str>) -> Refusal {
    match code {
        Some(RUNNER_LIST_GONE) => Refusal::new(
            LIST_GONE,
            format!("The runner {} no longer has list {}.", chat.runner, list.id),
            None,
        ),
        // A runner's "not this caller": `caller_forbidden` (Thalamus's
        // earlier recordings) and `compaction_not_permitted` (the compaction
        // contract's word, which both runners send now).
        Some(code @ ("caller_forbidden" | "compaction_not_permitted")) => Refusal::new(
            LIST_FORBIDDEN,
            format!(
                "The runner {} does not let this module read list {}.",
                chat.runner, list.id
            ),
            Some(json!({"cause": code})),
        ),
        // Closed: the list was asked of a runner that does not serve it;
        // repeating the same request cannot help.
        Some(code @ ("harness_move_served_by_destination" | "unknown_method")) => unreadable(
            format!(
                "The runner {} does not serve list {}; the request names the wrong runner for it, and repeating it will not help.",
                chat.runner, list.id
            ),
            Some(json!({"cause": code})),
        ),
        code => unreadable(
            format!(
                "The runner {} did not serve the page of list {} at byte {offset}.",
                chat.runner, list.id
            ),
            Some(json!({"cause": code.unwrap_or("no_answer")})),
        ),
    }
}

/// Parse checked list bytes as a move request and check that the list moves
/// exactly the call's `source` chat to its `destination` chat, under a new
/// name: this service makes only moves that change the chat's name, whose
/// stores the mover opens without any startup write.
pub(crate) fn parse(bytes: &[u8], source: &Chat, destination: &Chat) -> Result<MoveList, Refusal> {
    let request = MoveList::from_slice(bytes).map_err(|error| {
        let (code, detail) = error.split_once(": ").unwrap_or((LIST_UNREADABLE, &error));
        let code = [
            move_list::LIST_VERSION_UNSUPPORTED,
            move_list::SOURCE_INCOMPLETE,
            move_list::MESSAGE_ID_REPEATED,
        ]
        .into_iter()
        .find(|known| *known == code)
        .unwrap_or(LIST_UNREADABLE);
        Refusal::new(
            code,
            format!("The list is not a move request: {detail}"),
            None,
        )
    })?;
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
    if !request.changes_name() {
        return Err(unreadable(
            crate::move_in::RUNNER_ONLY_GUIDANCE,
            Some(json!({"cause": "name_kept"})),
        ));
    }
    Ok(request)
}

#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;
