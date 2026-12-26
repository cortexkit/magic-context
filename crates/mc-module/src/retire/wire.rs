//! Entorhinal's `agent.retired_chats`, read through the module's route to
//! Entorhinal and decoded strictly against the pinned samples
//! (`testdata/agent-retired-chats-v1`).
//!
//! The decoder accepts exactly the shape of the samples. A member this
//! build does not know, a member missing, `harness` or `session` set for a
//! chat never opened here or missing for one that was, a `role` other than
//! absent or `"delegated"`, or a refusal makes the page unreadable, and so
//! the whole read unknown: nothing is decided on part of a list.
//! `cortexkit-agent-identity` 0.1.7 has no typed request for this read, so
//! the shapes below are the module's own, pinned to the samples' bytes.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::listing::{read_pages, HeldBy, Listing, Page, RetiredChat, RetiredChats};
use super::rows::Role;
use crate::client::{EntorhinalRefusal, RunnerClient};

/// The method name.
pub(crate) const METHOD: &str = "agent.retired_chats";

/// How many chats one page asks for: Entorhinal's most (its default is 100).
pub(crate) const PAGE_LIMIT: u64 = 500;

/// How long one page may take.
const BUDGET: Duration = Duration::from_secs(5);

/// The request's parameters.
#[derive(Serialize)]
struct Params<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u64>,
}

/// The request for the page after `cursor`, `limit` chats at most.
pub(crate) fn request(cursor: Option<&str>, limit: Option<u64>) -> Vec<u8> {
    let request = cortexkit_agent_identity::Request::new(METHOD, Params { cursor, limit });
    serde_json::to_vec(&request).expect("a retired_chats request is JSON")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    chats: Vec<Chat>,
    next_cursor: Option<String>,
    caught_up: bool,
    // Required on the wire, but the decision uses two complete reads,
    // regardless of the incarnation each one reports.
    #[serde(rename = "incarnation")]
    _incarnation: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chat {
    retired_agent_id: String,
    agent_id: String,
    opened_here: bool,
    harness: Option<String>,
    session: Option<String>,
    ref_kind: String,
    #[serde(rename = "ref")]
    reference: String,
    #[serde(default)]
    role: Option<String>,
    also_held_by: Vec<Held>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Held {
    agent_id: String,
    harness: String,
}

/// Members a reply and a chat must carry, present even when null: serde
/// would read a missing optional member as null.
const REPLY_MEMBERS: &[&str] = &["chats", "next_cursor", "caught_up", "incarnation"];
const CHAT_MEMBERS: &[&str] = &[
    "retired_agent_id",
    "agent_id",
    "opened_here",
    "harness",
    "session",
    "ref_kind",
    "ref",
    "also_held_by",
];
/// A chat's one optional member.
const CHAT_OPTIONAL: &str = "role";
const HELD_MEMBERS: &[&str] = &["agent_id", "harness"];

/// How long a reported member path may be, in characters. The path names
/// where the member sits, never its value; a longer one is cut.
const PATH_MAX: usize = 200;

/// The first member of an answer this build does not know, as a path such
/// as `result.chats[3].new_member`: a member beside `result`, in the
/// result, in a chat, or in one of a chat's `also_held_by` entries. Only
/// the member's name and place are given, never its value.
fn unknown_member(outcome: &serde_json::Map<String, Value>) -> Option<String> {
    let unknown = |object: &serde_json::Map<String, Value>, known: &dyn Fn(&str) -> bool| {
        object
            .keys()
            .find(|member| !known(member))
            .map(|member| match member.as_str() {
                "" => "(empty)".to_owned(),
                named => named.to_owned(),
            })
    };
    let path = (|| {
        if let Some(member) = unknown(outcome, &|member| member == "result") {
            return Some(member);
        }
        let result = outcome.get("result")?.as_object()?;
        if let Some(member) = unknown(result, &|member| REPLY_MEMBERS.contains(&member)) {
            return Some(format!("result.{member}"));
        }
        for (n, chat) in result.get("chats")?.as_array()?.iter().enumerate() {
            let Some(chat) = chat.as_object() else {
                continue;
            };
            if let Some(member) = unknown(chat, &|member| {
                CHAT_MEMBERS.contains(&member) || member == CHAT_OPTIONAL
            }) {
                return Some(format!("result.chats[{n}].{member}"));
            }
            let held = chat.get("also_held_by").and_then(Value::as_array);
            for (m, entry) in held.into_iter().flatten().enumerate() {
                let Some(entry) = entry.as_object() else {
                    continue;
                };
                if let Some(member) = unknown(entry, &|member| HELD_MEMBERS.contains(&member)) {
                    return Some(format!("result.chats[{n}].also_held_by[{m}].{member}"));
                }
            }
        }
        None
    })()?;
    Some(path.chars().take(PATH_MAX).collect())
}

fn named(value: &str) -> bool {
    !value.trim().is_empty()
}

/// Decode one reply of `agent.retired_chats`: the page, or why it can't be
/// read.
pub(crate) fn decode_page(bytes: &[u8]) -> Result<Page, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "the answer is not JSON".to_owned())?;
    let Some(outcome) = value.as_object() else {
        return Err("the answer is not an object".into());
    };
    if let Some(code) = outcome.get("code") {
        return Err(format!("refused: {code}"));
    }
    // An unknown member anywhere makes the whole read unknown, not only the
    // chat that carries it: a newer Entorhinal may have added a member that
    // changes what an entry means. The path is reported, so a build that is
    // behind is noticed as such.
    if let Some(path) = unknown_member(outcome) {
        return Err(format!("{}{path}", super::listing::UNKNOWN_MEMBER));
    }
    let result = outcome
        .get("result")
        .and_then(Value::as_object)
        .ok_or("the answer has no result")?;
    if REPLY_MEMBERS
        .iter()
        .any(|member| !result.contains_key(*member))
    {
        return Err("the reply lacks a member".into());
    }
    for chat in result
        .get("chats")
        .and_then(Value::as_array)
        .ok_or("the reply's chats are not a list")?
    {
        let chat = chat.as_object().ok_or("a chat is not an object")?;
        if CHAT_MEMBERS
            .iter()
            .any(|member| !chat.contains_key(*member))
        {
            return Err("a chat lacks a member".into());
        }
        if let Some(role) = chat.get("role") {
            if role != "delegated" {
                return Err(format!("a chat's role is {role}"));
            }
        }
    }
    let reply: Reply = serde_json::from_value(Value::Object(result.clone()))
        .map_err(|error| format!("the reply does not decode: {error}"))?;
    let mut chats = Vec::with_capacity(reply.chats.len());
    for chat in reply.chats {
        let names_chat = match (&chat.harness, &chat.session) {
            (Some(harness), Some(session)) => named(harness) && named(session),
            _ => false,
        };
        let consistent = if chat.opened_here {
            names_chat
        } else {
            chat.harness.is_none() && chat.session.is_none() && chat.also_held_by.is_empty()
        };
        if !consistent
            || !named(&chat.retired_agent_id)
            || !named(&chat.agent_id)
            || !named(&chat.ref_kind)
            || !named(&chat.reference)
            || chat
                .also_held_by
                .iter()
                .any(|held| !named(&held.agent_id) || !named(&held.harness))
        {
            return Err("a chat does not hang together".into());
        }
        chats.push(RetiredChat {
            retired_agent_id: chat.retired_agent_id,
            agent_id: chat.agent_id,
            opened_here: chat.opened_here,
            harness: chat.harness,
            session: chat.session,
            ref_kind: chat.ref_kind,
            reference: chat.reference,
            role: chat.role.map(|_| Role::Delegated),
            also_held_by: chat
                .also_held_by
                .into_iter()
                .map(|held| HeldBy {
                    agent_id: held.agent_id,
                    harness: held.harness,
                })
                .collect(),
        });
    }
    Ok(Page {
        chats,
        next_cursor: reply.next_cursor,
        caught_up: reply.caught_up,
    })
}

