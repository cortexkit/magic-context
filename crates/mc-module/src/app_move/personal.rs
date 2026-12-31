//! Read sealed, in-place chat lists on the runner's management surface.

use cortexkit_role_compaction::{read::SessionRef, wire::Refusal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_data::gate::import_holds::{ImportClaim, ImportGuard};
use crate::client::ClientError;
use crate::harness_switch::{self, list::LIST_PAGE};
use crate::import::list::{self, ImportList};
use crate::import::wire::Destination;

pub(super) const RUNNER: &str = "thalamus-harness";
pub(super) const CHAT_LIST: &str = "personal.chat_list";
pub(super) const CHAT_LIST_DROP: &str = "personal.chat_list_drop";

#[derive(Serialize)]
pub(super) struct Source<'a> {
    pub harness: &'a str,
    pub session: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<&'a str>,
}

#[derive(Serialize)]
struct Request<'a> {
    source: &'a Source<'a>,
    tag_floor: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    parts_from: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    known_version: Option<&'a str>,
}

#[derive(Deserialize)]
pub(super) struct Listed {
    harness: String,
    session: String,
    session_ref: String,
    pub folder: String,
    pub source_version: String,
    tag_floor: u64,
    pub tag_highest: u64,
    list: ListRef,
}

#[derive(Deserialize)]
struct ListRef {
    id: String,
    messages: u64,
    bytes: u64,
    sha256: String,
}

impl Listed {
    pub fn target(&self) -> Destination {
        Destination {
            runner: RUNNER.into(),
            harness: self.harness.clone(),
            session: self.session.clone(),
            session_ref: self.session_ref.clone(),
        }
    }

    pub fn list_id(&self) -> &str {
        &self.list.id
    }
}

pub(super) enum Answer {
    Unchanged,
    Listed(Listed),
}

#[async_trait::async_trait]
pub(super) trait Personal: Send + Sync {
    async fn personal(&self, method: &str, params: &Value) -> Result<Vec<u8>, ClientError>;

    fn hold(
        &self,
        _source: (String, String),
        _move_id: &str,
        _claim: ImportClaim,
    ) -> Result<Option<ImportGuard>, Refusal> {
        Ok(None)
    }

    fn installed(&self, _key: &SessionRef) {}

    fn removed(&self, _key: &SessionRef) {}

    #[cfg(test)]
    fn chat_checkpoint(&self, _stage: &str) -> Result<(), Refusal> {
        Ok(())
    }
}

#[derive(Deserialize)]
struct Reply<T> {
    result: T,
}

fn mismatch(message: impl Into<String>) -> Refusal {
    Refusal::new("list_mismatch", message, None)
}

/// A refusal that ends by itself, so the same call is worth another try.
/// `personal_chat_unavailable` belongs here: the runner says it about one
/// chat, but the reason is mostly another part that hasn't started yet.
pub(super) fn passes(code: &str) -> bool {
    matches!(
        code,
        "busy" | "not_ready" | "service_unavailable" | "transient" | "personal_chat_unavailable"
    )
}

/// A refusal that says that the app itself can't be moved yet, whichever chat
/// the call was about.
pub(super) fn whole_app(code: &str) -> bool {
    matches!(
        code,
        "personal_chats_off"
            | "personal_store_unavailable"
            | "personal_app_unsupported"
            | "personal_plugin_unavailable"
            | "unknown_method"
            | "unknown_op"
    )
}

fn runner_code(error: &ClientError) -> &str {
    match (error.refusal_message.as_deref(), error.code.as_deref()) {
        (Some(_), Some(code)) | (_, Some(code @ ("busy" | "not_ready"))) => code,
        _ => "service_unavailable",
    }
}

fn runner_error(error: ClientError) -> Refusal {
    let code = runner_code(&error).to_owned();
    Refusal::new(&code, error.message, error.detail)
}

pub(super) async fn request(
    runner: &dyn Personal,
    source: &Source<'_>,
    floor: u64,
    parts_from: Option<&str>,
    known_version: Option<&str>,
) -> Result<Answer, Refusal> {
    let request = serde_json::to_value(Request {
        source,
        tag_floor: floor,
        parts_from,
        known_version,
    })
    .map_err(super::internal)?;
    let reply = runner
        .personal(CHAT_LIST, &request)
        .await
        .map_err(runner_error)?;
    let Reply { result } = serde_json::from_slice::<Reply<Value>>(&reply)
        .map_err(|error| mismatch(format!("The chat list reply is invalid: {error}")))?;
    if let Some(unchanged) = result.get("unchanged") {
        return if unchanged.as_bool() == Some(true)
            && known_version.is_some()
            && result.get("source_version").and_then(Value::as_str) == known_version
            && result.get("list").is_none()
        {
            Ok(Answer::Unchanged)
        } else {
            Err(mismatch(
                "The chat list reported an unexpected unchanged version.",
            ))
        };
    }
    let listed: Listed = serde_json::from_value(result)
        .map_err(|error| mismatch(format!("The chat list reply is invalid: {error}")))?;
    if listed.harness != source.harness
        || listed.session.is_empty()
        || listed.session == source.session
        || listed.session_ref.is_empty()
        || listed.source_version.is_empty()
        || listed.list.id.is_empty()
        || listed.tag_floor != floor
        || listed.tag_highest < floor
        || listed.tag_highest > i64::MAX as u64
    {
        return Err(mismatch(
            "The chat list does not name this app or has an invalid tag checkpoint.",
        ));
    }
    Ok(Answer::Listed(listed))
}

