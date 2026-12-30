//! Lanes: the kinds of reduction a view can carry. Each lane names the parts
//! it wants gone; [`drop_ops`] turns those parts into edits, so every lane
//! drops a part the same way. A pass with permission to rebuild runs every
//! lane and publishes their edits as one view.
//!
//! The rules follow the TypeScript transform, which is the reference for
//! what Magic Context removes and when.

use std::collections::{BTreeMap, BTreeSet};

use cortexkit_role_compaction::part::{
    AttachmentItem, FileMedia, Part, PartBody, Seal, ToolPart, ToolStatus, Transport,
};
use cortexkit_role_compaction::read::{Entry, Role};
use cortexkit_role_compaction::view::{EditOp, View};
use serde_json::{json, Value};

use crate::index::Index;
use crate::injection::{self, Stripped};
use crate::neutral::{
    has_carried_host_frames, is_finished, is_known, is_unkept_notice,
    protects_from_automatic_reclaim, protects_from_explicit_drop,
};
use crate::spoken::is_person_facing;
use crate::tokens;

pub mod media;

/// A part, by message id and part id.
pub type PartKey = (String, String);

/// Among the newest this many tool calls, a dropped call with a small input
/// keeps its real arguments and only its result is replaced. Older calls are
/// removed whole. Models copy any synthetic argument they see into new calls,
/// so a call's arguments are either real or absent, never a stand-in.
pub const RECENT_TOOL_WINDOW: usize = 20;

/// The largest input, in UTF-8 bytes of its string values, that a recent
/// dropped call keeps.
pub const SMALL_INPUT_MAX_BYTES: u64 = 1024;

/// The text a dropped part becomes: one placeholder, a function of the tag
/// number alone, so it is byte-identical every time it is rendered.
pub fn placeholder(tag: u64) -> String {
    format!("[dropped §{tag}§]")
}

/// Bytes of every string value in a tool input, recursively. Keys, numbers,
/// booleans and nulls do not count, so the size does not depend on how a host
/// serializes JSON.
pub fn input_string_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64,
        Value::Array(items) => items.iter().map(input_string_bytes).sum(),
        Value::Object(fields) => fields.values().map(input_string_bytes).sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

/// What the latest view already changes, so lanes leave those parts alone
/// and keep the shape an earlier view gave them.
///
/// An edit either reduces a part for good (a drop, a placeholder, text in an
/// image's place) or only trims it and leaves the rest in place (stripped
/// injections, a tool result without its answered images). A trimmed part can
/// still be dropped later, as in the plugin, where such a part stays active;
/// the drop's edits then replace the trimming ones.
#[derive(Clone, Default)]
pub struct Edited {
    parts: BTreeSet<PartKey>,
    trimmed: BTreeSet<PartKey>,
    messages: BTreeSet<String>,
}

impl Edited {
    /// Earlier lanes have already reduced these parts in the view being built.
    pub fn including(&self, covered: &[PartKey]) -> Self {
        let mut edited = self.clone();
        edited.parts.extend(covered.iter().cloned());
        edited
    }

    /// What `view` changes, plus every message at or before `cut`, the
    /// ordinal a summary is about to cover.
    pub fn of(view: Option<&View>, index: &Index, cut: Option<u64>) -> Self {
        let mut edited = Self::default();
        let mut cut = cut;
        for edit in view.map(|view| view.edits.as_slice()).unwrap_or_default() {
            if let EditOp::Cut { through } = &edit.op {
                let ordinal = index
                    .entries()
                    .iter()
                    .find(|entry| &entry.mid == through)
                    .map(|entry| entry.ordinal);
                cut = cut.max(ordinal);
            }
        }
        if let Some(cut) = cut {
            edited.messages.extend(
                index
                    .entries()
                    .iter()
                    .take_while(|entry| entry.ordinal <= cut)
                    .map(|entry| entry.mid.clone()),
            );
        }
        for edit in view.map(|view| view.edits.as_slice()).unwrap_or_default() {
            match &edit.op {
                EditOp::Drop {
                    mid,
                    part: Some(part),
                } => {
                    edited.parts.insert((mid.clone(), part.clone()));
                }
                EditOp::Replace {
                    mid,
                    part,
                    field,
                    value,
                    ..
                } => {
                    let key = (mid.clone(), part.clone());
                    if reduces_for_good(index, &key, field, value) {
                        edited.parts.insert(key);
                    } else {
                        edited.trimmed.insert(key);
                    }
                }
                EditOp::Drop { mid, part: None } => {
                    edited.messages.insert(mid.clone());
                }
                // Inserts, the cut, and ops ck-mc never builds touch no part.
                _ => {}
            }
        }
        edited.trimmed.retain(|key| !edited.parts.contains(key));
        edited
    }

    /// The part is reduced for good, so no lane changes it again.
    pub fn covers(&self, mid: &str, part: &str) -> bool {
        let _timing = crate::notice_cost_timing::span("lanes.edited_covers");
        self.messages.contains(mid) || self.parts.contains(&(mid.to_owned(), part.to_owned()))
    }

    /// The view changes the part in any way, trimming included.
    pub fn touches(&self, mid: &str, part: &str) -> bool {
        self.covers(mid, part) || self.trimmed.contains(&(mid.to_owned(), part.to_owned()))
    }

    /// The highest tag number among the parts the view reduces for good,
    /// whole messages and the messages a cut covers included.
    pub fn watermark(&self, index: &Index) -> u64 {
        let parts = self
            .parts
            .iter()
            .filter_map(|(mid, part)| index.find(mid, part))
            .filter_map(|(_, part)| part.tag);
        let messages = index
            .entries()
            .iter()
            .filter(|entry| self.messages.contains(&entry.mid))
            .flat_map(|entry| crate::neutral::carried_parts(entry).filter_map(|part| part.tag));
        parts.chain(messages).max().unwrap_or(0)
    }
}

/// The highest tag number among the parts `ops` reduce for good.
pub fn ops_watermark(index: &Index, ops: &[EditOp]) -> u64 {
    ops.iter()
        .filter_map(|op| match op {
            EditOp::Drop {
                mid,
                part: Some(part),
            } => index.find(mid, part).and_then(|(_, part)| part.tag),
            EditOp::Replace {
                mid,
                part,
                field,
                value,
                ..
            } => {
                let key = (mid.clone(), part.clone());
                reduces_for_good(index, &key, field, value)
                    .then(|| index.find(mid, part).and_then(|(_, part)| part.tag))
                    .flatten()
            }
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Whether a replace reduces its part for good: a text or tool output
/// becoming the part's placeholder, or text in a file's place. Any other
/// replace only trims (a stripped injection, a result without its images) or
/// comes with such a placeholder (a dropped result's attachments, an edit
/// marker's shortened arguments).
fn reduces_for_good(index: &Index, key: &PartKey, field: &str, value: &Value) -> bool {
    let Some((_, part)) = index.find(&key.0, &key.1) else {
        return true;
    };
    match (&part.body, field) {
        (PartBody::File(_), "text") => true,
        (PartBody::Text { .. }, "text") | (PartBody::Tool(_), "output") => {
            part.tag.map(placeholder).as_deref() == value.as_str()
        }
        (PartBody::Tool(_), _) => false,
        _ => true,
    }
}

/// What lanes need to know about the session besides its index.
pub struct Context<'a> {
    pub index: &'a Index,
    pub edited: &'a Edited,
    /// Tool results each tool keeps, newest first: the newest `n` results of
    /// a tool named here are never dropped by any lane.
    pub protected_tools: &'a BTreeMap<String, u64>,
    /// The session's first message is its task and is never dropped.
    pub keep_first_message: bool,
    /// The ordinal of the runner's signed floor, when ck-mc holds that entry
    /// ([`stripped_by_floor`]).
    pub signed_floor: Option<u64>,
}

/// The runner already leaves bound parts at or before the signed floor out
/// of every request: the tool-set change that moved the floor invalidated
/// them. They neither count against the budget nor need a view edit. Like
/// the view library, the module treats host omissions separately from the
/// floor and includes both bound seals, regardless of part kind.
pub fn stripped_by_floor(floor: Option<u64>, entry: &Entry, part: &Part) -> bool {
    floor.is_some_and(|floor| entry.ordinal <= floor)
        && crate::neutral::carries_part(part)
        && crate::neutral::seal_binds_prefix(&part.seal)
}

/// How a lane wants a tool part dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// A recent call with a small input keeps its arguments and only its
    /// result is replaced; any other call goes with its result. Text becomes
    /// the placeholder, reasoning goes.
    Default,
    /// [`Shape::Default`] for a part the model named with `ctx_reduce`. The
    /// model's own request is not held back by `protected_tools`, which only
    /// protects against automatic lanes (the plugin's `pendingDropVeto`).
    Requested,
    /// The call goes with its result, however recent. Used where the call
    /// itself is redundant (a duplicate of a newer identical call).
    Whole,
    /// An edit superseded by a newer edit of the same file: the call stays,
    /// with its file path and only the start of each long diff argument, and
    /// its result is replaced.
    EditMarker,
    /// A text part loses its injected text ([`crate::injection`]) and keeps
    /// the rest; one that held nothing else becomes its placeholder.
    StripInjection,
}

/// The edits that drop `parts`, and which of them those edits cover. A part
/// requested twice keeps the shape of its first request. A part already
/// changed by the latest view counts as covered and gets no new edit. A part
/// that cannot go yet (a running tool call, a protected result) is left out
/// of both, so a queued drop of it waits.
pub fn drop_ops(context: &Context, parts: &[(PartKey, Shape)]) -> (Vec<EditOp>, Vec<PartKey>) {
    let index = context.index;
    let recent = index.newest_tool_tags(RECENT_TOOL_WINDOW);
    let protected = protected_tool_parts(index, context.protected_tools);
    let newest_mid = transcript_end_mid(index);
    let first_mid = crate::neutral::first_request_entry(index.entries()).map(|e| e.mid.as_str());
    let mut shapes: BTreeMap<&PartKey, Shape> = BTreeMap::new();
    for (key, shape) in parts {
        shapes.entry(key).or_insert(*shape);
    }
    let mut ops = Vec::new();
    let mut covered = Vec::new();
    for (key, shape) in shapes {
        let (mid, part_id) = key;
        let found = index.find(mid, part_id);
        if found.is_some_and(|(_, part)| !crate::neutral::carries_part(part)) {
            continue;
        }
        if found.is_some_and(|(entry, _)| match shape {
            Shape::Requested => protects_from_explicit_drop(entry),
            _ => protects_from_automatic_reclaim(entry),
        }) {
            continue;
        }
        if context.edited.covers(mid, part_id) {
            covered.push(key.clone());
            continue;
        }
        let Some((entry, part)) = found else {
            continue;
        };
        if context.keep_first_message && Some(entry.mid.as_str()) == first_mid {
            continue;
        }
        // A part kind, or an entry role, ck-mc doesn't know is carried
        // unchanged (compaction contract W1.5).
        if !is_known(entry, part) {
            continue;
        }
        let replace = |field: &str, value: Value| EditOp::Replace {
            mid: mid.clone(),
            part: part_id.clone(),
            field: field.into(),
            value,
            expect: part.digest.clone(),
        };
        let drop = || EditOp::Drop {
            mid: mid.clone(),
            part: Some(part_id.clone()),
        };
        // A sealed part (signed or encrypted) can be dropped but never
        // replaced (compaction contract PR5): it goes whole, or not at all.
        let sealed = !part.seal.is_none();
        // The message the request ends on keeps at least one part (compaction
        // contract rule PR6), or the request would end on an older message.
        // With a tool call, its last call staying is enough, and the tool
        // branch below keeps it. Without one, none of its parts is dropped
        // while it is the end; a text part may still become its placeholder.
        // A queued drop of such a part waits for a newer message.
        let final_turn_without_call = final_without_call(entry, newest_mid);
        match &part.body {
            PartBody::Text { .. } if sealed => match (part.tag, shape) {
                // Stripping an injection keeps the rest of the text, which
                // only a replacement could do.
                (Some(_), Shape::StripInjection) | (None, _) => continue,
                (Some(_), _) if final_turn_without_call => continue,
                (Some(_), _) => ops.push(drop()),
            },
            PartBody::Text { text } => match (part.tag, shape) {
                (Some(tag), Shape::StripInjection) => match injection::strip_part(tag, text) {
                    Some(Stripped::Empty) => ops.push(replace("text", json!(placeholder(tag)))),
                    Some(Stripped::Text(kept)) => ops.push(replace("text", json!(kept))),
                    None => continue,
                },
                (Some(tag), _) => ops.push(replace("text", json!(placeholder(tag)))),
                (None, _) => continue,
            },
            PartBody::Reasoning { .. } if final_turn_without_call => continue,
            PartBody::Reasoning { .. } => ops.push(drop()),
            PartBody::Tool(tool) => {
                if !is_finished(&tool.status)
                    || (shape != Shape::Requested && protected.contains(key))
                {
                    continue;
                }
                let Some(tag) = part.tag else {
                    continue;
                };
                let small_recent = small_recent_call(tool, tag, &recent);
                let ends = ends_transcript(entry, part, newest_mid);
                if sealed {
                    // Its output can't be replaced; removing the call that
                    // ends the transcript would end the request on it.
                    if ends {
                        continue;
                    }
                    ops.push(drop());
                    covered.push(key.clone());
                    continue;
                }
                let keep_call = match shape {
                    Shape::Default | Shape::Requested | Shape::StripInjection => {
                        ends || small_recent
                    }
                    Shape::Whole => ends,
                    Shape::EditMarker => true,
                };
                if !keep_call {
                    ops.push(drop());
                    covered.push(key.clone());
                    continue;
                }
                ops.push(replace("output", json!(placeholder(tag))));
                if !tool.attachments().is_empty() {
                    ops.push(replace("attachments", json!([])));
                }
                if shape == Shape::EditMarker {
                    if let Value::Object(arguments) = tool.input.parse() {
                        for (name, value) in arguments {
                            if let Some(marked) = edit_marker(&name, &value) {
                                ops.push(replace(&format!("input.{name}"), json!(marked)));
                            }
                        }
                    }
                }
            }
            PartBody::File(_) if shape == Shape::Requested => {
                if protects_from_automatic_reclaim(entry) {
                    continue;
                }
                if sealed {
                    if final_turn_without_call {
                        continue;
                    }
                    ops.push(drop());
                } else if let Some(tag) = part.tag {
                    ops.push(replace("text", json!(placeholder(tag))));
                } else {
                    continue;
                }
            }
            // The explicit keep selection removes unwanted files and known
            // opaque parts whole; an opaque part cannot be replaced.
            PartBody::File(_) | PartBody::Opaque(_)
                if shape == Shape::Whole && !final_turn_without_call =>
            {
                ops.push(drop())
            }
            // Other files, opaque parts and kinds ck-mc doesn't know: no lane
            // here edits them.
            _ => continue,
        }
        covered.push(key.clone());
    }
    (ops, covered)
}

/// The newest non-system entry with parts. A trailing turn-scoped system note
/// does not replace the user/tool turn that the provider still needs.
/// An entry
/// with no parts renders no message, and the transcript may end with several:
/// a step the runner has opened but not yet filled, or a dead step. Measured
/// from the very last entry instead, the call whose result really ends the
/// request loses its protection, and dropping it whole leaves the request
/// ending on an assistant message, which providers refuse.
fn transcript_end_mid(index: &Index) -> Option<&str> {
    index
        .entries()
        .iter()
        .rev()
        .find(|entry| crate::neutral::has_carried_parts(entry) && entry.role != Role::System)
        .map(|entry| entry.mid.as_str())
}

/// Whether a tool part's result ends the transcript: the last tool part of
/// the entry the request ends on ([`transcript_end_mid`]). Removing that call
/// whole would end the request on its message without the result, so it
/// stays a call; earlier calls of the same message may go whole.
fn ends_transcript(entry: &Entry, part: &Part, newest_mid: Option<&str>) -> bool {
    Some(entry.mid.as_str()) == newest_mid
        && crate::neutral::carried_parts(entry)
            .rev()
            .find(|candidate| matches!(candidate.body, PartBody::Tool(_)))
            .is_some_and(|last| last.id == part.id)
}

fn final_without_call(entry: &Entry, newest_mid: Option<&str>) -> bool {
    Some(entry.mid.as_str()) == newest_mid
        && !crate::neutral::carried_parts(entry).any(|part| matches!(part.body, PartBody::Tool(_)))
}

fn small_recent_call(tool: &ToolPart, tag: u64, recent: &[u64]) -> bool {
    recent.contains(&tag) && input_string_bytes(&tool.input.parse()) <= SMALL_INPUT_MAX_BYTES
}

/// The transcript facts that decide how much an agent's `ctx_reduce`
/// request could remove, for the reminder that suggests one.
pub(crate) struct StampRoom<'a> {
    newest_mid: Option<&'a str>,
    recent: Vec<u64>,
}