/// What one call answered: the reply's bytes, a refusal, or nothing in time.
pub(crate) type Answer = Option<Result<Vec<u8>, EntorhinalRefusal>>;

/// The page an answer holds, or why there is none.
pub(crate) fn page_of(answer: Answer) -> Result<Page, String> {
    match answer {
        Some(Ok(bytes)) => decode_page(&bytes),
        Some(Err(refusal)) => Err(format!("refused: {} ({})", refusal.code, refusal.message)),
        None => Err("no answer in time".into()),
    }
}

/// [`RetiredChats`] over the module's route to Entorhinal's management
/// surface.
pub(crate) struct Entorhinal<C> {
    pub client: Arc<C>,
}

impl<C: RunnerClient + Send + Sync + 'static> RetiredChats for Entorhinal<C> {
    async fn read(&self) -> Listing {
        read_pages(|cursor| async move {
            // The read concerns no session of its own, so it is made under
            // the module's own identity for Entorhinal reads
            // (`lookup_identity`), as the agent-data lookups are.
            let identity = crate::agent_data::resolve::lookup_identity();
            let body = request(cursor.as_deref(), Some(PAGE_LIMIT));
            let answer = tokio::time::timeout(BUDGET, self.client.entorhinal_call(&identity, body))
                .await
                .ok()
                .flatten();
            page_of(answer)
        })
        .await
    }
}