pub(super) async fn read(
    runner: &dyn Personal,
    listed: &Listed,
    parts_from: Option<&str>,
) -> Result<(ImportList, Option<(usize, u64)>), Refusal> {
    let chat = SessionRef::new(RUNNER, &listed.harness, &listed.session);
    let list_ref = harness_switch::ListRef {
        id: listed.list.id.clone(),
        bytes: listed.list.bytes,
        sha256: listed.list.sha256.clone(),
        messages: listed.list.messages,
        served_by: harness_switch::ServedBy::Destination,
    };
    let bytes = harness_switch::list::read_with(&chat, &list_ref, |params| async move {
        let reply = runner
            .personal(LIST_PAGE, &params)
            .await
            .map_err(|mut error| {
                error.code = Some(runner_code(&error).to_owned());
                error
            })?;
        crate::transport::decode_list_page(&reply)
    })
    .await
    .map_err(|error| {
        let code = error
            .detail
            .as_ref()
            .and_then(|d| d.get("cause"))
            .and_then(Value::as_str);
        match code {
            Some(code) if passes(code) || whole_app(code) => {
                Refusal::new(code, error.message, None)
            }
            Some(code @ ("source_changed" | "already_open" | "not_in_app" | "unsupported")) => {
                Refusal::new(code, error.message, None)
            }
            _ => error,
        }
    })?;
    let (list, boundary) = list::parse_personal(&bytes)
        .map_err(|error| mismatch(format!("The sealed chat list cannot be decoded: {error:?}")))?;
    if list.messages.len() as u64 != listed.list.messages
        || list.tag_floor != Some(listed.tag_floor)
        || boundary.parts_from.as_deref() != parts_from
    {
        return Err(mismatch(
            "The sealed list does not match the chat list receipt or its parts boundary.",
        ));
    }
    let prefix = if let Some(mid) = parts_from {
        let rows = list
            .messages
            .iter()
            .position(|row| row.mid == mid || row.source_mid.as_deref() == Some(mid))
            .ok_or_else(|| mismatch("The parts boundary is missing from the list."))?;
        let checkpoint = boundary
            .numbers_before
            .filter(|&n| {
                n >= listed.tag_floor
                    && n <= listed.tag_highest
                    && (rows > 0 || n == listed.tag_floor)
            })
            .ok_or_else(|| mismatch("The omitted prefix has no valid tag checkpoint."))?;
        if list.messages[..rows].iter().any(|row| {
            !row.parts.is_empty()
                || !row.numbers.is_empty()
                || row.source_parts.is_some()
                || row.source_mid.is_some()
                || row.source_entry.is_some()
                || row.merged_into.is_some()
                || row.finished_summary
                || row.added
        }) {
            return Err(mismatch(
                "The partless prefix contains part descriptors or numbers.",
            ));
        }
        Some((rows, checkpoint))
    } else {
        None
    };
    Ok((list, prefix))
}

#[derive(Deserialize)]
pub(super) struct DropResult {
    pub dropped: Vec<String>,
    pub kept: Vec<Kept>,
}

#[derive(Deserialize)]
pub(super) struct Kept {
    pub session: String,
    reason: String,
}

pub(super) async fn drop_lists(
    runner: &dyn Personal,
    sessions: &[String],
) -> Result<DropResult, Refusal> {
    let reply = runner
        .personal(CHAT_LIST_DROP, &json!({"sessions": sessions}))
        .await
        .map_err(runner_error)?;
    let Reply { result } =
        serde_json::from_slice::<Reply<DropResult>>(&reply).map_err(super::internal)?;
    let reported: std::collections::BTreeSet<_> = result
        .dropped
        .iter()
        .chain(result.kept.iter().map(|k| &k.session))
        .collect();
    if reported.len() != result.dropped.len() + result.kept.len()
        || reported != sessions.iter().collect()
        || result.kept.iter().any(|k| k.reason != "already_open")
    {
        return Err(super::internal(
            "The runner's chat list release did not account for every chat.",
        ));
    }
    Ok(result)
}