impl<'a> StampRoom<'a> {
    pub(crate) fn new(index: &'a Index) -> Self {
        Self {
            newest_mid: transcript_end_mid(index),
            recent: index.newest_tool_tags(RECENT_TOOL_WINDOW),
        }
    }

    pub(crate) fn tokens(&self, entry: &Entry, part: &Part, tag: u64, weight: u64) -> u64 {
        if !is_known(entry, part) {
            return 0;
        }
        let sealed = !part.seal.is_none();
        match &part.body {
            PartBody::Tool(tool) if is_finished(&tool.status) => {
                let ends = ends_transcript(entry, part, self.newest_mid);
                if sealed {
                    if ends {
                        0
                    } else {
                        weight
                    }
                } else if ends || small_recent_call(tool, tag, &self.recent) {
                    tokens::tool_result(part, tool)
                } else {
                    weight
                }
            }
            PartBody::Text { .. } | PartBody::File(_)
                if !sealed || !final_without_call(entry, self.newest_mid) =>
            {
                weight
            }
            _ => 0,
        }
    }
}

/// What dropping a tool part with [`Shape::Default`] wins back: its output
/// and attachments when the call stays (a recent small-input call, or one
/// that ends the transcript), the whole part when it goes. The plugin weighs
/// age-sweep and emergency candidates the same way (`reclaimableTokens`).
pub fn reclaimable_tokens(context: &Context, entry: &Entry, part: &Part) -> u64 {
    let PartBody::Tool(tool) = &part.body else {
        return tokens::part(part);
    };
    let newest_mid = transcript_end_mid(context.index);
    let small_recent = part.tag.is_some_and(|tag| {
        context
            .index
            .newest_tool_tags(RECENT_TOOL_WINDOW)
            .contains(&tag)
            && input_string_bytes(&tool.input.parse()) <= SMALL_INPUT_MAX_BYTES
    });
    if small_recent || ends_transcript(entry, part, newest_mid) {
        tokens::tool_result(part, tool)
    } else {
        tokens::part(part)
    }
}

/// Whether a part sits in the protected tail.
pub fn in_protected_tail(context: &Context, key: &PartKey, cutoff: Option<u64>) -> bool {
    context
        .index
        .find(&key.0, &key.1)
        .is_some_and(|(_, part)| in_tail(part, cutoff))
}

/// Diff arguments of an edit call longer than this keep only their start.
pub const EDIT_REGION_HINT_LEN: usize = 40;

/// What a shortened diff argument ends with. Also marks one as already
/// shortened.
const TRUNCATION_SENTINEL: &str = "...[truncated]";

/// The edit-marker form of one argument of an edit call: diff arguments
/// (`oldString`, `newString`, `content` and their snake-case forms) longer
/// than 40 UTF-16 code units keep their first 40, without splitting a
/// surrogate pair, plus a truncation sentinel. `None` for an argument that
/// stays as it is, which includes every file path.
pub fn edit_marker(name: &str, value: &Value) -> Option<String> {
    const DIFF_KEYS: [&str; 5] = [
        "oldString",
        "newString",
        "content",
        "old_string",
        "new_string",
    ];
    let Value::String(text) = value else {
        return None;
    };
    let units: Vec<u16> = text.encode_utf16().collect();
    if !DIFF_KEYS.contains(&name)
        || units.len() <= EDIT_REGION_HINT_LEN
        || text.ends_with(TRUNCATION_SENTINEL)
    {
        return None;
    }
    let mut end = EDIT_REGION_HINT_LEN;
    if (0xD800..=0xDBFF).contains(&units[end - 1]) {
        end -= 1;
    }
    Some(format!(
        "{}{TRUNCATION_SENTINEL}",
        String::from_utf16_lossy(&units[..end])
    ))
}

/// The newest results of each configured protected tool, plus all calls to
/// person-facing tools. Their inputs can be the agent's only reply text.
pub fn protected_tool_parts(index: &Index, counts: &BTreeMap<String, u64>) -> BTreeSet<PartKey> {
    let _timing = crate::notice_cost_timing::span("lanes.protected_tool_parts");
    let mut left: BTreeMap<String, u64> = counts.clone();
    let mut protected = BTreeSet::new();
    for entry in index.entries().iter().rev() {
        for part in crate::neutral::carried_parts(entry).rev() {
            let PartBody::Tool(tool) = &part.body else {
                continue;
            };
            if protects_tool(tool, &mut left) {
                protected.insert((entry.mid.clone(), part.id.clone()));
            }
        }
    }
    protected
}

fn protects_tool(tool: &ToolPart, left: &mut BTreeMap<String, u64>) -> bool {
    if is_person_facing(tool) {
        return true;
    }
    if let Some(count) = left
        .get_mut(&normalize_tool_name(&tool.name))
        .filter(|n| **n > 0)
    {
        *count -= 1;
        return true;
    }
    false
}

pub use crate::neutral::normalize_tool_name;

/// Whether an entry starts an actionable user turn: a person's message or
/// another agent's task instructions. Attribution does not make an instruction
/// a notice.
pub fn starts_user_turn(entry: &Entry) -> bool {
    entry.role == Role::User
        && entry.notice.is_none()
        && !has_carried_host_frames(entry)
        && crate::neutral::carried_authored_parts(entry).any(|part| match &part.body {
            PartBody::Text { text } => !text.trim().is_empty(),
            PartBody::File(_) => true,
            _ => false,
        })
}

/// Notices have a durable source outside the conversation, unlike the person's
/// own words. Only runner-marked user entries without a keep mark may lose
/// text to the pressure sweep; kept notices can carry the person's own words.
fn is_sweepable_notice(entry: &Entry) -> bool {
    entry.role == Role::User && is_unkept_notice(entry) && !has_carried_host_frames(entry)
}

/// Stop the pressure mark before a call whose result can still arrive. A
/// call from an interrupted older assistant message must not hold the mark.
pub fn pressure_bookmark(index: &Index) -> u64 {
    let entries = index.entries();
    let unfinished = entries
        .iter()
        .rposition(|entry| entry.role == Role::Assistant)
        .and_then(|at| {
            // Count only carried parts, including calls with no tag yet.
            crate::neutral::carried_parts(&entries[at])
                .position(
                    |part| matches!(&part.body, PartBody::Tool(tool) if !is_finished(&tool.status)),
                )
                .map(|count| (at, count))
        });
    let (entry_count, prefix) = unfinished.map_or((entries.len(), None), |(at, count)| {
        (
            at,
            Some(crate::neutral::carried_parts(&entries[at]).take(count)),
        )
    });
    entries[..entry_count]
        .iter()
        .flat_map(crate::neutral::carried_parts)
        .chain(prefix.into_iter().flatten())
        .filter_map(|part| part.tag)
        .max()
        .unwrap_or(0)
}

/// Drop unprotected tools and notice text that were already present at the
/// last pressure pass. Without notice marks, notice text can be the person's
/// own words and is never swept.
pub fn pressure_sweep(
    context: &Context,
    bookmark: u64,
    notice_keep: bool,
    cutoff: Option<u64>,
) -> Vec<(PartKey, Shape)> {
    if bookmark == 0 {
        return Vec::new();
    }
    let protected = protected_tool_parts(context.index, context.protected_tools);
    let mut parts = Vec::new();
    for entry in context
        .index
        .entries()
        .iter()
        .filter(|entry| !protects_from_automatic_reclaim(entry))
    {
        for part in crate::neutral::carried_parts(entry) {
            let Some(tag) = part.tag else {
                continue;
            };
            match &part.body {
                PartBody::Tool(_) => {}
                // A sealed part can only go whole, but a notice must keep its
                // placeholder. Keep sealed notice text rather than violate either rule.
                PartBody::Text { .. }
                    if notice_keep && is_sweepable_notice(entry) && part.seal.is_none() => {}
                _ => continue,
            }
            let key = (entry.mid.clone(), part.id.clone());
            if tag > bookmark
                || in_tail(part, cutoff)
                || if matches!(part.body, PartBody::Tool(_)) {
                    context.edited.covers(&entry.mid, &part.id)
                } else {
                    context.edited.touches(&entry.mid, &part.id)
                }
                || protected.contains(&key)
            {
                continue;
            }
            parts.push((key, Shape::Default));
        }
    }
    parts
}

/// Reasoning a step costs when nothing better is known: encrypted or signed
/// reasoning with no reported count and no visible text.
pub const UNKNOWN_REASONING_STEP_TOKENS: u64 = 1_000;

/// How much reasoning one assistant step produced, counting all of its
/// reasoning, with the step's own reported count first. The pass uses it to
/// hold back a rebuild right after heavy reasoning on models whose signed
/// thinking a rebuild would invalidate (`pass.rs`), so it measures how hard
/// the model just thought, not what sending the reasoning again costs.
pub fn step_reasoning_tokens(entry: &Entry) -> u64 {
    let reasoning: Vec<&Part> = crate::neutral::carried_parts(entry)
        .filter(|part| matches!(part.body, PartBody::Reasoning { .. }))
        .collect();
    if reasoning.is_empty() {
        return 0;
    }
    generated_cost(entry)
        .or_else(|| entry.reasoning_tokens.map(|counted| counted.count))
        .unwrap_or_else(|| visible_cost(&reasoning))
}

/// What one assistant entry's reasoning costs in the requests that send it
/// again, which is what clearing it frees: the runner's count (measured, or
/// its estimate), else the count the provider reported for the step, else
/// the visible text, else a fixed estimate for reasoning that has no visible
/// text. A runner count of zero stands: reasoning the provider doesn't send
/// again costs nothing.
pub(crate) fn reasoning_cost(entry: &Entry, reasoning: &[&Part]) -> u64 {
    reasoning_measure(entry, reasoning).0
}

/// Keep app attribution and clearing on the same replay-cost precedence.
pub fn reasoning_measure(entry: &Entry, reasoning: &[&Part]) -> (u64, &'static str) {
    if let Some(counted) = entry.reasoning_tokens {
        (counted.count, "runner")
    } else if let Some(reported) = generated_cost(entry) {
        (reported, "reported")
    } else {
        (visible_cost(reasoning), "estimate")
    }
}

/// The step's reported reasoning count, when the provider gave a non-zero one.
fn generated_cost(entry: &Entry) -> Option<u64> {
    entry
        .usage
        .and_then(|usage| usage.reasoning_tokens)
        .filter(|reported| *reported > 0)
}

/// An estimate from the reasoning's visible text, or a fixed amount for
/// reasoning with none.
fn visible_cost(reasoning: &[&Part]) -> u64 {
    let mut visible = 0;
    let mut opaque = false;
    for part in reasoning {
        if let PartBody::Reasoning { text_bytes, .. } = &part.body {
            visible += tokens::bytes(text_bytes.unwrap_or(0));
            opaque |= text_bytes.unwrap_or(0) == 0 && part.seal != Seal::None;
        }
    }
    if visible > 0 {
        visible
    } else if opaque {
        UNKNOWN_REASONING_STEP_TOKENS
    } else {
        0
    }
}

/// Reasoning clearing: keep the newest assistant entries whose reasoning fits
/// `budget`, and drop the reasoning of every older one. As in the plugin
/// (`reasoning-budget.ts`), some entries are charged first and never
/// cleared: the newest assistant, the newest one with reasoning, and, on an
/// Anthropic model, every assistant of the current turn. What goes is always
/// an oldest contiguous run. The signed-part rules allow omitting that run
/// even when a signature covers the earlier request. The caller must rule
/// out kept encrypted reasoning that requires the earlier request unchanged.
pub fn reasoning_over_budget(
    context: &Context,
    budget: u64,
    anthropic: bool,
) -> Vec<(PartKey, Shape)> {
    let assistants: Vec<(&Entry, Vec<&Part>)> = context
        .index
        .entries()
        .iter()
        .filter(|entry| {
            entry.role == Role::Assistant && !crate::neutral::is_absent_from_request(entry)
        })
        .map(|entry| {
            // Reasoning the runner strips under its signed floor is not sent,
            // so it neither counts against the budget nor needs a drop.
            let reasoning = crate::neutral::carried_parts(entry)
                .filter(|part| matches!(part.body, PartBody::Reasoning { .. }))
                .filter(|part| !context.edited.covers(&entry.mid, &part.id))
                .filter(|part| !stripped_by_floor(context.signed_floor, entry, part))
                .collect();
            (entry, reasoning)
        })
        .collect();
    if assistants.is_empty() {
        return Vec::new();
    }
    let entries = context.index.entries();
    // The first assistant that is exempt; every later one is too.
    let mut exempt_from = assistants.len() - 1;
    if let Some(latest) = assistants.iter().rposition(|(entry, _)| {
        crate::neutral::carried_parts(entry)
            .any(|part| matches!(part.body, PartBody::Reasoning { .. }))
    }) {
        exempt_from = exempt_from.min(latest);
    }
    if anthropic {
        if let Some(turn_start) =
            crate::pass::current_turn_start(entries).and_then(|at| entries.get(at))
        {
            let first = assistants.partition_point(|(entry, _)| entry.ordinal < turn_start.ordinal);
            exempt_from = exempt_from.min(first);
        }
    }
    let (older, exempt) = assistants.split_at(exempt_from);
    // An exempt step whose reasoning an earlier view already removed (a
    // signed-part companion drop, say) costs nothing, as in the plugin
    // (`alreadyRemoved`).
    let mut kept: u64 = exempt
        .iter()
        .filter(|(_, reasoning)| !reasoning.is_empty())
        .map(|(entry, reasoning)| reasoning_cost(entry, reasoning))
        .sum();
    let mut cut = None;
    for (position, (entry, reasoning)) in older.iter().enumerate().rev() {
        if reasoning.is_empty() {
            continue;
        }
        let cost = reasoning_cost(entry, reasoning);
        if kept + cost > budget {
            cut = Some(position);
            break;
        }
        kept += cost;
    }
    let Some(cut) = cut else {
        return Vec::new();
    };
    older[..=cut]
        .iter()
        .flat_map(|(entry, reasoning)| {
            reasoning
                .iter()
                .map(|part| ((entry.mid.clone(), part.id.clone()), Shape::Default))
        })
        .collect()
}

pub use crate::config::pass_settings::default_protected_tokens;

/// The protected tail, as the lowest protected tag number: walking tool
/// outputs newest first until they add up to `floor` tokens, and never fewer
/// than the newest three tool calls. Parts tagged at or above it are left
/// alone by the routine heuristics. `None` when the session has no tool
/// calls, which protects nothing.
pub fn protected_cutoff(context: &Context, floor: u64) -> Option<u64> {
    let _timing = crate::notice_cost_timing::span("lanes.protected_cutoff");
    let tools: Vec<(u64, u64)> = context
        .index
        .entries()
        .iter()
        .rev()
        .flat_map(|entry| crate::neutral::carried_parts(entry).rev())
        .filter_map(|part| match (&part.body, part.tag) {
            (PartBody::Tool(tool), Some(tag)) => Some((tag, tokens::tool_output(part, tool))),
            _ => None,
        })
        .collect();
    let mut mass = 0;
    let mut mass_cutoff = None;
    for (tag, tokens) in &tools {
        mass += tokens;
        mass_cutoff = Some(*tag);
        if mass >= floor {
            break;
        }
    }
    let newest_three = tools.iter().take(3).next_back().map(|(tag, _)| *tag);
    match (mass_cutoff, newest_three) {
        (Some(mass), Some(three)) => Some(mass.min(three)),
        (cutoff, three) => cutoff.or(three),
    }
}

fn in_tail(part: &Part, cutoff: Option<u64>) -> bool {
    match (part.tag, cutoff) {
        (Some(tag), Some(cutoff)) => tag >= cutoff,
        _ => false,
    }
}

/// Tool parts that cleanup lanes may consider, oldest first.
fn tool_parts<'a>(
    context: &'a Context,
) -> impl DoubleEndedIterator<Item = (&'a Entry, &'a Part, &'a ToolPart)> + 'a {
    context
        .index
        .entries()
        .iter()
        .filter(|entry| !protects_from_automatic_reclaim(entry))
        .flat_map(|entry| {
            crate::neutral::carried_parts(entry).filter_map(move |part| match &part.body {
                PartBody::Tool(tool) if !is_person_facing(tool) => Some((entry, part, tool)),
                _ => None,
            })
        })
}

/// Lookup tools whose identical repeated calls return the same thing.
const DEDUP_TOOLS: [&str; 9] = [
    "grep",
    "read",
    "glob",
    "ast_grep_search",
    "lsp_diagnostics",
    "lsp_symbols",
    "lsp_find_references",
    "lsp_goto_definition",
    "lsp_prepare_rename",
];

/// Duplicate lookups in one message go whole, except in the newest messages of
/// the protected tail.
pub fn duplicate_lookups(context: &Context, cutoff: Option<u64>) -> Vec<(PartKey, Shape)> {
    lookup_replacements(context, cutoff)
        .into_iter()
        .map(|(old, _)| (old, Shape::Whole))
        .collect()
}

/// Older lookup results and the later results that stand in for them. The
/// caller must keep these replacements out of subsequent cleanup lanes.
pub fn lookup_replacements(context: &Context, cutoff: Option<u64>) -> Vec<(PartKey, PartKey)> {
    #[derive(Default)]
    struct Latest<'a> {
        completed: Option<(u64, &'a ToolPart, &'a str)>,
        failed: Option<(u64, &'a ToolPart, &'a str)>,
    }
    let recent = recent_owner_messages(context);
    let mut newest = BTreeMap::<_, Latest<'_>>::new();
    let mut calls = Vec::new();
    for (entry, part, tool) in tool_parts(context) {
        let name = normalize_tool_name(&tool.name);
        let (true, Some(tag)) = (DEDUP_TOOLS.contains(&name.as_str()), part.tag) else {
            continue;
        };
        if !matches!(tool.status, ToolStatus::Completed | ToolStatus::Error)
            || context.edited.covers(&entry.mid, &part.id)
        {
            continue;
        }
        let key = (
            entry.mid.as_str(),
            tool.name.as_str(),
            tool.input.canonical_digest(),
        );
        let latest = newest.entry(key.clone()).or_default();
        let completed = tool.status == ToolStatus::Completed;
        let held = if completed {
            &mut latest.completed
        } else {
            &mut latest.failed
        };
        if held.is_none_or(|(newest, ..)| tag > newest) {
            *held = Some((tag, tool, part.id.as_str()));
        }
        if !in_tail(part, cutoff) || !recent.contains(entry.mid.as_str()) {
            calls.push((key, tag, part, tool));
        }
    }
    calls
        .into_iter()
        .filter_map(|(key, tag, part, tool)| {
            let latest = &newest[&key];
            // The later result of an equal call may lack the picture or the
            // file that this one brought.
            let later = |(newer, by, _): &(u64, &ToolPart, &str)| {
                *newer > tag && (tool.attachments().is_empty() || !by.attachments().is_empty())
            };
            let (.., replacement) = latest.completed.filter(later).or_else(|| {
                (tool.status != ToolStatus::Completed)
                    .then_some(latest.failed)
                    .flatten()
                    .filter(later)
            })?;
            Some((
                (key.0.to_owned(), part.id.clone()),
                (key.0.to_owned(), replacement.to_owned()),
            ))
        })
        .collect()
}

fn tool_path(tool: &ToolPart) -> Option<String> {
    ["filePath", "file_path", "path"].iter().find_map(|key| {
        tool.input
            .get(key)
            .and_then(|value| match value {
                Value::String(path) => Some(path),
                _ => None,
            })
            .filter(|path| !path.is_empty())
    })
}

const READ_LINE_LIMIT: u64 = 2_000;
// Stay below the hosts' read caps: about 50 KB, or 25,000 tokens in Claude Code.
const READ_WHOLE_RESULT_MAX_BYTES: u64 = 30_000;

fn read_lines(tool: &ToolPart) -> Option<(u64, u64)> {
    let number = |key| {
        let Some(value) = tool.input.get(key) else {
            return Some(None);
        };
        value.as_u64().filter(|&n| n > 0).map(Some)
    };
    let start = number("startLine")?.or(number("offset")?).unwrap_or(1);
    let end = match (number("endLine")?, number("limit")?) {
        (Some(end), _) => end,
        (None, limit) => start.checked_add(limit.unwrap_or(READ_LINE_LIMIT) - 1)?,
    };
    (start <= end).then_some((start, end))
}

#[derive(Default)]
struct ReadCoverage {
    requests: BTreeSet<(u64, u64)>,
    whole: BTreeMap<u64, u64>,
}

/// A visible repeat or an untruncated read of a covering range can replace an
/// older plain-text read. The compact transcript supplies sizes, not text.
pub fn superseded_reads(context: &Context, cutoff: Option<u64>) -> Vec<(PartKey, Shape)> {
    let mut paths: BTreeMap<String, ReadCoverage> = BTreeMap::new();
    let mut parts = Vec::new();
    for (entry, part, tool) in tool_parts(context).rev() {
        if tool.status != ToolStatus::Completed
            || normalize_tool_name(&tool.name) != "read"
            || context.edited.covers(&entry.mid, &part.id)
            || tool
                .attachments()
                .iter()
                .any(|attachment| matches!(attachment.item, AttachmentItem::File(_)))
        {
            continue;
        }
        let (Some(path), Some((start, end))) = (tool_path(tool), read_lines(tool)) else {
            continue;
        };
        let coverage = paths.entry(path).or_default();
        // Keep only maximal ranges. Their ends strictly increase with their
        // starts, so the last start <= this start is the only one to check.
        let covered_by_whole = coverage
            .whole
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &last_end)| last_end >= end);
        if (covered_by_whole || coverage.requests.contains(&(start, end))) && !in_tail(part, cutoff)
        {
            // A read this lane removes cannot stand in for another. In
            // particular, its exact retry may not have returned it whole.
            parts.push(((entry.mid.clone(), part.id.clone()), Shape::Whole));
            continue;
        }
        coverage.requests.insert((start, end));
        if !covered_by_whole
            && end - start < READ_LINE_LIMIT
            && tool
                .output_bytes
                .is_some_and(|bytes| bytes > 0 && bytes < READ_WHOLE_RESULT_MAX_BYTES)
        {
            while let Some((&later_start, _)) = coverage
                .whole
                .range(start..)
                .next()
                .filter(|&(_, &later_end)| later_end <= end)
            {
                coverage.whole.remove(&later_start);
            }
            coverage.whole.insert(start, end);
        }
    }
    parts
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum RetryTarget {
    Path(String),
    Lookup(cortexkit_role_compaction::Digest),
}

/// Only a runner-reported error followed by a completed call of the same
/// tool on the same target counts as a successful retry.
pub fn retried_failures(context: &Context, cutoff: Option<u64>) -> Vec<(PartKey, Shape)> {
    let mut successes = BTreeSet::new();
    let mut parts = Vec::new();
    for (entry, part, tool) in tool_parts(context).rev() {
        if !matches!(tool.status, ToolStatus::Completed | ToolStatus::Error)
            || context.edited.covers(&entry.mid, &part.id)
        {
            continue;
        }
        let name = normalize_tool_name(&tool.name);
        let target = match name.as_str() {
            "read" | "edit" | "write" => tool_path(tool).map(RetryTarget::Path),
            name if DEDUP_TOOLS.contains(&name) => {
                Some(RetryTarget::Lookup(tool.input.canonical_digest()))
            }
            _ => None,
        };
        let Some(target) = target else { continue };
        let key = (name, target);
        if tool.status == ToolStatus::Completed {
            successes.insert(key);
        } else if !in_tail(part, cutoff) && successes.contains(&key) {
            parts.push(((entry.mid.clone(), part.id.clone()), Shape::Whole));
        }
    }
    parts
}

/// Injected text: numbered text parts outside the protected tail that hold a
/// harness or plugin injection ([`crate::injection`]), in any message the
/// model sees, as in the plugin's heuristic cleanup.
pub fn injected_text(context: &Context, cutoff: Option<u64>) -> Vec<(PartKey, Shape)> {
    context
        .index
        .entries()
        .iter()
        // A notice is already a distinct instruction from the runner, not
        // injected framing inside a person's prompt. Keep it actionable.
        .filter(|entry| entry.notice.is_none() && !has_carried_host_frames(entry))
        .flat_map(|entry| crate::neutral::carried_parts(entry).map(move |part| (entry, part)))
        .filter(|(entry, part)| {
            !in_tail(part, cutoff) && !context.edited.touches(&entry.mid, &part.id)
        })
        .filter(|(_, part)| match (&part.body, part.tag) {
            (PartBody::Text { text }, Some(tag)) => injection::strip_part(tag, text).is_some(),
            _ => false,
        })
        .map(|(entry, part)| ((entry.mid.clone(), part.id.clone()), Shape::StripInjection))
        .collect()
}

/// How far each compressed text part is compressed, and with which word
/// rules, so a part only ever deepens and a change of `language` rewrites
/// every compressed part once.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CavemanState {
    /// Message id, part id and depth: 1 lite, 2 full, 3 ultra.
    pub depths: Vec<(String, String, u8)>,
    /// The word rules the compressed parts were written with.
    pub english_word_rules: Option<bool>,
}

impl CavemanState {
    fn depth(&self, key: &PartKey) -> u8 {
        self.depths
            .iter()
            .find(|(mid, part, _)| *mid == key.0 && *part == key.1)
            .map_or(0, |(_, _, depth)| *depth)
    }

    /// Forget parts the index no longer holds.
    pub fn retain_present(&mut self, index: &Index) {
        self.depths
            .retain(|(mid, part, _)| index.find(mid, part).is_some());
    }
}

/// The depth a text part should have by its place among the eligible parts,
/// oldest first: the oldest 20% ultra, the next 20% full, the next 20% lite,
/// the newest 40% untouched (`computeTargetDepth` in `caveman-cleanup.ts`).
pub fn caveman_target_depth(position: usize, total: usize) -> u8 {
    if total == 0 {
        return 0;
    }
    let fraction = position as f64 / total as f64;
    if fraction < 0.2 {
        3
    } else if fraction < 0.4 {
        2
    } else if fraction < 0.6 {
        1
    } else {
        0
    }
}

/// The caveman lane, as the plugin's `applyCavemanCleanup`: numbered text
/// parts outside the protected tail, not dropped, whose text is at least
/// `min_chars` bytes, are compressed by age ([`caveman_target_depth`]), only
/// ever deeper, always from their original text (after stripping injected
/// regions, as the plugin's stored source is). A compressed part keeps its
/// prefix and can still be dropped. When the word rules changed, every
/// compressed part is rewritten at its depth.
///
/// Returns each part's new text and the state to keep once the view is
/// taken. A part whose compressed text equals what it already shows gets its
/// depth and no text.
pub fn caveman(
    context: &Context,
    settings: &crate::pass::Caveman,
    state: &CavemanState,
    cutoff: Option<u64>,
    skip: &[PartKey],
) -> (Vec<(PartKey, String)>, CavemanState) {
    let rewrite_all = state
        .english_word_rules
        .is_some_and(|english| english != settings.english_word_rules);
    let mut eligible: Vec<(u64, PartKey, &str, std::borrow::Cow<'_, str>)> = context
        .index
        .entries()
        .iter()
        .filter(|entry| entry.role != Role::System && !protects_from_automatic_reclaim(entry))
        .flat_map(|entry| crate::neutral::carried_parts(entry).map(move |part| (entry, part)))
        .filter_map(|(entry, part)| {
            let (PartBody::Text { text }, Some(tag)) = (&part.body, part.tag) else {
                return None;
            };
            let key = (entry.mid.clone(), part.id.clone());
            // A role or part kind ck-mc doesn't know is carried unchanged
            // (compaction contract W1.5), as in every other lane. A signed or
            // encrypted text (Gemini signs answers) can only go whole (PR5).
            if !is_known(entry, part)
                || !part.seal.is_none()
                || in_tail(part, cutoff)
                || context.edited.covers(&entry.mid, &part.id)
                || skip.contains(&key)
            {
                return None;
            }
            let source = injection::stripped_source(tag, text)
                .map(std::borrow::Cow::Owned)
                .unwrap_or_else(|| std::borrow::Cow::Borrowed(text.as_str()));
            (source.len() as u64 >= settings.min_chars).then_some((tag, key, text.as_str(), source))
        })
        .collect();
    eligible.sort_by_key(|(tag, ..)| *tag);
    let total = eligible.len();
    let mut next = CavemanState {
        depths: Vec::new(),
        english_word_rules: Some(settings.english_word_rules),
    };
    let mut texts = Vec::new();
    for (position, (tag, key, text, source)) in eligible.into_iter().enumerate() {
        let current = state.depth(&key);
        let target = caveman_target_depth(position, total);
        let depth = if target > current {
            target
        } else if current > 0 && rewrite_all {
            current
        } else {
            if current > 0 {
                next.depths.push((key.0, key.1, current));
            }
            continue;
        };
        let level = match depth {
            1 => crate::caveman::CavemanLevel::Lite,
            2 => crate::caveman::CavemanLevel::Full,
            _ => crate::caveman::CavemanLevel::Ultra,
        };
        let compressed = crate::caveman::compress_with(&source, level, settings.english_word_rules);
        if compressed.is_empty() {
            if current > 0 {
                next.depths.push((key.0, key.1, current));
            }
            continue;
        }
        let shown = format!("§{tag}§ {compressed}");
        if shown != format!("§{tag}§ {text}") {
            texts.push((key.clone(), shown));
        }
        next.depths.push((key.0, key.1, depth));
    }
    (texts, next)
}

/// The text an answered image becomes.
pub const IMAGE_STRIPPED: &str = "[image stripped]";

/// Whether a file's bytes go with every request. `reference` only says that
/// somebody else keeps them: Model Runner stores its files that way and still
/// sends each one's bytes in the request.
pub(crate) fn is_sent_with_request(media: &FileMedia) -> bool {
    matches!(media.transport, Transport::Inline | Transport::Reference)
}

/// An image whose bytes go with every request, as the plugin counts one
/// (`isProcessedImagePart`): its data URL is longer than 200 characters.
pub fn is_sent_image(media: &FileMedia) -> bool {
    let data_url_prefix = ("data:;base64,".len() + media.mime.len()) as u64;
    media.mime.starts_with("image/")
        && is_sent_with_request(media)
        && media
            .size
            .is_none_or(|bytes| bytes.div_ceil(3) * 4 + data_url_prefix > 200)
}

fn image_attachments(tool: &ToolPart) -> usize {
    tool.attachments()
        .iter()
        .filter(|attachment| matches!(&attachment.item, AttachmentItem::File(media) if is_sent_image(media)))
        .count()
}

/// Finished tool results with an image attachment that no view has
/// changed yet: the answered-images lane rewrites their output, so it needs
/// their output text, which the index does not hold.
pub fn image_results(index: &Index, edited: &Edited) -> Vec<PartKey> {
    attachment_results(index, edited, false)
}

pub fn attachment_results(index: &Index, edited: &Edited, documents: bool) -> Vec<PartKey> {
    index
        .entries()
        .iter()
        .flat_map(|entry| crate::neutral::carried_parts(entry).map(move |part| (entry, part)))
        .filter(|(entry, part)| match &part.body {
            PartBody::Tool(tool) => {
                (tool.status == ToolStatus::Completed || (documents && is_finished(&tool.status)))
                    && !tool.provider_executed
                    && !is_person_facing(tool)
                    && part.seal == Seal::None
                    && (!documents || media::can_replace_output(tool))
                    && (image_attachments(tool) > 0
                        || (documents
                            && tool.attachments().iter().any(|attachment| {
                                matches!(&attachment.item, AttachmentItem::File(file)
                                if media::is_sent_document(file))
                            })))
                    && (if documents {
                        !edited.covers(&entry.mid, &part.id)
                    } else {
                        !edited.touches(&entry.mid, &part.id)
                    })
            }
            _ => false,
        })
        .map(|(entry, part)| (entry.mid.clone(), part.id.clone()))
        .collect()
}

/// What the answered-images lane goes by.
pub struct Images<'a> {
    /// The output text of the tool results [`image_results`] names, as far
    /// as ck-mc has read it. A result whose text is missing waits.
    pub outputs: &'a BTreeMap<PartKey, cortexkit_role_compaction::Text>,
    /// The highest tag number any view or this pass reduces for good.
    pub watermark: u64,
    pub cutoff: Option<u64>,
    /// A request that would not fit: the protected tail yields.
    pub over_limit: bool,
    /// Parts this pass already changes.
    pub skip: &'a [PartKey],
}

/// Answered images, as in the plugin (`stripProcessedImages` with
/// `createProcessedImageEligibility`): an image sent with the request in a person's message
/// or a tool result goes once a later assistant message has answered it and
/// content at least as new as its message has been dropped (its message's
/// highest tag, or the next tagged message's, is at or below the watermark),
/// outside the protected tail. An image in a person's message becomes
/// `[image stripped]`. A tool result keeps its text and other attachments,
/// with one `[image stripped]` line per removed image. Protected tool results
/// and the first message of a session that keeps it stay.
pub fn answered_images(context: &Context, images: &Images) -> (Vec<EditOp>, Vec<PartKey>) {
    let entries = context.index.entries();
    if images.watermark == 0 {
        return (Vec::new(), Vec::new());
    }
    let protected = protected_tool_parts(context.index, context.protected_tools);
    let first_mid = crate::neutral::first_request_entry(entries).map(|entry| entry.mid.as_str());
    // Each message's age: its own highest tag, or the next tagged message's.
    let mut ages = vec![None; entries.len()];
    let mut next = None;
    for (position, entry) in entries.iter().enumerate().rev() {
        if let Some(own) = crate::neutral::carried_parts(entry)
            .filter_map(|part| part.tag)
            .max()
        {
            next = Some(own);
        }
        ages[position] = next;
    }
    let mut answered = false;
    let mut ops = Vec::new();
    let mut changed = Vec::new();
    for (position, entry) in entries.iter().enumerate().rev() {
        let was_answered = answered;
        if entry.role == Role::Assistant && !crate::neutral::is_absent_from_request(entry) {
            answered = true;
        }
        let Some(age) = ages[position] else {
            continue;
        };
        let eligible = was_answered
            && age <= images.watermark
            && (images.over_limit || images.cutoff.is_none_or(|cutoff| age < cutoff))
            && !(context.keep_first_message && Some(entry.mid.as_str()) == first_mid);
        if !eligible
            || protects_from_automatic_reclaim(entry)
            || !matches!(entry.role, Role::User | Role::Assistant)
        {
            continue;
        }
        for part in crate::neutral::carried_parts(entry) {
            let key = (entry.mid.clone(), part.id.clone());
            if part.seal != Seal::None
                || context.edited.touches(&entry.mid, &part.id)
                || images.skip.contains(&key)
            {
                continue;
            }
            match &part.body {
                PartBody::File(media) if entry.role == Role::User && is_sent_image(media) => {
                    ops.push(media::strip_file(entry, part, IMAGE_STRIPPED));
                    changed.push(key);
                }
                PartBody::Tool(tool)
                    if entry.role == Role::Assistant
                        && tool.status == ToolStatus::Completed
                        && !tool.provider_executed
                        && !protected.contains(&key) =>
                {
                    let removed = image_attachments(tool);
                    let (Some(tag), Some(output), true) =
                        (part.tag, images.outputs.get(&key), removed > 0)
                    else {
                        continue;
                    };
                    let kept: Vec<&str> = tool
                        .attachments()
                        .iter()
                        .filter(|attachment| !matches!(&attachment.item, AttachmentItem::File(media) if is_sent_image(media)))
                        .map(|attachment| attachment.id.as_str())
                        .collect();
                    ops.extend(media::strip_attachments(
                        entry,
                        part,
                        media::Output::Original {
                            tag,
                            text: output.as_str(),
                        },
                        kept,
                        std::iter::repeat_n(IMAGE_STRIPPED, removed),
                    ));
                    changed.push(key);
                }
                _ => {}
            }
        }
    }
    (ops, changed)
}

/// The newest messages that own tagged parts: tool calls among them may still
/// guide what the model does next, so supersession leaves them alone.
pub const SUPERSESSION_RECENT_MESSAGE_WINDOW: usize = 20;

fn recent_owner_messages<'a>(context: &'a Context) -> BTreeSet<&'a str> {
    context
        .index
        .entries()
        .iter()
        .rev()
        .filter(|entry| crate::neutral::carried_parts(entry).any(|part| part.tag.is_some()))
        .take(SUPERSESSION_RECENT_MESSAGE_WINDOW)
        .map(|entry| entry.mid.as_str())
        .collect()
}

/// Spent control-plane outputs: results that are worthless once the call
/// ran (`todowrite`, `ctx_reduce`, `bash_status`, `bash_kill`, and `ctx_note`
/// reads and dismissals), whatever their age, outside the newest 20 owning
/// messages. The protected tail keeps what the model may still need, so it
/// doesn't hold these back.
pub fn spent_control_plane(context: &Context) -> Vec<(PartKey, Shape)> {
    let recent = recent_owner_messages(context);
    tool_parts(context)
        .filter(|(entry, _, tool)| {
            let spent = match normalize_tool_name(&tool.name).as_str() {
                "todowrite" | "ctx_reduce" | "bash_status" | "bash_kill" => true,
                // Writes and updates carry intent; only reads and dismissals
                // are spent. An unreadable action is not spent.
                "ctx_note" => matches!(
                    tool.input.get("action").as_ref().and_then(Value::as_str),
                    Some("read" | "dismiss")
                ),
                _ => false,
            };
            spent && !recent.contains(entry.mid.as_str())
        })
        .map(|(entry, part, _)| ((entry.mid.clone(), part.id.clone()), Shape::Default))
        .collect()
}

/// Superseded edits: among `edit` and `write` calls on the same file, the
/// newest successful one stays whole. A failed edit cannot supersede a
/// successful one. An older edit becomes a marker once it is at or
/// below the pressure sweep's bookmark (it survived an earlier pressure pass),
/// outside the newest 20 owning messages, also inside the protected tail. A
/// call without a readable file path is never superseded.
/// This can land on any rebuild: the newer edit, not the age of the old one,
/// is what makes the older result obsolete.
pub fn superseded_edits(context: &Context, bookmark: u64) -> Vec<(PartKey, Shape)> {
    let recent = recent_owner_messages(context);
    let mut seen_files = BTreeMap::<String, bool>::new();
    let mut parts = Vec::new();
    let edits: Vec<_> = tool_parts(context)
        .filter(|(_, _, tool)| matches!(normalize_tool_name(&tool.name).as_str(), "edit" | "write"))
        .collect();
    for (entry, part, tool) in edits.into_iter().rev() {
        // An edit an earlier view dropped is gone from the model's view, so
        // it does not make an older edit of the same file superseded.
        if !matches!(tool.status, ToolStatus::Completed | ToolStatus::Error)
            || context.edited.covers(&entry.mid, &part.id)
        {
            continue;
        }
        let Some(path) = tool_path(tool) else {
            continue;
        };
        let completed = tool.status == ToolStatus::Completed;
        if seen_files
            .get(&path)
            .is_some_and(|later_completed| *later_completed || !completed)
            && part.tag.is_some_and(|tag| tag <= bookmark)
            && !recent.contains(entry.mid.as_str())
        {
            parts.push(((entry.mid.clone(), part.id.clone()), Shape::EditMarker));
        } else {
            *seen_files.entry(path).or_default() |= completed;
        }
    }
    parts
}

/// The emergency drop reclaims down to the fixed part of the prompt plus
/// this share of the room up to the ceiling.
pub const EMERGENCY_TARGET_FRACTION: f64 = 0.3;

/// The newest share of read-type and edit-type outputs the emergency drop
/// keeps as continuation context, below the runner's limit.
pub const EMERGENCY_TIER_RESERVE: f64 = 0.2;

/// The emergency drop does nothing for less than this, unless the pass
/// rewrites anyway: a rewrite of the whole cached prefix is not worth it.
pub const EMERGENCY_MIN_TOKENS: u64 = 2_000;

/// How the emergency drop orders tools: tier 3 goes first, tier 1 last.
pub fn emergency_tier(name: &str) -> u8 {
    match normalize_tool_name(name).as_str() {
        "read" | "todowrite" | "task" | "aft_outline" | "aft_zoom" => 1,
        "edit" | "write" | "apply_patch" | "grep" | "glob" | "aft_search" => 2,
        _ => 3,
    }
}

/// What the emergency drop knows about the pass.
pub struct Emergency {
    /// The newest reported prompt, before pending note growth is added.
    pub prompt_tokens: u64,
    /// A ride's next-request estimate already includes pending notes.
    pub request_tokens: Option<u64>,
    pub notes: crate::prompt_notes::Notes,
    /// The usable window times the execute threshold.
    pub ceiling_tokens: u64,
    /// The usable window itself, for a refused request whose fixed cost
    /// already reaches the execute ceiling.
    pub usable_tokens: u64,
    /// The runner said the next request would not fit: the protected tail and
    /// the tier reserve yield, and dropped calls go whole. Protected tools
    /// still stay.
    pub over_limit: bool,
    /// Another lane already rewrites the prompt on this pass, so even a small
    /// reclaim is worth taking.
    pub priced: bool,
    /// Content removed from the request the size above measured by queued
    /// reductions and a changed history cut, net of the replacement head's cost.
    pub removed_tokens: u64,
}

/// A locally sized request with its fixed cost measured separately.
#[derive(Clone, Copy)]
pub struct SizedRequest {
    pub prompt_tokens: u64,
    pub fixed_tokens: u64,
}

/// The tiered emergency drop, from the force band on: tool outputs go,
/// tier 3 first, oldest first within a tier, until the prompt is down to the
/// fixed part plus 30% of the room up to the ceiling. The fixed part is what
/// the prompt holds besides the transcript (system prompt, tools), measured as
/// the reported prompt minus the estimate of the transcript that prompt held,
/// adjusted for pending note growth. Transcript newer than the report only adds
/// to the prompt. A ride's next-request estimate already includes that growth.
pub fn emergency_drop(
    context: &Context,
    cutoff: Option<u64>,
    emergency: &Emergency,
    failed_parts: &BTreeSet<PartKey>,
) -> Vec<(PartKey, Shape)> {
    emergency_drop_excluding(context, cutoff, emergency, None, |entry, part| {
        !failed_parts.is_empty() && failed_parts.contains(&(entry.mid.clone(), part.id.clone()))
    })
}

pub fn emergency_drop_excluding(
    context: &Context,
    cutoff: Option<u64>,
    emergency: &Emergency,
    known_request: Option<SizedRequest>,
    excluded: impl Fn(&Entry, &Part) -> bool,
) -> Vec<(PartKey, Shape)> {
    if (known_request.is_none()
        && emergency.prompt_tokens == 0
        && emergency.request_tokens.unwrap_or(0) == 0)
        || (!emergency.over_limit && emergency.ceiling_tokens == 0)
    {
        return Vec::new();
    }
    let (prompt, fixed) = match known_request {
        // The estimate already separates fixed costs from transcript costs.
        // A residual against the lane's uncovered parts would mistake retained
        // placeholders and replacements for overhead.
        Some(count) => (count.prompt_tokens as f64, count.fixed_tokens as f64),
        None => emergency_reported_cost(context, emergency),
    };
    let mut ceiling = emergency.ceiling_tokens as f64;
    let fit_target = emergency.over_limit && fixed >= ceiling;
    if emergency.over_limit {
        if fixed >= emergency.usable_tokens.saturating_sub(EMERGENCY_MIN_TOKENS) as f64 {
            // Even dropping the whole indexed transcript would leave less
            // than the safety margin for estimation error.
            return Vec::new();
        }
        if fit_target {
            ceiling = emergency.usable_tokens as f64;
        }
    }
    if fixed > ceiling {
        // Dropping tool output cannot reach the target.
        return Vec::new();
    }
    let target = fixed + EMERGENCY_TARGET_FRACTION * (ceiling - fixed);
    let reclaim = (prompt - target).round();
    if reclaim <= 0.0 || (!fit_target && reclaim <= EMERGENCY_MIN_TOKENS as f64) {
        return Vec::new();
    }
    let protected = protected_tool_parts(context.index, context.protected_tools);
    // The tier reserve includes every output that could go, even in the
    // protected tail. A part the model chose to keep or that already caused
    // a refusal counts toward neither reserve nor reclaim.
    let droppable: Vec<(&Entry, &Part, u8)> = tool_parts(context)
        .filter(|(entry, part, tool)| {
            is_finished(&tool.status)
                && part.tag.is_some()
                && !context.edited.covers(&entry.mid, &part.id)
                && !excluded(entry, part)
        })
        .map(|(entry, part, tool)| (entry, part, emergency_tier(&tool.name)))
        .collect();
    let mut reserved = BTreeSet::new();
    if !emergency.over_limit {
        for tier in [1, 2] {
            let newest: Vec<u64> = droppable
                .iter()
                .rev()
                .filter(|(_, _, candidate)| *candidate == tier)
                .filter_map(|(_, part, _)| part.tag)
                .collect();
            let keep = (EMERGENCY_TIER_RESERVE * newest.len() as f64).ceil() as usize;
            reserved.extend(newest.into_iter().take(keep));
        }
    }
    let candidates: Vec<&(&Entry, &Part, u8)> = droppable
        .iter()
        .filter(|(entry, part, _)| {
            !protected.contains(&(entry.mid.clone(), part.id.clone()))
                && (emergency.over_limit || !in_tail(part, cutoff))
        })
        .collect();
    let shape = if emergency.over_limit {
        Shape::Whole
    } else {
        Shape::Default
    };
    let mut selected = Vec::new();
    let mut reclaimed = 0;
    'tiers: for tier in [3, 2, 1] {
        for (entry, part, _) in candidates
            .iter()
            .filter(|(_, _, candidate)| *candidate == tier)
        {
            if part.tag.is_some_and(|tag| reserved.contains(&tag)) {
                continue;
            }
            selected.push(((entry.mid.clone(), part.id.clone()), shape));
            reclaimed += if emergency.over_limit {
                tokens::part(part)
            } else {
                reclaimable_tokens(context, entry, part)
            };
            if reclaimed as f64 >= reclaim {
                break 'tiers;
            }
        }
    }
    if !fit_target && !emergency.priced && reclaimed < EMERGENCY_MIN_TOKENS {
        return Vec::new();
    }
    selected
}

/// The ordinal of the first entry newer than a provider reading of
/// `prompt_tokens`; `None` when every held entry was in that request.
///
/// A runner reports a request's size once its reply exists, so the reading
/// never holds the reply it produced, that reply's tool results, or anything
/// after them (compaction contract W5.2 and W3.5). The reply normally carries
/// the reading itself, as its reported usage: that names it even when a later
/// step ended without a reading. Where no reply carries it, the newest one
/// with content is taken, as in the plugin (`tagsSinceReading`).
pub fn first_after_reading(index: &Index, prompt_tokens: u64) -> Option<u64> {
    let replies = || {
        index
            .entries()
            .iter()
            .rev()
            .filter(|entry| entry.role == Role::Assistant)
    };
    replies()
        .find(|entry| {
            entry
                .usage
                .as_ref()
                .is_some_and(|usage| usage.prompt_tokens == Some(prompt_tokens))
        })
        .or_else(|| replies().find(|entry| crate::neutral::has_carried_parts(entry)))
        .map(|entry| entry.ordinal)
}

/// The size of the request this pass serves, and its fixed part.
fn emergency_reported_cost(context: &Context, emergency: &Emergency) -> (f64, f64) {
    // A refused request held the whole index. A reading's request did not
    // hold what came after it: that adds to what this pass serves, but taking
    // it off the reading would hide a fixed part no drop can help with.
    let newer_from = if emergency.over_limit {
        None
    } else {
        first_after_reading(context.index, emergency.prompt_tokens)
    };
    let (mut measured, mut newer) = (0u64, 0u64);
    for entry in context.index.entries() {
        let tokens: u64 = crate::neutral::carried_parts(entry)
            .filter(|part| !context.edited.covers(&entry.mid, &part.id))
            .map(tokens::part)
            .sum();
        if newer_from.is_some_and(|from| entry.ordinal >= from) {
            newer += tokens;
        } else {
            measured += tokens;
        }
    }
    let account = |reported: u64| {
        // A reading too small to contain both the remaining transcript and
        // the measured removals cannot justify crediting all those removals.
        let removed = emergency
            .removed_tokens
            .min(reported.saturating_sub(measured));
        let served = reported.saturating_sub(removed);
        let fixed = served.saturating_sub(measured);
        // Nor does one too small for the transcript it measured describe
        // this request: it stays the size to work from, with nothing added.
        let newer = if reported >= measured { newer } else { 0 };
        ((served + newer) as f64, fixed as f64)
    };
    let (served, measured_fixed) = account(emergency.prompt_tokens);
    let fixed = emergency.notes.fixed_part(measured_fixed);
    if let Some(request) = emergency
        .request_tokens
        .filter(|&n| n as f64 > emergency.prompt_tokens as f64 + fixed - measured_fixed)
    {
        return account(request);
    }
    (served + fixed - measured_fixed, fixed)
}

/// The last indexed `ctx_keep` call, which bounds the reach of its edit.
pub fn keep_call(index: &Index) -> Option<&Entry> {
    index.entries().iter().rev().find(|entry| {
        crate::neutral::carried_parts(entry).any(|part| {
            matches!(&part.body,
                PartBody::Tool(tool) if normalize_tool_name(&tool.name) == "ctx_keep")
        })
    })
}

/// The parts a `ctx_keep` view drops: everything before the message holding
/// the call, except kept notices, non-notice user inputs (including
/// instructions from another agent), the protected first message when
/// configured, selected parts, and the protected tail. The call's message
/// and everything after it stay, so the model sees its own note.
pub fn keep_drops(
    context: &Context,
    kept: &BTreeSet<PartKey>,
    cutoff: Option<u64>,
) -> Vec<(PartKey, Shape)> {
    keep_drops_with_notice_marks(context, kept, cutoff, true)
}

pub fn keep_drops_with_notice_marks(
    context: &Context,
    kept: &BTreeSet<PartKey>,
    cutoff: Option<u64>,
    notice_keep: bool,
) -> Vec<(PartKey, Shape)> {
    let entries = context.index.entries();
    let Some(call) = keep_call(context.index) else {
        return Vec::new();
    };
    let first_mid = crate::neutral::first_request_entry(entries).map(|e| e.mid.as_str());
    let mut drops = Vec::new();
    for entry in entries
        .iter()
        .take_while(|entry| entry.ordinal < call.ordinal)
    {
        // A runner that can't mark a notice as the person's own words
        // (`notice_keep`) may relay them in any notice, so leave every notice
        // from someone else alone. Our own notices hold only reminders.
        let may_be_user_notice = !notice_keep
            && entry
                .notice
                .as_ref()
                .is_some_and(|notice| notice.sender != crate::MODULE_ID);
        if (context.keep_first_message && Some(entry.mid.as_str()) == first_mid)
            || protects_from_automatic_reclaim(entry)
            || (entry.role == Role::User && (entry.notice.is_none() || may_be_user_notice))
        {
            continue;
        }
        for part in crate::neutral::carried_parts(entry) {
            let key = (entry.mid.clone(), part.id.clone());
            if kept.contains(&key) || in_tail(part, cutoff) {
                continue;
            }
            drops.push((key, Shape::Whole));
        }
    }
    drops
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neutral::part;

    use super::test_support::{context, entry, index, read};

    #[test]
    #[ignore = "manual transcript scaling measurement"]
    fn reasoning_selector_scaling() {
        use std::{hint::black_box, time::Instant};
        let edited = Edited::default();
        let protected_tools = BTreeMap::new();
        for length in [1_024, 4_096, 16_384] {
            let mut index = Index::default();
            index.extend((1..=length).map(|n| {
                entry(
                    n,
                    if n == length - 3 {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    vec![part(
                        "p",
                        Some(n),
                        Seal::None,
                        PartBody::Text {
                            text: "text".into(),
                        },
                    )],
                )
            }));
            let context = Context {
                index: &index,
                edited: &edited,
                protected_tools: &protected_tools,
                keep_first_message: false,
                signed_floor: None,
            };
            let samples: Vec<_> = (0..3)
                .map(|_| {
                    let start = Instant::now();
                    assert!(black_box(reasoning_over_budget(&context, 1_000, true)).is_empty());
                    start.elapsed().as_micros()
                })
                .collect();
            eprintln!("{length} entries: {samples:?} microseconds");
        }
    }

    #[test]
    fn redundant_calls_go_from_the_protected_tail_once_twenty_messages_are_newer() {
        let call = |ordinal: u64, name: &str, input: Value| {
            entry(
                ordinal,
                Role::Assistant,
                vec![part(
                    format!("p{ordinal}"),
                    Some(ordinal),
                    Seal::None,
                    PartBody::Tool(
                        ToolPart::new(format!("c{ordinal}"), name, input, ToolStatus::Completed)
                            .with_output_bytes(4_000),
                    ),
                )],
            )
        };
        let edit = json!({"filePath":"src/a.rs","oldString":"a","newString":"b"});
        let newer = json!({"filePath":"src/b.rs","oldString":"a","newString":"b"});
        let mut index = Index::default();
        index.extend(
            [
                call(1, "ctx_reduce", json!({"drop":"1"})),
                call(2, "edit", edit.clone()),
                call(3, "read", json!({"filePath":"src/a.rs"})),
            ]
            .into_iter()
            .chain((4..=22).map(|n| match n {
                // The later edit replaces the earlier one, but both are still
                // among the newest twenty messages.
                10 | 21 => call(n, "edit", newer.clone()),
                _ => call(n, "bash", json!({"command":format!("echo {n}")})),
            }))
            .chain([
                call(23, "edit", edit),
                call(24, "ctx_reduce", json!({"drop":"3"})),
            ]),
        );
        let edited = Edited::default();
        let protected_tools = BTreeMap::new();
        let context = Context {
            index: &index,
            edited: &edited,
            protected_tools: &protected_tools,
            keep_first_message: false,
            signed_floor: None,
        };
        // The whole chat is protected; the newest twenty messages begin at 5.
        assert!((1..=24).all(|n| in_protected_tail(
            &context,
            &key(&format!("m{n}"), &format!("p{n}")),
            Some(1)
        )));
        assert_eq!(
            spent_control_plane(&context),
            [(key("m1", "p1"), Shape::Default)]
        );
        assert_eq!(
            superseded_edits(&context, 24),
            [(key("m2", "p2"), Shape::EditMarker)]
        );
    }

    #[test]
    fn a_duplicate_lookup_goes_from_the_protected_tail_once_twenty_messages_are_newer() {
        let read = |tag: u64| {
            part(
                format!("p{tag}"),
                Some(tag),
                Seal::None,
                PartBody::Tool(ToolPart::new(
                    format!("c{tag}"),
                    "read",
                    json!({"filePath":"src/a.rs"}),
                    ToolStatus::Completed,
                )),
            )
        };
        let edited = Edited::default();
        let protected_tools = BTreeMap::new();
        for (newer, gone) in [(19, vec![]), (20, vec![(key("m1", "p1"), Shape::Whole)])] {
            let mut index = Index::default();
            index.extend([entry(1, Role::Assistant, vec![read(1), read(2)])]);
            index.extend((1..=newer).map(|n| {
                entry(
                    n + 1,
                    Role::User,
                    vec![part(
                        format!("p{}", n + 2),
                        Some(n + 2),
                        Seal::None,
                        PartBody::Text {
                            text: format!("Message {n}").into(),
                        },
                    )],
                )
            }));
            let context = Context {
                index: &index,
                edited: &edited,
                protected_tools: &protected_tools,
                keep_first_message: false,
                signed_floor: None,
            };
            assert_eq!(duplicate_lookups(&context, Some(1)), gone, "{newer} newer");
        }
    }

    #[test]
    fn a_lookup_with_a_picture_stays_unless_the_later_one_has_a_picture_too() {
        use cortexkit_role_compaction::part::Attachment;

        let read = |tag: u64, picture: bool| {
            let mut tool = ToolPart::new(
                format!("c{tag}"),
                "read",
                json!({"filePath":"diagram.png"}),
                ToolStatus::Completed,
            );
            if picture {
                tool.set_attachments(vec![Attachment::new(
                    "diagram",
                    AttachmentItem::File(FileMedia::inline("image/png", Some(10_000))),
                )]);
            }
            part(
                format!("p{tag}"),
                Some(tag),
                Seal::None,
                PartBody::Tool(tool),
            )
        };
        let edited = Edited::default();
        let protected_tools = BTreeMap::new();
        let gone = vec![(key("m1", "p1"), Shape::Whole)];
        for (first, second, expected) in [
            (true, false, vec![]),
            (true, true, gone.clone()),
            (false, true, gone.clone()),
            (false, false, gone),
        ] {
            let mut index = Index::default();
            index.extend([entry(
                1,
                Role::Assistant,
                vec![read(1, first), read(2, second)],
            )]);
            let context = context(&index, &edited, &protected_tools);
            assert_eq!(
                duplicate_lookups(&context, None),
                expected,
                "first {first}, second {second}"
            );
        }
    }

    #[test]
    fn the_protected_tail_covers_the_floor_and_at_least_three_calls_and_the_heuristics_respect_it()
    {
        let index = index();
        let edited = Edited::default();
        let protected_tools = BTreeMap::new();
        let context = Context {
            index: &index,
            edited: &edited,
            protected_tools: &protected_tools,
            keep_first_message: false,
            signed_floor: None,
        };
        // The newest three calls (6, 5, 4) hold 3,000 tokens.
        assert_eq!(protected_cutoff(&context, 1), Some(4));
        assert_eq!(protected_cutoff(&context, 3_000), Some(4));
        assert_eq!(protected_cutoff(&context, 3_001), Some(3));
        assert_eq!(protected_cutoff(&context, 100_000), Some(2));

        let duplicate = vec![(("m2".to_owned(), "p2".to_owned()), Shape::Whole)];
        assert_eq!(duplicate_lookups(&context, Some(4)), duplicate);
        assert_eq!(duplicate_lookups(&context, Some(2)), []);
    }

    fn key(mid: &str, part: &str) -> PartKey {
        (mid.to_owned(), part.to_owned())
    }

    fn person_facing_index() -> Index {
        let tool = |tag: u64, name, input| {
            part(
                format!("p{tag}"),
                Some(tag),
                Seal::None,
                PartBody::Tool(
                    ToolPart::new(format!("c{tag}"), name, input, ToolStatus::Completed)
                        .with_output_bytes(40_000),
                ),
            )
        };
        let mut index = Index::default();
        index.extend([
            entry(
                1,
                Role::Assistant,
                vec![tool(
                    1,
                    "say",
                    json!({"text":"Review notes. ".repeat(5_000)}),
                )],
            ),
            entry(
                2,
                Role::Assistant,
                vec![
                    tool(2, "MCP_Notify", json!({"action":"list"})),
                    tool(3, "ask", json!({"question":"Keep the old name?"})),
                    tool(
                        4,
                        "mcp_ask",
                        json!({"action":"create","question":"Which one?"}),
                    ),
                    tool(5, "question", json!({"questions":[]})),
                    tool(6, "AskUserQuestion", json!({"questions":[]})),
                ],
            ),
            entry(
                3,
                Role::Assistant,
                vec![
                    tool(7, "bash", json!({"command":"echo done"})),
                    tool(8, "ask", json!({"action":"list"})),
                ],
            ),
            entry(
                4,
                Role::User,
                vec![part(
                    "p9",
                    Some(9),
                    Seal::None,
                    PartBody::Text {
                        text: "Next question.".into(),
                    },
                )],
            ),
        ]);
        index
    }

    #[test]
    fn person_facing_tools_are_not_swept_under_pressure_but_can_be_explicitly_stamped() {
        let index = person_facing_index();
        let (edited, tools) = (Edited::default(), BTreeMap::new());
        let ctx = context(&index, &edited, &tools);
        assert_eq!(
            pressure_sweep(&ctx, 8, false, None),
            [
                (key("m3", "p7"), Shape::Default),
                (key("m3", "p8"), Shape::Default)
            ]
        );
        let (_, covered) = drop_ops(
            &ctx,
            &[
                (key("m1", "p1"), Shape::Requested),
                (key("m2", "p2"), Shape::Requested),
                (key("m2", "p3"), Shape::Requested),
            ],
        );
        assert_eq!(covered, [key("m1", "p1"), key("m2", "p2"), key("m2", "p3")]);
    }

    #[test]
    fn the_pressure_sweep_leaves_protected_tools_tail_host_frames_and_unmarked_notices() {
        use cortexkit_role_compaction::read::HostFrame;
        use cortexkit_role_llm_runner::attribution::host_frames::{
            CLAUDE_CODE_MID_TURN, CLAUDE_CODE_MID_TURN_HEAD, CLAUDE_CODE_MID_TURN_TAIL,
        };

        let mut index = person_facing_index();
        let mut host_notice = notice_text(10, 4_000);
        host_notice.parts[0].body = PartBody::Text {
            text: format!("{CLAUDE_CODE_MID_TURN_HEAD}My words{CLAUDE_CODE_MID_TURN_TAIL}").into(),
        };
        let host_notice = host_notice
            .with_host_frame(
                HostFrame::new(
                    "p10",
                    CLAUDE_CODE_MID_TURN,
                    CLAUDE_CODE_MID_TURN_HEAD.len() as u32,
                    CLAUDE_CODE_MID_TURN_TAIL.len() as u32,
                ),
                true,
            )
            .unwrap();
        assert!(has_carried_host_frames(&host_notice));
        let mut protected = read(12, 4_000);
        if let PartBody::Tool(tool) = &mut protected.body {
            tool.name = "protected".into();
        }
        index.extend((5..10).map(|ordinal| entry(ordinal, Role::Assistant, Vec::new())));
        index.extend([
            host_notice,
            notice_text(11, 4_000),
            entry(12, Role::Assistant, vec![protected]),
            entry(13, Role::Assistant, vec![read(13, 80)]),
            entry(14, Role::Assistant, vec![read(14, 80)]),
            entry(15, Role::Assistant, vec![read(15, 80)]),
        ]);
        let (edited, protected) = (Edited::default(), BTreeMap::from([("protected".into(), 1)]));
        let ctx = context(&index, &edited, &protected);
        let cutoff = protected_cutoff(&ctx, 0);
        assert_eq!(cutoff, Some(13));
        let expected = vec![
            (key("m3", "p7"), Shape::Default),
            (key("m3", "p8"), Shape::Default),
        ];
        assert_eq!(pressure_sweep(&ctx, 15, false, cutoff), expected);
        let mut with_marks = expected;
        with_marks.push((key("m11", "p11"), Shape::Default));
        assert_eq!(pressure_sweep(&ctx, 15, true, cutoff), with_marks);
    }

    #[test]
    fn person_facing_tools_are_excluded_from_force_band_and_emergency_reclaim() {
        let index = person_facing_index();
        let (edited, tools) = (Edited::default(), BTreeMap::new());
        let ctx = context(&index, &edited, &tools);
        for over_limit in [false, true] {
            let emergency = Emergency {
                prompt_tokens: 55_000,
                request_tokens: None,
                notes: Default::default(),
                ceiling_tokens: 40_000,
                usable_tokens: 60_000,
                over_limit,
                priced: true,
                removed_tokens: 0,
            };
            let drops = emergency_drop(&ctx, None, &emergency, &BTreeSet::new());
            let shape = if over_limit {
                Shape::Whole
            } else {
                Shape::Default
            };
            assert_eq!(
                drops,
                [(key("m3", "p7"), shape), (key("m3", "p8"), shape)],
                "over_limit={over_limit}"
            );
        }
    }

    #[test]
    fn person_facing_tool_attachments_are_not_automatically_stripped() {
        use cortexkit_role_compaction::part::Attachment;

        let tool = |tag, name| {
            let mut tool = ToolPart::new(
                format!("c{tag}"),
                name,
                json!({"text":"See the image."}),
                ToolStatus::Completed,
            );
            tool.set_attachments(vec![Attachment::new(
                "image",
                AttachmentItem::File(FileMedia::inline("image/png", Some(300))),
            )]);
            entry(
                tag,
                Role::Assistant,
                vec![part("p", Some(tag), Seal::None, PartBody::Tool(tool))],
            )
        };
        let mut index = Index::default();
        index.extend([
            tool(1, "say"),
            tool(2, "read"),
            entry(3, Role::Assistant, vec![read(3, 0)]),
        ]);
        let (edited, tools) = (Edited::default(), BTreeMap::new());
        let ctx = context(&index, &edited, &tools);
        let images = Images {
            outputs: &BTreeMap::from([
                (key("m1", "p"), "sent".into()),
                (key("m2", "p"), "read".into()),
            ]),
            watermark: 3,
            cutoff: None,
            over_limit: false,
            skip: &[],
        };
        assert_eq!(answered_images(&ctx, &images).1, [key("m2", "p")]);
        assert_eq!(image_results(&index, &edited), [key("m2", "p")]);
    }

    fn notice_text(tag: u64, bytes: usize) -> Entry {
        let mut entry = entry(
            tag,
            Role::User,
            vec![part(
                format!("p{tag}"),
                Some(tag),
                Seal::None,
                PartBody::Text {
                    text: "x".repeat(bytes).into(),
                },
            )],
        );
        entry.notice = Some(
            serde_json::from_value(json!({
                "sender": "prefrontal", "template": "worker_result"
            }))
            .unwrap(),
        );
        entry
    }

    #[test]
    fn kept_notice_survives_ctx_keep_and_a_queued_drop() {
        use cortexkit_role_compaction::read::NoticeOrigin;

        let mut index = Index::default();
        index.extend([
            notice_text(1, 4_000).with_notice(NoticeOrigin::new("core").with_keep(true)),
            notice_text(2, 4_000),
            entry(
                3,
                Role::Assistant,
                vec![part(
                    "keep",
                    Some(3),
                    Seal::None,
                    PartBody::Tool(ToolPart::new(
                        "keep",
                        "ctx_keep",
                        json!({}),
                        ToolStatus::Completed,
                    )),
                )],
            ),
        ]);
        let edited = Edited::default();
        let tools = BTreeMap::new();
        let ctx = context(&index, &edited, &tools);
        let kept = key("m1", "p1");
        let unkept = key("m2", "p2");
        let drops = keep_drops(&ctx, &BTreeSet::new(), None);
        let (_, covered) = drop_ops(
            &ctx,
            &[(kept, Shape::Requested), (unkept.clone(), Shape::Requested)],
        );
        assert_eq!(
            (drops, covered),
            (vec![(unkept.clone(), Shape::Whole)], vec![unkept])
        );
    }

    #[test]
    fn caveman_leaves_kept_notice_text_verbatim() {
        use cortexkit_role_compaction::read::NoticeOrigin;

        let mut index = Index::default();
        index.extend([true, false].into_iter().enumerate().map(|(i, keep)| {
            let n = i as u64 + 1;
            entry(
                n,
                Role::User,
                vec![part(
                    "p",
                    Some(n),
                    Seal::None,
                    PartBody::Text {
                        text: "It is very important to use the stable API."
                            .repeat(10)
                            .into(),
                    },
                )],
            )
            .with_notice(NoticeOrigin::new("core").with_keep(keep))
        }));
        let edited = Edited::default();
        let tools = BTreeMap::new();
        let ctx = context(&index, &edited, &tools);
        let (texts, next) = caveman(
            &ctx,
            &crate::pass::Caveman {
                min_chars: 1,
                english_word_rules: true,
            },
            &CavemanState::default(),
            None,
            &[],
        );
        assert_eq!(
            texts.iter().map(|(key, _)| key).collect::<Vec<_>>(),
            [&key("m2", "p")]
        );
        assert_eq!(next.depths, [("m2".into(), "p".into(), 3)]);
    }

    /// Gemini signs the text of its answers. A signed or encrypted part takes
    /// no new bytes, and one such edit would cost the whole view.
    #[test]
    fn caveman_leaves_signed_text_verbatim() {
        let mut index = Index::default();
        let seals = [Seal::Signed, Seal::None, Seal::Encrypted];
        index.extend(seals.into_iter().enumerate().map(|(i, seal)| {
            let n = i as u64 + 1;
            let text = "It is very important to use the stable API.".repeat(10);
            let body = PartBody::Text { text: text.into() };
            entry(n, Role::Assistant, vec![part("p", Some(n), seal, body)])
        }));
        let edited = Edited::default();
        let tools = BTreeMap::new();
        let (texts, next) = caveman(
            &context(&index, &edited, &tools),
            &crate::pass::Caveman {
                min_chars: 1,
                english_word_rules: true,
            },
            &CavemanState::default(),
            None,
            &[],
        );
        let compressed: Vec<_> = texts.iter().map(|(key, _)| key).collect();
        assert_eq!(compressed, [&key("m2", "p")]);
        assert_eq!(next.depths, [("m2".into(), "p".into(), 3)]);
    }

    #[test]
    fn answered_images_leave_kept_notice_attachments_verbatim() {
        use cortexkit_role_compaction::read::NoticeOrigin;

        let image = |ordinal, keep| {
            entry(
                ordinal,
                Role::User,
                vec![part(
                    "image",
                    None,
                    Seal::None,
                    PartBody::File(FileMedia::inline("image/png", Some(300))),
                )],
            )
            .with_notice(NoticeOrigin::new("core").with_keep(keep))
        };
        let mut index = Index::default();
        index.extend([
            image(1, true),
            image(2, false),
            entry(3, Role::Assistant, vec![read(3, 0)]),
        ]);
        let edited = Edited::default();
        let tools = BTreeMap::new();
        let ctx = context(&index, &edited, &tools);
        let images = Images {
            outputs: &BTreeMap::new(),
            watermark: 3,
            cutoff: None,
            over_limit: false,
            skip: &[],
        };
        let (ops, changed) = answered_images(&ctx, &images);
        assert_eq!(changed, [key("m2", "image")]);
        assert!(
            matches!(ops.as_slice(), [EditOp::Replace { mid, value, .. }] if mid == "m2" && value == IMAGE_STRIPPED)
        );
    }

    #[test]
    fn duplicate_and_force_band_selectors_exclude_kept_notice_parts() {
        use cortexkit_role_compaction::read::NoticeOrigin;

        let with_tool_parts = |ordinal, tag, keep| {
            entry(
                ordinal,
                Role::User,
                vec![read(tag, 100_000), read(tag + 1, 100_000)],
            )
            .with_notice(NoticeOrigin::new("core").with_keep(keep))
        };
        let mut index = Index::default();
        index.extend([with_tool_parts(1, 1, true), with_tool_parts(2, 3, false)]);
        let edited = Edited::default();
        let tools = BTreeMap::new();
        let ctx = context(&index, &edited, &tools);
        let dupes = duplicate_lookups(&ctx, None);
        let emergency = Emergency {
            prompt_tokens: 39_000,
            request_tokens: None,
            notes: Default::default(),
            ceiling_tokens: 25_000,
            usable_tokens: 42_000,
            over_limit: false,
            priced: true,
            removed_tokens: 0,
        };
        let forced = emergency_drop(&ctx, None, &emergency, &BTreeSet::new());
        assert_eq!(
            (dupes, forced),
            (
                vec![(key("m2", "p3"), Shape::Whole)],
                vec![(key("m2", "p3"), Shape::Default)]
            )
        );
    }

    #[test]
    fn speaks_for_worker_briefs_define_the_current_turn() {
        let brief = |ordinal| {
            let mut brief = entry(
                ordinal,
                Role::User,
                vec![Part::new(
                    "text",
                    PartBody::Text {
                        text: "Head instruction".into(),
                    },
                )],
            );
            brief.speaks_for =
                Some(serde_json::from_value(json!({"agent_id":"lead-agent"})).unwrap());
            brief
        };
        let entries = [
            brief(1),
            entry(2, Role::Assistant, vec![]),
            brief(3),
            entry(4, Role::Assistant, vec![]),
        ];
        assert_eq!(crate::pass::current_turn_start(&entries), Some(3));
    }

    #[test]
    fn speaks_for_briefs_keep_turn_protection_while_notices_remain_sweepable() {
        let agent = serde_json::from_value(json!({"agent_id":"peer", "name":"Mason"})).unwrap();
        let mut brief = notice_text(1, 4_000);
        brief.notice = None;
        brief.speaks_for = Some(agent);
        let mut notice = brief.clone();
        notice.ordinal = 2;
        notice.mid = "m2".into();
        notice.parts[0].id = "p2".into();
        notice.parts[0].tag = Some(2);
        notice.notice = Some(cortexkit_role_compaction::read::NoticeOrigin::new(
            "prefrontal",
        ));
        notice.digest = cortexkit_role_compaction::read::entry_digest(
            notice.role.clone(),
            notice.notice.as_ref(),
            &notice.parts,
        );
        let mut kept = notice.clone();
        kept.ordinal = 3;
        kept.mid = "m3".into();
        kept.parts[0].id = "p3".into();
        kept.parts[0].tag = Some(3);
        kept.notice.as_mut().unwrap().keep = true;
        kept.digest = cortexkit_role_compaction::read::entry_digest(
            kept.role.clone(),
            kept.notice.as_ref(),
            &kept.parts,
        );
        let mut historical_relay = brief.clone();
        historical_relay.ordinal = 4;
        historical_relay.mid = "m4".into();
        historical_relay.parts[0].id = "p4".into();
        historical_relay.parts[0].tag = Some(4);
        historical_relay.parts[0].body = PartBody::Text {
            text: format!(
                "<system-reminder>{}</system-reminder>",
                "peer update ".repeat(300)
            )
            .into(),
        };
        assert!(starts_user_turn(&brief));
        assert!(!starts_user_turn(&notice));
        assert_eq!(
            crate::nudges::person_turns(&[brief.clone(), notice.clone()]),
            1
        );
        let mut index = Index::default();
        index.extend([brief, notice, kept, historical_relay]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let ctx = context(&index, &edited, &none);
        assert_eq!(
            pressure_sweep(&ctx, 100, true, None),
            vec![(key("m2", "p2"), Shape::Default)]
        );
        assert_eq!(
            injected_text(&ctx, None),
            vec![(key("m4", "p4"), Shape::StripInjection)]
        );
        index.extend([entry(
            5,
            Role::Assistant,
            vec![part(
                "keep",
                Some(5),
                Seal::None,
                PartBody::Tool(ToolPart::new(
                    "keep",
                    "ctx_keep",
                    json!({}),
                    ToolStatus::Completed,
                )),
            )],
        )]);
        let drops = keep_drops(&context(&index, &edited, &none), &BTreeSet::new(), None);
        assert!(!drops.iter().any(|(part, _)| part == &key("m1", "p1")));
        assert!(!drops.iter().any(|(part, _)| part == &key("m4", "p4")));
        assert!(drops.iter().any(|(part, _)| part == &key("m2", "p2")));
    }

    #[test]
    fn notice_pressure_sweep_includes_small_notices_and_leaves_tail_edited_and_non_notice_parts() {
        let mut index = Index::default();
        let mut person = notice_text(3, 40_000);
        person.notice = None;
        let mut assistant = notice_text(4, 40_000);
        assistant.role = Role::Assistant;
        let mut system = notice_text(5, 40_000);
        system.role = Role::System;
        let mut file_notice = notice_text(6, 4_000);
        let file = part(
            "file",
            Some(7),
            Seal::None,
            PartBody::File(FileMedia::inline("text/plain", Some(4_000))),
        );
        file_notice.parts.push(file);
        let mut sealed = notice_text(9, 4_000);
        sealed.parts[0].seal = Seal::Encrypted;
        index.extend([
            notice_text(1, 4_000),
            notice_text(2, 4),
            person,
            assistant,
            system,
            file_notice,
            sealed,
            notice_text(10, 4_000),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let ctx = context(&index, &edited, &none);
        let selected = pressure_sweep(&ctx, 100, true, Some(10));
        assert_eq!(
            selected,
            vec![
                (key("m1", "p1"), Shape::Default),
                (key("m2", "p2"), Shape::Default),
                (key("m6", "p6"), Shape::Default),
            ]
        );
        let (ops, _) = drop_ops(&ctx, &selected);
        assert!(ops.iter().all(|op| matches!(op,
            EditOp::Replace { field, value, .. }
                if field == "text" && (value == "[dropped §1§]" || value == "[dropped §2§]" || value == "[dropped §6§]")
        )));
        let view = View::seal(
            1,
            ops.into_iter()
                .map(|op| cortexkit_role_compaction::view::Edit::new(1, op))
                .collect(),
        );
        let edited = Edited::of(Some(&view), &index, None);
        assert!(pressure_sweep(&context(&index, &edited, &none), 100, true, Some(10)).is_empty());
    }

    #[test]
    fn notices_do_not_count_as_user_turns() {
        assert!(!starts_user_turn(&notice_text(3, 4_000)));
    }

    #[test]
    fn the_pressure_sweep_takes_small_outputs_but_not_the_newest_result_of_a_protected_tool() {
        let index = index();
        let edited = Edited::default();
        let none = BTreeMap::new();
        let swept: Vec<PartKey> = pressure_sweep(&context(&index, &edited, &none), 6, false, None)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            swept,
            [
                key("m2", "p2"),
                key("m2", "p3"),
                key("m3", "p4"),
                key("m4", "p5"),
                key("m5", "p6")
            ]
        );

        // The newest `read` result is protected: no lane drops it, not the
        // pressure sweep and not a drop another lane asks for.
        let one_read = BTreeMap::from([("read".to_owned(), 1)]);
        let protected = context(&index, &edited, &one_read);
        let swept: Vec<PartKey> = pressure_sweep(&protected, 6, false, None)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(
            swept,
            [
                key("m2", "p2"),
                key("m2", "p3"),
                key("m3", "p4"),
                key("m4", "p5")
            ]
        );
        let (ops, covered) = drop_ops(&protected, &[(key("m5", "p6"), Shape::Whole)]);
        assert!(ops.is_empty() && covered.is_empty(), "{ops:?}");
        // The model's own `ctx_reduce` of it still lands: protected tools
        // only hold back automatic lanes.
        let (ops, covered) = drop_ops(&protected, &[(key("m5", "p6"), Shape::Requested)]);
        assert_eq!(covered, [key("m5", "p6")], "{ops:?}");
    }

    fn reasoning(id: &str, text_bytes: u64) -> Part {
        part(
            id.to_owned(),
            None,
            Seal::None,
            PartBody::Reasoning {
                text: None,
                text_bytes: Some(text_bytes),
            },
        )
    }

    /// On an Anthropic model, every assistant of the current turn keeps its
    /// reasoning, as in the plugin; elsewhere only the newest one is exempt.
    #[test]
    fn reasoning_of_the_current_anthropic_turn_is_never_cleared() {
        let say = |tag: u64| {
            part(
                format!("p{tag}"),
                Some(tag),
                Seal::None,
                PartBody::Text { text: "Go.".into() },
            )
        };
        let mut index = Index::default();
        // One person turn, then three steps of 6,000 reasoning tokens each.
        index.extend([
            entry(1, Role::User, vec![say(1)]),
            entry(2, Role::Assistant, vec![reasoning("r2", 24_000)]),
            entry(3, Role::Assistant, vec![reasoning("r3", 24_000)]),
            entry(4, Role::Assistant, vec![reasoning("r4", 24_000)]),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let context = context(&index, &edited, &none);
        assert!(reasoning_over_budget(&context, 10_000, true).is_empty());
        let cleared: Vec<PartKey> = reasoning_over_budget(&context, 10_000, false)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(cleared, [key("m2", "r2"), key("m3", "r3")]);
    }

    /// The reasoning budget weighs reasoning by what sending it again costs,
    /// the runner's count first; the heavy-reasoning measure weighs how much
    /// the step produced, the provider's reported count first.
    #[test]
    fn the_budget_uses_the_replay_count_and_the_hold_the_generated_one() {
        let mut step = entry(1, Role::Assistant, vec![reasoning("r1", 400)]);
        // Visible text alone: 100 for both.
        assert_eq!(step_reasoning_tokens(&step), 100);
        assert_eq!(reasoning_cost(&step, &[&step.parts[0].clone()]), 100);
        step.usage = Some(
            cortexkit_role_compaction::read::StepUsage::default().with_reasoning_tokens(2_000),
        );
        step.reasoning_tokens = Some(cortexkit_role_compaction::tokens::ReasoningTokens::new(
            0, true,
        ));
        let parts = [&step.parts[0].clone()];
        assert_eq!(step_reasoning_tokens(&step), 2_000);
        assert_eq!(reasoning_cost(&step, &parts), 0);
        step.reasoning_tokens = Some(cortexkit_role_compaction::tokens::ReasoningTokens::new(
            1_800, false,
        ));
        assert_eq!(reasoning_cost(&step, &parts), 1_800);
    }

    #[test]
    fn reasoning_replay_measure_preserves_all_fallbacks() {
        let mut step = entry(1, Role::Assistant, vec![reasoning("r1", 400)]);
        let check = |step: &Entry, cost, source| {
            let parts = step.parts.iter().collect::<Vec<_>>();
            assert_eq!(reasoning_cost(step, &parts), cost);
            assert_eq!(reasoning_measure(step, &parts), (cost, source));
        };
        check(&step, 100, "estimate");
        step.usage = Some(
            cortexkit_role_compaction::read::StepUsage::default().with_reasoning_tokens(2_000),
        );
        check(&step, 2_000, "reported");
        step.reasoning_tokens = Some(cortexkit_role_compaction::tokens::ReasoningTokens::new(
            1_800, false,
        ));
        check(&step, 1_800, "runner");
        step.reasoning_tokens = Some(cortexkit_role_compaction::tokens::ReasoningTokens::new(
            0, true,
        ));
        check(&step, 0, "runner");
        step.reasoning_tokens = None;
        step.usage = Some(cortexkit_role_compaction::read::StepUsage::default());
        step.parts[0] = reasoning("r1", 0);
        step.parts[0].seal = Seal::Encrypted;
        check(&step, 1_000, "estimate");
        step.parts[0].seal = Seal::None;
        check(&step, 0, "estimate");
    }

    /// An exempt step whose reasoning is already gone (here the steps of the
    /// current Anthropic turn, which report reasoning but hold none) costs
    /// nothing against the budget, so older reasoning that fits stays.
    #[test]
    fn exempt_steps_without_reasoning_left_cost_nothing() {
        let say = |id: &str, tag: u64| {
            part(
                id.to_owned(),
                Some(tag),
                Seal::None,
                PartBody::Text { text: "Go.".into() },
            )
        };
        let reported = |mut step: Entry| {
            step.usage = Some(
                cortexkit_role_compaction::read::StepUsage::default().with_reasoning_tokens(6_000),
            );
            step
        };
        // 8,000 and 2,000 tokens of older reasoning (the newer of them is the
        // newest reasoning left, so exempt), then a turn whose two steps
        // report 6,000 each but hold none. Only the 2,000 counts as kept, so
        // the 8,000 fits the 10,000 budget.
        let mut index = Index::default();
        index.extend([
            entry(1, Role::Assistant, vec![reasoning("r1", 32_000)]),
            entry(2, Role::Assistant, vec![reasoning("r2", 8_000)]),
            entry(3, Role::User, vec![say("p3", 3)]),
            reported(entry(4, Role::Assistant, vec![say("p4", 4)])),
            reported(entry(5, Role::Assistant, vec![say("p5", 5)])),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        assert!(reasoning_over_budget(&context(&index, &edited, &none), 10_000, true).is_empty());
    }

    /// When the newest assistant has no reasoning, the newest one that has
    /// keeps it.
    #[test]
    fn the_newest_reasoning_is_kept_when_the_newest_step_has_none() {
        let mut index = Index::default();
        index.extend([
            entry(1, Role::Assistant, vec![reasoning("r1", 4_000)]),
            entry(2, Role::Assistant, vec![reasoning("r2", 48_000)]),
            entry(3, Role::Assistant, vec![read(3, 40)]),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let cleared: Vec<PartKey> =
            reasoning_over_budget(&context(&index, &edited, &none), 10_000, false)
                .into_iter()
                .map(|(key, _)| key)
                .collect();
        assert_eq!(cleared, [key("m1", "r1")]);
    }

    /// Signed reasoning at or before the runner's signed floor is already
    /// stripped from every request: it neither counts against the budget nor
    /// gets a drop. Signed reasoning after the floor still does both.
    #[test]
    fn reasoning_clearing_ignores_signed_reasoning_at_or_before_the_floor() {
        let signed = |id: &str, text_bytes: u64| {
            part(
                id,
                None,
                Seal::Signed,
                PartBody::Reasoning {
                    text: None,
                    text_bytes: Some(text_bytes),
                },
            )
        };
        let mut index = Index::default();
        // 8,000 reasoning tokens in each of four steps; the floor is at the
        // third, so only the fourth is sent.
        index.extend([
            entry(1, Role::Assistant, vec![signed("r1", 32_000)]),
            entry(2, Role::Assistant, vec![signed("r2", 32_000)]),
            entry(3, Role::Assistant, vec![signed("r3", 32_000)]),
            entry(4, Role::Assistant, vec![signed("r4", 32_000)]),
            entry(5, Role::Assistant, vec![signed("r5", 32_000)]),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let cleared = |floor: Option<u64>| -> Vec<PartKey> {
            let context = Context {
                signed_floor: floor,
                ..context(&index, &edited, &none)
            };
            reasoning_over_budget(&context, 10_000, false)
                .into_iter()
                .map(|(key, _)| key)
                .collect()
        };
        // Without a floor, everything but the newest 8,000 goes.
        assert_eq!(
            cleared(None),
            [
                key("m1", "r1"),
                key("m2", "r2"),
                key("m3", "r3"),
                key("m4", "r4")
            ]
        );
        // With the floor at the third step, only the fourth and fifth are
        // sent: 16,000 tokens, so the fourth goes and nothing at or before
        // the floor is named.
        assert_eq!(cleared(Some(3)), [key("m4", "r4")]);
        // With the floor at the fourth, what is sent fits the budget.
        assert!(cleared(Some(4)).is_empty());
        // Unsigned reasoning is never stripped by the floor.
        let mut unsigned = Index::default();
        unsigned.extend([
            entry(1, Role::Assistant, vec![reasoning("r1", 32_000)]),
            entry(2, Role::Assistant, vec![reasoning("r2", 32_000)]),
        ]);
        let context = Context {
            signed_floor: Some(2),
            ..context(&unsigned, &edited, &none)
        };
        assert_eq!(
            reasoning_over_budget(&context, 1_000, false)
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            [key("m1", "r1")]
        );
    }

    #[test]
    fn a_dropped_or_failed_edit_does_not_supersede_an_older_success() {
        let edit = |tag: u64, status| {
            part(
                format!("p{tag}"),
                Some(tag),
                Seal::None,
                PartBody::Tool(
                    ToolPart::new(
                        format!("c{tag}"),
                        "edit",
                        json!({"filePath": "c.rs", "oldString": "a", "newString": "b"}),
                        status,
                    )
                    .with_output_bytes(40),
                ),
            )
        };
        let mut index = Index::default();
        let transcript = |last_status| {
            [
                entry(1, Role::Assistant, vec![edit(1, ToolStatus::Completed)]),
                entry(2, Role::Assistant, vec![edit(2, ToolStatus::Completed)]),
                entry(3, Role::Assistant, vec![edit(3, last_status)]),
            ]
        };
        index.extend(transcript(ToolStatus::Completed));
        // Newer messages take the edits out of the newest 20.
        index.extend((4..=24).map(|n| entry(n, Role::Assistant, vec![read(n, 40)])));
        let none = BTreeMap::new();
        let nothing = Edited::default();
        let marked: Vec<PartKey> = superseded_edits(&context(&index, &nothing, &none), 3)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(marked, [key("m2", "p2"), key("m1", "p1")]);
        let mut dropped = Edited::default();
        dropped.parts.insert(key("m3", "p3"));
        let marked: Vec<PartKey> = superseded_edits(&context(&index, &dropped, &none), 3)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(marked, [key("m1", "p1")]);

        let mut failed = Index::default();
        failed.extend(transcript(ToolStatus::Error));
        failed.extend(index.entries()[3..].iter().cloned());
        let marked: Vec<PartKey> = superseded_edits(&context(&failed, &nothing, &none), 3)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(marked, [key("m1", "p1")]);
    }

    /// Of two calls in the newest message, only the last one ends the
    /// transcript and stays a call; the earlier one goes whole.
    #[test]
    fn only_the_last_call_of_the_newest_message_stays_a_call() {
        let mut a = read(2, 40);
        if let PartBody::Tool(tool) = &mut a.body {
            tool.input = json!({"path": "b.rs", "pattern": "x".repeat(2_000)}).into();
        }
        let mut index = Index::default();
        index.extend([entry(1, Role::Assistant, vec![a, read(3, 40)])]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let context = context(&index, &edited, &none);
        let (ops, _) = drop_ops(
            &context,
            &[
                (key("m1", "p2"), Shape::Default),
                (key("m1", "p3"), Shape::Default),
            ],
        );
        assert!(ops.contains(&EditOp::Drop {
            mid: "m1".into(),
            part: Some("p2".into())
        }));
        assert!(!ops.contains(&EditOp::Drop {
            mid: "m1".into(),
            part: Some("p3".into())
        }));
    }

    /// Entries with no parts after the last call, such as a step the runner
    /// opened before asking for a view, don't move the end of the request:
    /// that call still stays a call, even in a lane that drops whole.
    /// The message the request ends on, when it has no tool call, keeps all
    /// its parts: dropping its last one would end the request on an older
    /// message. Its drop waits until a newer message arrives.
    #[test]
    fn the_message_the_request_ends_on_keeps_a_part_until_a_newer_one_arrives() {
        let thought = || {
            part(
                "r",
                Some(2),
                Seal::None,
                PartBody::Reasoning {
                    text: Some("thinking".into()),
                    text_bytes: Some(8),
                },
            )
        };
        let user = |ordinal: u64| {
            entry(
                ordinal,
                Role::User,
                vec![part(
                    "t",
                    Some(ordinal * 10),
                    Seal::None,
                    PartBody::Text { text: "Go.".into() },
                )],
            )
        };
        let mut index = Index::default();
        index.extend([user(1), entry(2, Role::Assistant, vec![thought()])]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let request = [(key("m2", "r"), Shape::Requested)];
        let (ops, covered) = drop_ops(&context(&index, &edited, &none), &request);
        assert!(ops.is_empty(), "{ops:?}");
        assert!(covered.is_empty(), "the drop must wait, not be forgotten");

        index.extend([user(3)]);
        let (ops, covered) = drop_ops(&context(&index, &edited, &none), &request);
        assert_eq!(
            ops,
            [EditOp::Drop {
                mid: "m2".into(),
                part: Some("r".into())
            }]
        );
        assert_eq!(covered, [key("m2", "r")]);
    }

    #[test]
    fn empty_entries_after_the_last_call_keep_it_a_call() {
        // A large input, so the call isn't kept as a small recent one either.
        let mut call = read(2, 4_000);
        if let PartBody::Tool(tool) = &mut call.body {
            tool.input = json!({"path": "b.rs", "pattern": "x".repeat(2_000)}).into();
        }
        let mut index = Index::default();
        index.extend([
            entry(1, Role::Assistant, vec![call]),
            entry(2, Role::Assistant, vec![]),
            entry(3, Role::Assistant, vec![]),
        ]);
        assert_eq!(index.entries().len(), 3, "the empty entries are held");
        let edited = Edited::default();
        let none = BTreeMap::new();
        let context = context(&index, &edited, &none);
        for shape in [Shape::Default, Shape::Whole] {
            let (ops, _) = drop_ops(&context, &[(key("m1", "p2"), shape)]);
            assert!(
                !ops.contains(&EditOp::Drop {
                    mid: "m1".into(),
                    part: Some("p2".into())
                }),
                "{shape:?} dropped the call that ends the request"
            );
            assert!(
                ops.iter()
                    .any(|op| matches!(op, EditOp::Replace { field, .. } if field == "output")),
                "{shape:?} should replace the call's output instead"
            );
        }
    }

    #[test]
    fn contract_update_system_note_after_tool_result_keeps_the_call() {
        // In the neutral transcript a Tool part contains both the assistant
        // call and its user-role result. The empty user row renders nothing.
        let mut call = read(2, 4_000);
        if let PartBody::Tool(tool) = &mut call.body {
            tool.input = json!({"pattern": "x".repeat(2_000)}).into();
        }
        let mut index = Index::default();
        index.extend([
            entry(1, Role::Assistant, vec![call]),
            entry(2, Role::User, vec![]),
            entry(
                3,
                Role::System,
                vec![part(
                    "note",
                    None,
                    Seal::None,
                    PartBody::Text {
                        text: "turn instruction".into(),
                    },
                )],
            ),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let context = context(&index, &edited, &none);
        for shape in [Shape::Default, Shape::Whole] {
            let (ops, _) = drop_ops(&context, &[(key("m1", "p2"), shape)]);
            assert!(
                !ops.iter().any(|op| matches!(op, EditOp::Drop { .. })),
                "{ops:?}"
            );
            assert!(ops
                .iter()
                .any(|op| matches!(op, EditOp::Replace { field, .. } if field == "output")));
        }
    }

    /// Values the contract may add later are carried unchanged (compaction contract W1.5): a tool
    /// call whose status ck-mc doesn't know counts as running, and no lane
    /// edits a part of a kind, or in an entry of a role, it doesn't know.
    #[test]
    fn parts_ck_mc_does_not_know_are_never_edited() {
        let mut queued = read(2, 4_000);
        if let PartBody::Tool(tool) = &mut queued.body {
            tool.status = ToolStatus::Unknown("queued".into());
        }
        let hologram = part(
            "p3",
            None,
            Seal::None,
            PartBody::Unknown {
                name: "hologram".into(),
                fields: serde_json::Map::new(),
            },
        );
        let developer_text = part(
            "p4",
            Some(4),
            Seal::None,
            PartBody::Text {
                text: "Use tabs.".into(),
            },
        );
        let mut index = Index::default();
        index.extend([
            entry(
                1,
                Role::User,
                vec![part(
                    "p1",
                    Some(1),
                    Seal::None,
                    PartBody::Text { text: "Go.".into() },
                )],
            ),
            entry(2, Role::Assistant, vec![queued, hologram]),
            entry(3, Role::Unknown("developer".into()), vec![developer_text]),
            entry(
                4,
                Role::User,
                vec![part(
                    "p5",
                    Some(5),
                    Seal::None,
                    PartBody::Text {
                        text: "Next.".into(),
                    },
                )],
            ),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let context = context(&index, &edited, &none);
        let (ops, covered) = drop_ops(
            &context,
            &[
                (key("m2", "p2"), Shape::Default),
                (key("m2", "p3"), Shape::Default),
                (key("m3", "p4"), Shape::Default),
            ],
        );
        assert!(ops.is_empty() && covered.is_empty(), "{ops:?}");
    }

    #[test]
    fn a_running_tool_call_is_not_dropped_and_its_drop_waits() {
        let mut running = read(2, 4_000);
        if let PartBody::Tool(tool) = &mut running.body {
            tool.status = ToolStatus::Running;
            tool.output_bytes = None;
        }
        let mut index = Index::default();
        index.extend([
            entry(1, Role::User, vec![]),
            entry(2, Role::Assistant, vec![running]),
        ]);
        let edited = Edited::default();
        let none = BTreeMap::new();
        let (ops, covered) = drop_ops(
            &context(&index, &edited, &none),
            &[(key("m2", "p2"), Shape::Default)],
        );
        // Not covered, so a queued drop of it stays queued.
        assert!(ops.is_empty() && covered.is_empty(), "{ops:?}");
    }

    #[test]
    fn a_part_two_lanes_want_keeps_the_first_lanes_shape() {
        // The call `m3/p4` (numbered 4) is recent, has a small input and is
        // not at the end: a default drop keeps the call with a placeholder
        // result, a whole drop removes it.
        let index = index();
        let edited = Edited::default();
        let none = BTreeMap::new();
        let context = context(&index, &edited, &none);
        let part = key("m3", "p4");
        let (ops, _) = drop_ops(
            &context,
            &[(part.clone(), Shape::Default), (part.clone(), Shape::Whole)],
        );
        assert!(
            matches!(ops.as_slice(), [EditOp::Replace { field, .. }] if field == "output"),
            "{ops:?}"
        );
        let (ops, _) = drop_ops(
            &context,
            &[(part.clone(), Shape::Whole), (part, Shape::Default)],
        );
        assert!(
            matches!(ops.as_slice(), [EditOp::Drop { part: Some(_), .. }]),
            "{ops:?}"
        );
    }

    #[test]
    fn the_protected_tail_default_follows_the_standalone_table() {
        for (usable, expected) in [
            (100_000, 8_000),
            (200_000, 16_000),
            (372_000, 18_600),
            (872_000, 43_600),
            (1_000_000, 50_000),
            (2_000_000, 64_000),
        ] {
            assert_eq!(default_protected_tokens(usable), expected, "{usable}");
        }
    }

    #[test]
    fn an_edit_marker_keeps_paths_and_the_start_of_long_diffs() {
        let long = "x".repeat(41);
        assert_eq!(
            edit_marker("oldString", &json!(long)).unwrap(),
            format!("{}...[truncated]", "x".repeat(40))
        );
        assert_eq!(edit_marker("oldString", &json!("x".repeat(40))), None);
        assert_eq!(edit_marker("filePath", &json!(long)), None);
        assert_eq!(
            edit_marker("content", &json!(format!("{long}...[truncated]"))),
            None
        );
        // 39 units, then an emoji that is two UTF-16 units: the cut steps back
        // rather than split it.
        let emoji = format!("{}😀tail", "x".repeat(39));
        assert_eq!(
            edit_marker("newString", &json!(emoji)).unwrap(),
            format!("{}...[truncated]", "x".repeat(39))
        );
    }
}

#[cfg(test)]
#[path = "reasoning_fallback_tests.rs"]
mod reasoning_fallback_tests;
