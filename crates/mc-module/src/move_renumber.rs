//! Converting the message numbers the standalone plugin stored for a session
//! to the runner's numbering, as part of moving the session in.
//!
//! The standalone plugin and the runner number a transcript's messages
//! differently. On OpenCode 1 the plugin counts every message row except a
//! finished compaction summary (`summary: true` with `finish: "stop"`), so it
//! counts the message that opens a compaction. The runner counts the
//! compaction contract's entries, which leave out both rows of a completed
//! compaction pair. After a session's first compaction every number the
//! plugin stored is therefore off by one or more from the runner's. A moved
//! session keeps one numbering for its whole life, so the move rewrites every
//! number Magic Context stored for it, message by message, before anything
//! reads them.
//!
//! The runner's move tool sends every message row of the session's active
//! path in host order, each with the runner's entry number (none for a marker
//! row) and whether it is a finished summary. From that list this module
//! rebuilds the plugin's numbering and maps each stored number through the
//! message it named:
//! - a range (a summary, a search chunk, a cited fact block, a user-memory or
//!   primer source) maps to the entries of the messages it covers, from the
//!   first to the last; a range that covers only marker rows can't be mapped,
//!   and the move refuses (`summary_covers_no_runner_entry` for summaries,
//!   `ordinal_unmapped` for other ranges) and changes nothing. When a chat
//!   moves to another program, such a summary shares the entry before it
//!   instead (`Numbering::shared_entry`);
//! - a position in the session (a note's anchor, the search indexer's
//!   progress) maps to the last entry at or before it;
//! - a search-index row names its message id, and moves to that message's
//!   entry; a row for a marker row, or for a message no longer on the active
//!   path, is removed, since there is nothing there to expand.
//!
//! A summary also stores the ids of its first and last messages. If they
//! don't name the messages the transcript has at those numbers, the stored
//! numbering doesn't belong to this transcript, and the move refuses
//! (`ordinal_mismatch`).
//! An id that the transcript has nowhere is replaced instead when the exact
//! ids around it prove its place (`Numbering::summary_boundary_is_pinned`).
//! Endpoints on rows the runner left out move inward to the first and last
//! covered entries, including their ids, so a later transcript check can
//! still find the summary's boundaries.
//!
//! A session can also move across hosts: its OpenCode 1 store is converted to
//! OpenCode 2, and the runner numbers the converted rows. The conversion keeps
//! each message's id and order, drops some rows (a compaction pair becomes one
//! marker row; an unfinished opener and a delegated-task prompt with its answer
//! vanish), and adds a few with new ids (a `synthetic` row right after a user
//! message that also carried system-added text, a trailing `system` notice).
//! The list then holds the OpenCode 1 rows in their order, each with the entry
//! of the converted row of the same id (none when it has none), and the added
//! rows in place, marked `added`. The plugin never numbered an added row, so it
//! counts as part of the message before it: a range or position that reaches
//! that message reaches its added rows too, and a summary ending there doesn't
//! leave the added text raw after the cut.
//!
//! On Pi the plugin numbers the journal entries of the session's active
//! branch by its own rule (see [`Numbering::pi`]): it folds tool results into
//! the user message after them and skips the entries the runner adds to its
//! count (custom messages, branch summaries, tool results without a call id).
//! The list then holds every journal entry of the branch with its kind, and
//! each skipped or folded entry belongs to the message the plugin put it in.
//!
//! The rewrite and its marker, which carries the numbering's checksum,
//! commit in one transaction. A move
//! retried after a later step failed finds the record and doesn't shift the
//! numbers twice; a retry with a different transcript refuses
//! (`renumber_conflict`).
//!
//! Left as they are: records that are history rather than live coordinates
//! (memory change history and journal, summarizer run logs and attempts),
//! and the standalone plugin's own
//! runtime state (session metadata, replay and render caches, its runner
//! admission log). The move's fence retires the plugin on the session, and
//! the module does not read them.

use std::collections::{BTreeMap, HashMap, HashSet};

mod fact_move;
mod search_move;

use cortexkit_role_compaction::read::Cursor;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::storage_name::{StorageId, StorageName};

pub(crate) use mc_db::context_db::detached_summary;

/// One message row of the session's active path, in host order, as the
/// runner's move tool sends it.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct HostMessage {
    pub mid: String,
    /// The stored source id when it differs from the destination id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_mid: Option<String>,
    /// The numbered destination message that carries an omitted row's text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into: Option<u64>,
    /// The runner's entry number for the row, or none for a marker row.
    pub entry: Option<u64>,
    /// The source runner's ordinal. An explicit null means that runner did
    /// not number the row; omission is only valid for standalone-plugin moves.
    #[serde(
        default,
        deserialize_with = "source_entry",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_entry: Option<Option<u64>>,
    /// Whether the standalone plugin leaves the row out of its numbering:
    /// exactly `summary: true` with `finish: "stop"`, error or not. This is
    /// the plugin's rule, not the runner's marker rule (that one is `entry`
    /// being none): a summary that stopped for another reason counts for the
    /// plugin, and marking it here would shift every later number.
    #[serde(default)]
    pub finished_summary: bool,
    /// A row the host added when converting the store, which the standalone
    /// plugin never saw or numbered (see the module comment). It belongs to
    /// the message before it.
    #[serde(default)]
    pub added: bool,
    /// On Pi, what the journal entry is. The Pi plugin's numbering depends on
    /// it (see [`Numbering::pi`]); OpenCode rows leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi: Option<PiRow>,
    /// Numbers the destination assigned, keyed by zero-based position in `parts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numbers: Vec<PartNumber>,
    /// All destination parts in order, including parts that take no number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<HostPart>,
    /// The source position of each kept part. A null element has no old
    /// position; an absent map uses the destination positions unchanged.
    #[serde(
        default,
        deserialize_with = "source_parts",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_parts: Option<Vec<Option<usize>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PartNumber {
    pub part: usize,
    pub number: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct HostPart {
    /// The list's opaque part key, not its position in the row or its edit id.
    pub part: String,
    /// The runner's native view target, absent for parts a view cannot name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_id: Option<String>,
    /// The runner's digest of the installed part. A replacement needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<cortexkit_role_compaction::Digest>,
    /// Unknown kinds still occupy a position in the destination parts array.
    pub kind: String,
    /// Zero-based ordinal among source text blocks (including empty ones),
    /// supplied for Pi and Oh My Pi imports independently of the content index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_ordinal: Option<usize>,
    #[serde(default)]
    pub empty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default)]
    pub signed: bool,
}

impl HostPart {
    pub(crate) fn view_id(&self) -> Option<&str> {
        self.edit_id.as_deref().filter(|id| !id.is_empty())
    }
}

impl HostMessage {
    /// Pairs every destination part with its position in the source message.
    /// An incomplete map cannot fall back to identity: a drop could hit a different part.
    pub fn parts_with_source_positions(
        &self,
    ) -> Option<impl ExactSizeIterator<Item = (Option<usize>, &HostPart)>> {
        let positions = self.source_parts.as_deref();
        if positions.is_some_and(|indices| indices.len() != self.parts.len()) {
            return None;
        }
        Some(self.parts.iter().enumerate().map(move |(index, part)| {
            (
                positions.map_or(Some(index), |indices| indices[index]),
                part,
            )
        }))
    }
}

fn source_parts<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Option<usize>>>, D::Error> {
    <Vec<Option<usize>> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

fn source_entry<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<u64>>, D::Error> {
    <Option<u64> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

// Match the original HostMessage JSON (including field order) for persisted
// move receipts. Adding import part metadata must not look like a renumber.
#[derive(serde::Serialize)]
struct RunnerNumberingRow<'a> {
    mid: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_mid: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merged_into: Option<u64>,
    entry: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_entry: Option<Option<u64>>,
    finished_summary: bool,
    added: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pi: Option<&'a PiRow>,
}

struct RunnerNumberingRows<'a>(&'a [HostMessage]);

impl serde::Serialize for RunnerNumberingRows<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|message| RunnerNumberingRow {
            mid: &message.mid,
            source_mid: message.source_mid.as_deref(),
            merged_into: message.merged_into,
            entry: message.entry,
            source_entry: message.source_entry,
            finished_summary: message.finished_summary,
            added: message.added,
            pi: message.pi.as_ref(),
        }))
    }
}

/// One message row of an OpenCode 1 session in the standalone plugin's
/// order (`time_created`, then id), read from a copy of the OpenCode 1 store
/// when the session moves to OpenCode 2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenCode1Row {
    pub mid: String,
    /// `summary: true` with `finish: "stop"`: see
    /// [`HostMessage::finished_summary`].
    pub finished_summary: bool,
}

/// One row of the same session after OpenCode 2 converted the store, in
/// OpenCode 2's order, as the runner lists it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct OpenCode2Row {
    pub id: String,
    /// The runner's entry number; absent for a row that isn't an entry.
    #[serde(default)]
    pub number: Option<u64>,
    /// A compaction marker row (a converted compaction pair).
    #[serde(default)]
    pub compaction: bool,
}

/// The message list for a session moved from OpenCode 1 to OpenCode 2: the
/// OpenCode 1 rows in their order, each with the entry of the converted row
/// of the same id (none when it has none or became a marker row), and every
/// row the conversion added (an id OpenCode 1 doesn't have) right after the
/// row it follows in OpenCode 2, marked `added`.
///
/// Refuses when the two orders disagree on the rows they share, or when the
/// first converted row is an added one (it would belong to no message).
pub fn opencode1_to_2(
    rows: &[OpenCode1Row],
    converted: &[OpenCode2Row],
) -> Result<Vec<HostMessage>, String> {
    let position: HashMap<&str, usize> = rows
        .iter()
        .enumerate()
        .map(|(at, row)| (row.mid.as_str(), at))
        .collect();
    let entry_of = |row: &OpenCode2Row| row.number.filter(|_| !row.compaction);
    let mut entries: HashMap<&str, Option<u64>> = HashMap::new();
    let mut added: Vec<Vec<HostMessage>> = vec![Vec::new(); rows.len()];
    let mut last: Option<usize> = None;
    for row in converted {
        match position.get(row.id.as_str()) {
            Some(&at) => {
                if last.is_some_and(|last| at <= last) {
                    return Err(format!(
                        "order_differs: OpenCode 2 has {} after a row OpenCode 1 has after it",
                        row.id
                    ));
                }
                last = Some(at);
                entries.insert(row.id.as_str(), entry_of(row));
            }
            None => {
                let Some(at) = last else {
                    return Err(format!(
                        "added_row_first: {} has no OpenCode 1 message before it",
                        row.id
                    ));
                };
                added[at].push(HostMessage {
                    mid: row.id.clone(),
                    entry: entry_of(row),
                    source_entry: None,
                    source_mid: None,
                    merged_into: None,
                    finished_summary: false,
                    added: true,
                    numbers: Vec::new(),
                    pi: None,
                    parts: Vec::new(),
                    source_parts: None,
                });
            }
        }
    }
    Ok(rows
        .iter()
        .zip(added)
        .flat_map(|(row, extra)| {
            std::iter::once(HostMessage {
                mid: row.mid.clone(),
                entry: entries.get(row.mid.as_str()).copied().flatten(),
                source_entry: None,
                source_mid: None,
                merged_into: None,
                finished_summary: row.finished_summary,
                added: false,
                numbers: Vec::new(),
                pi: None,
                parts: Vec::new(),
                source_parts: None,
            })
            .chain(extra)
        })
        .collect())
}

/// A Pi journal entry's kind, as the runner's move tool reads it from the
/// session file.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PiRow {
    /// The entry's `type`: `message`, `custom_message`, `branch_summary`,
    /// `compaction`, `model_change` and so on.
    #[serde(rename = "type")]
    pub kind: String,
    /// A `message` entry's `message.role`: `user`, `assistant`, `toolResult`,
    /// or another role such as `bashExecution`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Whether a `toolResult` carries a non-empty `toolCallId`.
    #[serde(default)]
    pub has_tool_call_id: bool,
}

/// The id the Pi plugin gives the user message it makes up for a run of tool
/// results with no user message after them: this prefix and the first
/// result's entry id (`SYNTH_USER_ID_PREFIX` in the Pi plugin).
const PI_SYNTHETIC_USER_PREFIX: &str = "synth-user-";

/// One message the plugin numbered, with the entries it has on the runner.
#[derive(Debug)]
struct Numbered {
    /// Empty for a number the plugin kept for a message its branch walk no
    /// longer reached (a Pi session whose file lost entries; see
    /// [`Numbering::align_pi`]).
    mid: String,
    /// The entry of the row with this message's id.
    entry: Option<u64>,
    /// The first and last entries of the rows that make up this message: its
    /// own row, the rows added after it, and on Pi the tool results folded
    /// into it.
    first: Option<u64>,
    through: Option<u64>,
}

impl Numbered {
    fn new(mid: impl Into<String>, entry: Option<u64>) -> Self {
        Self {
            mid: mid.into(),
            entry,
            first: entry,
            through: entry,
        }
    }

    fn covers(&mut self, entry: Option<u64>) {
        let Some(entry) = entry else { return };
        self.first = Some(self.first.map_or(entry, |first| first.min(entry)));
        self.through = Some(self.through.map_or(entry, |through| through.max(entry)));
    }
}

/// The plugin's numbering of a transcript next to the runner's.
#[derive(Debug)]
pub struct Numbering {
    /// For each plugin number (index + 1): the message and its entries.
    by_plugin: Vec<Numbered>,
    /// Whether any row was added by a store conversion.
    has_added: bool,
    /// Every message row on the active path: its entry, or none for a marker.
    by_mid: HashMap<String, Option<u64>>,
    /// Source-only membership for unnumbered rows omitted from a translated map.
    source_marker_mids: HashSet<String>,
    /// Destination ids validated separately when the list translates ids.
    destination_ids: HashMap<String, Option<u64>>,
    /// Only actual runner rows, not the virtual ids made by the Pi plugin.
    runner_mids: HashMap<u64, String>,
    checksum: String,
    alignment_warnings: Vec<String>,
    /// Runner ordinals need not equal the row's position in the move list.
    source_ordinals: Option<HashMap<i64, usize>>,
    source_ordinal_bounds: Option<(i64, i64)>,
    /// The newest destination ordinal when the translated guard is active.
    translated_newest: Option<u64>,
    source_by_mid: HashMap<String, i64>,
    merged: HashMap<i64, u64>,
    changes_ids: bool,
    /// The last closed message, for a list with closed history only: 0 when
    /// nothing of the chat is closed yet. The messages up to it keep their
    /// numbers without a row each.
    closed_through: Option<i64>,
    /// The last entry a summary may claim ([`Numbering::summary_range`]).
    summary_limit: Option<i64>,
}

pub(crate) type PiSummaryRange = (i64, i64, i64, String, String);

/// A slot in the standalone plugin's numbering, in plugin ordinal order.
pub(crate) struct PluginSlot<'a> {
    pub mid: &'a str,
    pub entry: Option<u64>,
    pub first: Option<u64>,
    pub through: Option<u64>,
}

impl Numbering {
    /// Map a runner's ordinals through the message list. Added rows belong
    /// to the source row immediately before them, including its summary cut.
    pub fn runner(messages: &[HostMessage], newest: &Cursor) -> Result<Self, String> {
        Self::runner_for_move(messages, newest, false)
    }

    pub(crate) fn runner_for_move(
        messages: &[HostMessage],
        newest: &Cursor,
        changes_name: bool,
    ) -> Result<Self, String> {
        Self::runner_rows(messages, newest, changes_name, None)
    }

    pub(crate) fn runner_closed(
        messages: &[HostMessage],
        newest: &Cursor,
        border: Option<&crate::move_in::closed::SealedThrough>,
        checksum: &str,
    ) -> Result<Self, String> {
        let through = border.map_or(0, |border| border.ordinal);
        let mut numbering = Self::runner_rows(messages, newest, true, Some(through))?;
        if let Some(border) = border {
            numbering
                .runner_mids
                .insert(border.ordinal, border.mid.clone());
        }
        numbering.checksum = checksum.to_owned();
        Ok(numbering)
    }

    fn runner_rows(
        messages: &[HostMessage],
        newest: &Cursor,
        changes_name: bool,
        closed_through: Option<u64>,
    ) -> Result<Self, String> {
        let mut by_plugin: Vec<Numbered> = Vec::new();
        let mut source_ordinals = HashMap::new();
        let mut source_by_mid = HashMap::new();
        let mut merged = HashMap::new();
        let mut by_mid = HashMap::new();
        let mut source_marker_mids = HashSet::new();
        let translates_ids = messages.iter().any(|message| {
            message.source_mid.is_some()
                || (closed_through.is_some() && message.merged_into.is_some())
        });
        let own_entries: HashSet<u64> = messages
            .iter()
            .filter(|row| !row.added)
            .filter_map(|row| row.entry)
            .collect();
        let mut destination_ids = HashMap::new();
        let mut last_entry = closed_through.unwrap_or(0);
        let mut last_source = last_entry;
        let mut owner: Option<usize> = None;
        for message in messages {
            let before = last_entry;
            if translates_ids {
                if message.entry.is_some() {
                    check_row(&mut destination_ids, &mut last_entry, message)?;
                }
            } else {
                check_row(&mut by_mid, &mut last_entry, message)?;
            }
            if message.entry.is_some() && last_entry != before + 1 {
                return Err(format!(
                    "invalid_messages: missing target entry {}",
                    before + 1
                ));
            }
            let source = message.source_entry.ok_or_else(|| {
                format!("invalid_messages: {} is missing source_entry", message.mid)
            })?;
            let source_mid = message.source_mid.as_deref().unwrap_or(&message.mid);
            if let Some(entry) = message.merged_into {
                if message.entry.is_some()
                    || source.is_none()
                    || message.added
                    || !own_entries.contains(&entry)
                {
                    return Err(format!("invalid_messages: {} cannot merge into destination entry {entry}; merged rows need a source entry, no destination entry of their own, and a numbered non-added target", message.mid));
                }
            }
            if source.is_none() && message.source_mid.is_some() {
                return Err(format!(
                    "invalid_messages: {} has source_mid but no source entry",
                    message.mid
                ));
            }
            if message.added {
                if source.is_some()
                    || message.entry.is_none()
                    || (owner.is_none() && closed_through.is_none())
                {
                    return Err(format!("invalid_messages: added row {} must follow a source entry and have only a target entry", message.mid));
                }
                if let Some(owner) = owner {
                    by_plugin[owner].covers(message.entry);
                }
            } else if let Some(source) = source {
                if source <= last_source || source > i64::MAX as u64 {
                    return Err(
                        "invalid_messages: source entries must be positive and rise in host order"
                            .into(),
                    );
                }
                if translates_ids
                    && by_mid
                        .insert(source_mid.to_owned(), message.entry)
                        .is_some()
                {
                    return Err(format!(
                        "invalid_messages: source message {source_mid} is listed twice"
                    ));
                }
                last_source = source;
                source_ordinals.insert(source as i64, by_plugin.len());
                if changes_name || translates_ids {
                    source_by_mid.insert(source_mid.to_owned(), source as i64);
                }
                if let Some(entry) = message.merged_into {
                    merged.insert(source as i64, entry);
                }
                owner = Some(by_plugin.len());
                let mut numbered = Numbered::new(source_mid, message.entry);
                if closed_through.is_some() {
                    if let Some(first) = message.merged_into {
                        numbered.covers(Some(first));
                        numbered.covers(Some(last_entry));
                    }
                }
                by_plugin.push(numbered);
            } else if closed_through.is_some() && message.entry.is_some() {
                let owner = owner
                    .ok_or("invalid_messages: a continued destination row has no source owner")?;
                by_plugin[owner].covers(message.entry);
            } else {
                if translates_ids {
                    source_marker_mids.insert(source_mid.to_owned());
                }
                owner = None;
            }
        }
        match messages
            .iter()
            .rev()
            .find(|message| message.entry.is_some())
        {
            Some(last) if last.mid == newest.mid && last.entry == Some(newest.ordinal) => {}
            _ => return Err(not_at_newest(newest)),
        }
        let source_ordinal_bounds = source_ordinals
            .keys()
            .min()
            .map(|&first| (first, last_source as i64));
        Ok(Self {
            by_plugin,
            has_added: messages.iter().any(|message| message.added),
            by_mid,
            source_marker_mids,
            destination_ids,
            runner_mids: runner_mids(messages),
            checksum: Self::runner_checksum(messages),
            alignment_warnings: Vec::new(),
            source_ordinals: Some(source_ordinals),
            source_ordinal_bounds,
            translated_newest: (changes_name || translates_ids).then_some(newest.ordinal),
            source_by_mid,
            merged,
            changes_ids: translates_ids,
            closed_through: closed_through.map(|through| through as i64),
            summary_limit: None,
        })
    }

    pub(crate) fn runner_checksum(messages: &[HostMessage]) -> String {
        format!(
            "runner:{:x}",
            Sha256::digest(
                serde_json::to_vec(&RunnerNumberingRows(messages)).expect("message rows serialize")
            )
        )
    }

    /// The OpenCode 1 plugin's numbering of `messages`, which must end at the
    /// transcript's newest message `newest`.
    pub fn opencode(messages: &[HostMessage], newest: &Cursor) -> Result<Self, String> {
        let mut by_plugin: Vec<Numbered> = Vec::new();
        let mut by_mid = HashMap::new();
        let mut last_entry = 0;
        let mut has_added = false;
        for message in messages {
            check_row(&mut by_mid, &mut last_entry, message)?;
            if message.added {
                if message.finished_summary {
                    return Err(format!(
                        "invalid_messages: added row {} can't be a finished summary",
                        message.mid
                    ));
                }
                has_added = true;
                // An added row before the first numbered message belongs to
                // nothing the plugin stored.
                if let Some(owner) = by_plugin.last_mut() {
                    owner.covers(message.entry);
                }
            } else if message.finished_summary {
                // The plugin gave this row no number. A runner that keeps it
                // as an entry (Broca's import does; OpenCode 2 makes it a
                // marker with no entry) still has it inside the summarized
                // history, so it belongs to the message before it, as an
                // added row does. Left unowned, it would sit between two
                // moved summaries with neither covering it.
                if let Some(owner) = by_plugin.last_mut() {
                    owner.covers(message.entry);
                }
            } else {
                by_plugin.push(Numbered::new(&message.mid, message.entry));
            }
        }
        // Rows after the newest entry are ones the runner left out: OpenCode 2's
        // conversion drops an assistant step that ended with no content, and a
        // session can end in such steps. The plugin numbered them, and its
        // summaries may end on one; `position` maps them to the last entry.
        let last_entry = messages
            .iter()
            .rev()
            .find(|message| message.entry.is_some());
        match last_entry {
            Some(last) if last.mid == newest.mid && last.entry == Some(newest.ordinal) => {}
            _ => return Err(not_at_newest(newest)),
        }
        Ok(Self {
            by_plugin,
            has_added,
            by_mid,
            source_marker_mids: HashSet::new(),
            destination_ids: HashMap::new(),
            runner_mids: runner_mids(messages),
            checksum: checksum(messages),
            alignment_warnings: Vec::new(),
            source_ordinals: None,
            source_ordinal_bounds: None,
            translated_newest: None,
            source_by_mid: HashMap::new(),
            merged: HashMap::new(),
            changes_ids: false,
            closed_through: None,
            summary_limit: None,
        })
    }

    /// The Pi plugin's numbering of `messages`: every journal entry on the
    /// session's active branch, root to leaf. The plugin numbers only
    /// `message` entries, from 1, as it walks the branch (`read-session-pi.ts`):
    /// - a `user` or `assistant` message takes the next number, and so does a
    ///   message of any other role (such as `bashExecution`);
    /// - a `toolResult` with a call id takes none of its own: it folds into the
    ///   next `user` message, or, when an `assistant` message or the branch's
    ///   end comes first, into a user message the plugin makes up for the run
    ///   (`synth-user-` and the run's first result id), numbered just before
    ///   that assistant;
    /// - a `toolResult` without a call id is skipped.
    ///
    /// The runner also counts `custom_message` and `branch_summary` entries
    /// and each tool result on its own. A row the plugin skipped belongs to
    /// the message before it, as an added row does on OpenCode, and a folded
    /// result belongs to the message it folds into, so a stored range still
    /// covers exactly what the plugin summarized.
    ///
    /// The list must end, ignoring rows without an entry, at the transcript's
    /// newest message `newest`.
    pub fn pi(messages: &[HostMessage], newest: &Cursor) -> Result<Self, String> {
        let mut by_plugin: Vec<Numbered> = Vec::new();
        let mut by_mid = HashMap::new();
        let mut last_entry = 0;
        // A run of tool results waiting for the message it folds into.
        let mut results: Option<Numbered> = None;
        for message in messages {
            check_row(&mut by_mid, &mut last_entry, message)?;
            let Some(row) = &message.pi else {
                return Err(format!(
                    "invalid_messages: Pi row {} doesn't say what journal entry it is",
                    message.mid
                ));
            };
            if message.added || message.finished_summary {
                return Err(format!(
                    "invalid_messages: Pi row {} can't be an added row or a finished summary",
                    message.mid
                ));
            }
            let skipped = |by_plugin: &mut Vec<Numbered>| {
                if let Some(owner) = by_plugin.last_mut() {
                    owner.covers(message.entry);
                }
            };
            if row.kind != "message" {
                skipped(&mut by_plugin);
                continue;
            }
            match row.role.as_deref() {
                Some("toolResult") if row.has_tool_call_id => results
                    .get_or_insert_with(|| {
                        Numbered::new(
                            format!("{PI_SYNTHETIC_USER_PREFIX}{}", message.mid),
                            message.entry,
                        )
                    })
                    .covers(message.entry),
                Some("toolResult") => skipped(&mut by_plugin),
                Some("user") => {
                    let mut user = Numbered::new(&message.mid, message.entry);
                    if let Some(run) = results.take() {
                        user.covers(run.first);
                        user.covers(run.through);
                    }
                    by_plugin.push(user);
                }
                Some("assistant") => {
                    by_plugin.extend(results.take());
                    by_plugin.push(Numbered::new(&message.mid, message.entry));
                }
                // Any other role keeps its number; a pending run of results
                // still folds into the next user or assistant turn.
                _ => by_plugin.push(Numbered::new(&message.mid, message.entry)),
            }
        }
        by_plugin.extend(results.take());
        for numbered in &by_plugin {
            if numbered.mid.starts_with(PI_SYNTHETIC_USER_PREFIX) {
                by_mid.insert(numbered.mid.clone(), numbered.entry);
            }
        }
        match messages
            .iter()
            .rev()
            .find(|message| message.entry.is_some())
        {
            Some(last) if last.mid == newest.mid && last.entry == Some(newest.ordinal) => {}
            _ => return Err(not_at_newest(newest)),
        }
        Ok(Self {
            by_plugin,
            has_added: false,
            by_mid,
            source_marker_mids: HashSet::new(),
            destination_ids: HashMap::new(),
            runner_mids: runner_mids(messages),
            checksum: checksum(messages),
            alignment_warnings: Vec::new(),
            source_ordinals: None,
            source_ordinal_bounds: None,
            translated_newest: None,
            source_by_mid: HashMap::new(),
            merged: HashMap::new(),
            changes_ids: false,
            closed_through: None,
            summary_limit: None,
        })
    }

    /// Line the Pi numbering up with the numbers stored for `session`. A Pi
    /// session file can lose entries at the front or in the middle. Summary
    /// ids anchor the surviving messages, and each increase in their stored
    /// number minus branch position reserves slots for unreachable messages.
    /// Only missing-message source rows inside a summary can locate an
    /// internal loss exactly; other source ordinals may be stale. Without
    /// that evidence, the slots go just before the summary's end, with a
    /// warning. Unplaceable or decreasing anchors refuse (`ordinal_unanchored`).
    pub fn align_pi(self, conn: &Connection, harness: &str, session: &str) -> Result<Self, String> {
        self.align_pi_summaries(conn, harness, session, || {
            conn.prepare(
                "SELECT sequence, start_message, end_message, start_message_id, end_message_id
                 FROM compartments WHERE session_id = ?1 AND harness = ?2
                 ORDER BY sequence",
            )
            .and_then(|mut statement| {
                statement
                    .query_map(params![session, harness], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        ))
                    })?
                    .collect()
            })
            .map_err(|error| format!("ordinal_unanchored: summaries of {session}: {error}"))
        })
    }

    /// [`Self::align_pi`] for the summaries the caller names, in sequence
    /// order. An import leaves some stored summaries out, and those must not
    /// anchor the numbering of the ones it keeps. `summaries` runs only when
    /// the session's numbers were not converted already.
    pub(crate) fn align_pi_summaries(
        mut self,
        conn: &Connection,
        harness: &str,
        session: &str,
        summaries: impl FnOnce() -> Result<Vec<PiSummaryRange>, String>,
    ) -> Result<Self, String> {
        // A failed later move step may leave already-renumbered summaries.
        // They are runner coordinates, not anchors for the plugin numbering.
        let done: Option<String> = conn
            .query_row(
                "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                params![record_key(harness, session)],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(done) = done.filter(|text| {
            serde_json::from_str::<Value>(text).is_ok_and(|record| record["state"] != "staging")
        }) {
            let record: Value = serde_json::from_str(&done).unwrap_or(Value::Null);
            if record["checksum"].as_str() != Some(self.checksum.as_str()) {
                return Err(format!(
                    "renumber_conflict: {session}'s numbers were already converted from a different transcript"
                ));
            }
            self.alignment_warnings =
                serde_json::from_value(record["alignment_warnings"].clone()).unwrap_or_default();
            return Ok(self);
        }
        let rows = summaries()?;
        self.align_pi_ranges(&rows, session, |after, before| {
            conn.prepare(
                "SELECT message_ordinal, message_id FROM message_history_source
                 WHERE session_id = ?1 AND harness = ?2
                   AND message_ordinal > ?3 AND message_ordinal < ?4
                 ORDER BY message_ordinal",
            )?
            .query_map(params![session, harness, after, before], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect()
        })
    }

    /// Align inputs expressed in the same coordinate system as the list.
    /// Import can subtract an OMP reset offset without rewriting stored ranges
    /// or allocating a slot for every message before the reset.
    pub(crate) fn align_pi_ranges(
        mut self,
        rows: &[PiSummaryRange],
        session: &str,
        mut provenance_between: impl FnMut(i64, i64) -> rusqlite::Result<Vec<(i64, String)>>,
    ) -> Result<Self, String> {
        let places: HashMap<&str, i64> = self
            .by_plugin
            .iter()
            .enumerate()
            .map(|(index, numbered)| (numbered.mid.as_str(), index as i64 + 1))
            .collect();
        let mut previous_end = 0;
        let mut anchors = Vec::new();
        let mut missing_endpoints = Vec::new();
        for (sequence, start, end, start_id, end_id) in rows {
            if *start <= previous_end || end < start {
                return Err(format!(
                    "ordinal_unanchored: summary {sequence} of {session}: stored ranges must rise without overlap"
                ));
            }
            for (stored, mid) in [(*start, start_id), (*end, end_id)] {
                if let Some(&branch) = places.get(mid.as_str()) {
                    anchors.push((*sequence, stored, branch));
                } else {
                    missing_endpoints.push((*sequence, stored, mid));
                }
            }
            previous_end = *end;
        }
        if !rows.is_empty() && anchors.is_empty() {
            return Err(format!(
                "ordinal_unanchored: summaries of {session} have no message ids on the branch"
            ));
        }
        let mut slots = Vec::new();
        let mut previous: Option<(i64, i64, i64)> = None;
        let mut offset = 0;
        for (sequence, stored, branch) in anchors {
            let invalid = |reason: &str| {
                format!("ordinal_unanchored: summary {sequence} of {session}: {reason}")
            };
            let next_offset = stored
                .checked_sub(branch)
                .ok_or_else(|| invalid("offset is not a whole nonnegative number of slots"))?;
            if next_offset < offset {
                return Err(invalid(&format!(
                    "offset decreases from {offset} to {next_offset} at stored number {stored}"
                )));
            }
            let step = next_offset - offset;
            if let Some((_, last_stored, last_branch)) = previous {
                if (stored > last_stored && branch <= last_branch)
                    || (stored == last_stored && branch != last_branch)
                {
                    return Err(invalid("message ids do not rise in branch order"));
                }
            }
            if step > 0 {
                let Some((last_sequence, last_stored, _)) = previous else {
                    // Before any surviving anchor, preserve the plugin's
                    // unreachable prefix, including missing summary endpoints.
                    slots.extend(1..=step);
                    offset = next_offset;
                    previous = Some((sequence, stored, branch));
                    continue;
                };
                let has_missing_endpoint = missing_endpoints
                    .iter()
                    .any(|(_, ordinal, _)| *ordinal > last_stored && *ordinal < stored);
                if last_sequence != sequence && !has_missing_endpoint {
                    // No summary covers this step: reserve it in the gap,
                    // immediately before the next summary's first message.
                    slots.extend(stored - step..stored);
                    offset = next_offset;
                    previous = Some((sequence, stored, branch));
                    continue;
                }
                let mut missing: Vec<i64> = provenance_between(last_stored, stored)
                    .map_err(|error| invalid(&error.to_string()))?
                    .into_iter()
                    .filter_map(|(ordinal, mid)| {
                        // A source row for a system part names no message.
                        (!mid.is_empty()
                            && !self.by_mid.contains_key(&mid)
                            && rows
                                .iter()
                                .any(|(_, start, end, _, _)| *start <= ordinal && ordinal <= *end))
                        .then_some(ordinal)
                    })
                    .collect();
                if missing.len() as i64 != step || missing.windows(2).any(|pair| pair[0] == pair[1])
                {
                    if has_missing_endpoint {
                        return Err(invalid(
                            "a missing summary endpoint has no exact unreachable slot",
                        ));
                    }
                    missing = (stored - step..stored).collect();
                    self.alignment_warnings.push(format!(
                        "pi_alignment_fallback: summary {sequence} of {session}: placed {step} unreachable slots just before its end at {stored}; missing-message ordinals could not be determined"
                    ));
                }
                slots.extend(missing);
            }
            offset = next_offset;
            previous = Some((sequence, stored, branch));
        }
        let mut aligned = Vec::new();
        aligned
            .try_reserve(self.by_plugin.len().saturating_add(slots.len()))
            .map_err(|error| format!("ordinal_unanchored: {session}: {error}"))?;
        let mut slots = slots.into_iter().peekable();
        for numbered in self.by_plugin {
            while slots.peek() == Some(&(aligned.len() as i64 + 1)) {
                aligned.push(Numbered::new("", None));
                slots.next();
            }
            aligned.push(numbered);
        }
        if slots.next().is_some() {
            return Err(format!(
                "ordinal_unanchored: {session}: unreachable slots fall outside the branch numbering"
            ));
        }
        self.by_plugin = aligned;
        for (sequence, stored, mid) in missing_endpoints {
            if !self.unreachable(stored) {
                return Err(format!(
                    "ordinal_unanchored: summary {sequence} of {session}: message {mid} is not on the branch and has no unreachable slot at {stored}"
                ));
            }
        }
        Ok(self)
    }

    /// Summaries whose internal missing-message positions had to be estimated.
    pub fn alignment_warnings(&self) -> &[String] {
        &self.alignment_warnings
    }

    pub(crate) fn plugin_slots(&self) -> impl ExactSizeIterator<Item = PluginSlot<'_>> {
        self.by_plugin.iter().map(|numbered| PluginSlot {
            mid: &numbered.mid,
            entry: numbered.entry,
            first: numbered.first,
            through: numbered.through,
        })
    }

    pub(crate) fn checksum(&self) -> &str {
        &self.checksum
    }

    pub(crate) fn cut(&self, ordinal: i64) -> Option<(u64, &str)> {
        let entry = self.position(ordinal) as u64;
        self.by_mid
            .iter()
            .find_map(|(mid, &number)| (number == Some(entry)).then_some((entry, mid.as_str())))
    }

    pub(crate) fn translates_ids(&self) -> bool {
        self.translated_newest.is_some()
    }

    pub(crate) fn maps_message_ids(&self) -> bool {
        self.changes_ids || !self.merged.is_empty()
    }

    pub(crate) fn closed_ordinal(&self, ordinal: i64) -> bool {
        (1..=self.closed_through.unwrap_or(0)).contains(&ordinal)
    }

    pub(crate) fn closed_through(&self) -> Option<i64> {
        self.closed_through
    }

    pub(crate) fn preview_summary(
        &self,
        summary: &mut crate::context_db::StoredCompartment,
    ) -> Result<(), String> {
        if detached_summary(
            summary.start_message,
            summary.end_message,
            &summary.start_message_id,
            &summary.end_message_id,
        ) {
            return Ok(());
        }
        let (first, last) = self
            .summary_range(summary.start_message, summary.end_message)
            .ok_or("history_head_unavailable: summary has no mapped range")?;
        summary.start_message_id = self
            .endpoint(summary.start_message, first, &summary.start_message_id)
            .ok_or("history_head_unavailable: summary start has no mapped entry")?
            .to_owned();
        summary.end_message_id = self
            .endpoint(summary.end_message, last, &summary.end_message_id)
            .ok_or("history_head_unavailable: summary end has no mapped entry")?
            .to_owned();
        (summary.start_message, summary.end_message) = (first, last);
        Ok(())
    }

    pub(crate) fn preview_stretch(
        &self,
        stretch: &mut crate::summary::stretch::HistoryStretch,
        before: &[crate::context_db::StoredCompartment],
        after: &[crate::context_db::StoredCompartment],
    ) -> Result<(), String> {
        if !self.runner_numbers_change() {
            return Ok(());
        }
        let range = self
            .summary_range(stretch.first_message, stretch.last_message)
            .ok_or("history_head_unavailable: a valid stretch has no mapped range")?;
        let start = before.partition_point(|summary| summary.sequence < stretch.first_sequence);
        let end = before.partition_point(|summary| summary.sequence <= stretch.last_sequence);
        if (stretch.first_message, stretch.last_message) != range
            || before[start..end]
                .iter()
                .zip(&after[start..end])
                .any(|(before, after)| {
                    (before.start_message, before.end_message)
                        != (after.start_message, after.end_message)
                })
        {
            (stretch.first_message, stretch.last_message) = range;
            stretch.input_fingerprint = crate::summary::stretch::fingerprint(
                &crate::summary::stretch::writer_input(&after[start..end]),
            );
        }
        Ok(())
    }

    fn runner_numbers_change(&self) -> bool {
        self.source_ordinals.as_ref().is_some_and(|sources| {
            sources.iter().any(|(&ordinal, &index)| {
                let row = &self.by_plugin[index];
                row.first != Some(ordinal as u64) || row.through != Some(ordinal as u64)
            })
        })
    }

    fn merged_range(&self, start: i64, end: i64) -> Option<(i64, i64)> {
        let entries = self.merged.iter().filter_map(|(&ordinal, &entry)| {
            (start <= ordinal && ordinal <= end).then_some(entry as i64)
        });
        Some((entries.clone().min()?, entries.max()?))
    }

    fn citation_range(&self, start: i64, end: i64) -> Option<(i64, i64)> {
        self.range(start, end)
            .or_else(|| self.merged_range(start, end))
    }

    fn fallback_range(&self, start: i64, end: i64) -> (i64, i64) {
        self.merged_range(start, end).unwrap_or_else(|| {
            let entry = self.position(start.saturating_sub(1)).max(1);
            (entry, entry)
        })
    }

    pub(crate) fn runner_cut(&self, ordinal: i64) -> Option<(u64, &str)> {
        // A same-id move deliberately keeps its old cut, even through the
        // newest entry. A translated move must leave the newest entry visible.
        let Some(newest) = self.translated_newest else {
            return self.cut(ordinal);
        };
        let entry = (self.position(ordinal) as u64).min(newest.saturating_sub(1));
        self.runner_mids
            .get(&entry)
            .map(|mid| (entry, mid.as_str()))
    }

    pub(crate) fn summary_cuts(
        &self,
        cut: Option<(u64, &str)>,
        source_cut: Option<u64>,
    ) -> SummaryCuts {
        let destination = cut.map_or(0, |(entry, _)| entry);
        // Compare in destination coordinates, including added rows that belong
        // to the source cut's entry. A wrap-up may advance the destination cut,
        // but only its covered entries may disappear from the visible tail.
        let hidden = source_cut.map_or(destination, |source| {
            destination.min(self.position(i64::try_from(source).unwrap_or(i64::MAX)) as u64)
        });
        SummaryCuts {
            destination,
            source: source_cut,
            hidden,
        }
    }

    fn destination_mid(&self, entry: i64) -> Option<&str> {
        self.runner_mids.get(&(entry as u64)).map(String::as_str)
    }

    /// Whether every plugin number already is the runner's.
    fn is_identity(&self) -> bool {
        self.source_ordinals.is_none()
            && !self.has_added
            && self.by_plugin.iter().enumerate().all(|(index, numbered)| {
                let own = Some(index as u64 + 1);
                numbered.entry == own && numbered.first == own && numbered.through == own
            })
    }

    fn at(&self, ordinal: i64) -> Option<&Numbered> {
        if let Some(ordinals) = &self.source_ordinals {
            return ordinals
                .get(&ordinal)
                .and_then(|&index| self.by_plugin.get(index));
        }
        usize::try_from(ordinal)
            .ok()
            .and_then(|ordinal| ordinal.checked_sub(1))
            .and_then(|index| self.by_plugin.get(index))
    }

    /// The message the plugin numbered `ordinal`; none past the transcript or
    /// for a number whose message the branch no longer reaches.
    fn mid(&self, ordinal: i64) -> Option<&str> {
        self.at(ordinal)
            .map(|numbered| numbered.mid.as_str())
            .filter(|mid| !mid.is_empty())
    }

    fn summary_end_matches_owner(
        &self,
        (start, start_id): (i64, &str),
        (end, end_id): (i64, &str),
    ) -> bool {
        // The OpenCode 1 move to Model Runner kept the tool caller's id at
        // the number of its added results entry. The caller must be in the
        // range, and its start must be exact so a shifted transcript refuses.
        self.source_ordinals.is_some()
            && self.mid(start) == Some(start_id)
            && end
                .checked_sub(1)
                .is_some_and(|owner| start <= owner && self.mid(owner) == Some(end_id))
    }

    /// Whether the message that the transcript has at the boundary `side`
    /// (0: first, 1: last) of a summary is the one that the summary means,
    /// although it stored another id. `facing` is the boundary next to it of
    /// the summary before or after.
    fn summary_boundary_is_pinned(
        &self,
        boundaries: [(i64, &str); 2],
        side: usize,
        facing: Option<(i64, &str)>,
    ) -> bool {
        let (ordinal, stored) = boundaries[side];
        let exact = |(ordinal, id): (i64, &str)| self.mid(ordinal) == Some(id);
        let step = if side == 0 { -1 } else { 1 };
        // An id at a different position is evidence of a shift. An absent
        // id can be replaced only if exact ids pin both edges of the range:
        // the facing boundary next to it, and its own opposite boundary. In
        // a summary of one message that is the same message with the same
        // dead id; there the check of the other side asks for the exact
        // boundary beyond it.
        self.source_ordinals.is_some()
            && !self.by_mid.contains_key(stored)
            && !self.source_marker_mids.contains(stored)
            && !self.destination_ids.contains_key(stored)
            && facing.is_some_and(|near| ordinal.checked_add(step) == Some(near.0) && exact(near))
            && (boundaries[0] == boundaries[1] || exact(boundaries[1 - side]))
    }

    /// Whether the plugin kept `ordinal` for a message its branch walk no
    /// longer reaches.
    fn unreachable(&self, ordinal: i64) -> bool {
        self.at(ordinal)
            .is_some_and(|numbered| numbered.mid.is_empty())
    }

    fn missing_interior_source_ordinals(&self) -> u64 {
        match (&self.source_ordinals, self.source_ordinal_bounds) {
            (Some(ordinals), Some((first, last))) => {
                (last - first + 1) as u64 - ordinals.len() as u64
            }
            _ => 0,
        }
    }

    /// Only a gap between listed positions proves the runner omitted a row.
    fn left_out_by_runner(&self, ordinal: i64) -> bool {
        self.source_ordinal_bounds
            .is_some_and(|(first, last)| first < ordinal && ordinal < last)
            && self.at(ordinal).is_none()
    }

    /// The entries of the messages the plugin numbered `start..=end` and of
    /// the rows that belong to them, lowest to highest; none when the range
    /// is outside the transcript or covers no entry. A runner source map can
    /// omit rows inside the range, but it must name both boundaries.
    pub(crate) fn range(&self, start: i64, end: i64) -> Option<(i64, i64)> {
        if start > 0 && end >= start && self.closed_ordinal(start) {
            if self.closed_ordinal(end) {
                return Some((start, end));
            }
            return self
                .range(self.closed_through.unwrap_or(0) + 1, end)
                .map(|(_, last)| (start, last));
        }
        if start < 1 || end < start || self.at(end).is_none() {
            return None;
        }
        if self.source_ordinals.is_some()
            && (end - start >= self.by_plugin.len() as i64 || self.at(start).is_none())
        {
            return None;
        }
        let covered: Vec<&Numbered> = (start..=end).filter_map(|o| self.at(o)).collect();
        let first = covered.iter().filter_map(|numbered| numbered.first).min()?;
        let last = covered
            .iter()
            .filter_map(|numbered| numbered.through)
            .max()?;
        Some((first as i64, last as i64))
    }

    /// Let no summary claim an entry after `entry`, the last one that holds
    /// only summarized messages.
    pub(crate) fn limit_summaries(&mut self, entry: u64) {
        self.summary_limit = Some(entry as i64);
    }

    /// The entries that a summary of `start..=end` may claim. The destination
    /// can join the last summarized message with the first one that has no
    /// summary. A summary that claimed the joined entry would take both out of
    /// the next request, and the summarizer would start after it, so nobody
    /// would ever have read the second one. The summary ends before that entry
    /// instead, and the first message is summarized a second time. A summary
    /// of nothing but joined messages keeps its text and shares the entry
    /// before with the summary that ends there ([`Self::shared_entry`]).
    pub(crate) fn summary_range(&self, start: i64, end: i64) -> Option<(i64, i64)> {
        let (first, last) = self
            .range(start, end)
            .or_else(|| self.shared_entry(start, end).map(|entry| (entry, entry)))?;
        let last = self.summary_limit.map_or(last, |limit| last.min(limit));
        Some((first.min(last), last))
    }

    /// The entry before a summary of `start..=end` whose messages got no entry
    /// of their own when the chat moved to another program. There a failed
    /// answer has nothing to carry over, and a prompt that follows it is
    /// joined to the prompt before it. Without an entry before, no other
    /// summary covers what this one would claim, so there is none to share.
    fn shared_entry(&self, start: i64, end: i64) -> Option<i64> {
        if !self.translates_ids() || self.at(start).is_none() || self.at(end).is_none() {
            return None;
        }
        Some(self.position(start - 1)).filter(|&entry| entry > 0)
    }

    /// The last entry at or before the plugin's position `ordinal`; 0 before
    /// the first entry. A position past the transcript's end maps to its last
    /// entry.
    fn position(&self, ordinal: i64) -> i64 {
        if self.closed_ordinal(ordinal) {
            return ordinal;
        }
        if let Some(ordinals) = &self.source_ordinals {
            return ordinals
                .iter()
                .filter(|(source, _)| **source <= ordinal)
                .filter_map(|(_, &index)| self.by_plugin[index].through)
                .max()
                .map_or_else(
                    || ordinal.min(self.closed_through.unwrap_or(0)).max(0),
                    |entry| entry as i64,
                );
        }
        let Ok(ordinal) = usize::try_from(ordinal) else {
            return 0;
        };
        self.by_plugin[..ordinal.min(self.by_plugin.len())]
            .iter()
            .filter_map(|numbered| numbered.through)
            .max()
            .map_or(0, |entry| entry as i64)
    }

    /// Begin catch-up at the first unreadable entry under the new numbering.
    /// When it has no destination row of its own, keep only the prefix that
    /// the move's position mapping can place before it.
    pub(crate) fn search_gap_floor(&self, first: i64) -> i64 {
        if self.closed_ordinal(first) {
            return first;
        }
        self.at(first)
            .and_then(|row| row.entry)
            .or_else(|| self.merged.get(&first).copied())
            .map_or_else(|| self.position(first - 1) + 1, |entry| entry as i64)
    }

    pub(crate) fn stage_search_progress(
        &self,
        conn: &Connection,
        plan: &crate::move_batches::Plan,
        (from, source): (&str, &str),
        (to, target): (&str, &str),
        cut: i64,
    ) -> rusqlite::Result<()> {
        let progress = conn.query_row(
            "SELECT last_indexed_ordinal,dirty_floor_ordinal FROM message_history_index WHERE session_id=?1 AND harness=?2",
            params![source, from], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ).optional()?;
        if progress.is_some() {
            plan.phase("rekey/message_history_index");
        }
        let (last, dirty) = progress.unwrap_or_default();
        let positions = self
            .source_ordinals
            .iter()
            .flatten()
            .filter_map(|(&ordinal, &index)| {
                self.by_plugin[index].through.map(|entry| (ordinal, entry))
            })
            .collect::<BTreeMap<_, _>>();
        let positions = serde_json::to_string(&positions).expect("message positions serialize");
        // Change owner in the transaction that samples the live progress.
        // After this write, any new watermark under the old name belongs to
        // the search rows the final cleanup removes. Zero means no dirty floor.
        // The destination may load only the messages after the history cut.
        // Invalidation deletes from its floor onward, so raising that floor
        // to the first visible entry keeps already-carried search text below it.
        plan.execute(
            "UPDATE message_history_index SET session_id=?1,harness=?2,
              last_indexed_ordinal=CASE WHEN last_indexed_ordinal < ?5 THEN MIN(?6, MAX(?10, COALESCE((
                      SELECT max(value) FROM json_each(?9) WHERE CAST(key AS INTEGER)<=last_indexed_ordinal), 0)))
                  ELSE ?6 END,
              dirty_floor_ordinal=CASE WHEN dirty_floor_ordinal>0 AND (?7=0 OR dirty_floor_ordinal<?7) THEN MIN(
                      CASE WHEN ?7=0 THEN 9223372036854775807 ELSE ?8 END,
                      MAX(?11, COALESCE((SELECT max(value) FROM json_each(?9) WHERE CAST(key AS INTEGER)<=dirty_floor_ordinal), 0)))
                  ELSE ?8 END
              WHERE session_id=?3 AND harness=?4",
            params![target, to, source, from, last, self.position(last), dirty, self.position(dirty), positions, cut, cut + 1],
        )?;
        Ok(())
    }

    /// The entry of message `mid`: `Some(None)` for a marker row, none for a
    /// message not on the active path.
    fn entry_of(&self, mid: &str) -> Option<Option<u64>> {
        self.by_mid.get(mid).copied()
    }

    /// Keep host ids for represented messages (including Pi's virtual user
    /// messages), but replace an entry-less endpoint with a covered runner id.
    fn endpoint<'a>(&'a self, ordinal: i64, entry: i64, stored: &'a str) -> Option<&'a str> {
        if self.closed_ordinal(ordinal) {
            return Some(stored);
        }
        if self.translates_ids() {
            return self.destination_mid(entry);
        }
        // The same-id path deliberately still writes the owner's id at
        // its added results entry's ordinal.
        if self.at(ordinal)?.entry.is_some() {
            return Some(stored);
        }
        self.destination_mid(entry)
    }
}

fn runner_mids(messages: &[HostMessage]) -> HashMap<u64, String> {
    messages
        .iter()
        .filter_map(|row| row.entry.map(|entry| (entry, row.mid.clone())))
        .collect()
}

/// Record `message` and check it is listed once, with an entry above every
/// entry before it.
fn check_row(
    by_mid: &mut HashMap<String, Option<u64>>,
    last_entry: &mut u64,
    message: &HostMessage,
) -> Result<(), String> {
    if by_mid.insert(message.mid.clone(), message.entry).is_some() {
        return Err(format!(
            "invalid_messages: message {} is listed twice",
            message.mid
        ));
    }
    if let Some(entry) = message.entry {
        if entry <= *last_entry {
            return Err(format!(
                "invalid_messages: entry numbers must rise in host order; {} has {entry} after {last_entry}",
                message.mid
            ));
        }
        *last_entry = entry;
    }
    Ok(())
}

fn not_at_newest(newest: &Cursor) -> String {
    format!(
        "invalid_messages: the list must end at the newest message {} (entry {})",
        newest.mid, newest.ordinal
    )
}

/// The list's checksum, kept in the rewrite's record so a retried move can
/// tell the same transcript from a different one. A Pi row adds its kind; an
/// OpenCode row hashes as it always has.
fn checksum(messages: &[HostMessage]) -> String {
    let mut hasher = Sha256::new();
    for message in messages {
        let row = (
            &message.mid,
            message.entry,
            message.finished_summary,
            message.added,
        );
        let bytes = match &message.pi {
            None => serde_json::to_vec(&row),
            Some(pi) => serde_json::to_vec(&(row, pi)),
        };
        hasher.update(bytes.expect("a message row serializes"));
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

/// The key of the record a finished rewrite leaves.
/// Above any ordinal a transcript reaches: where a row's range waits while
/// the rewrite moves the ranges of its table (see `Rewrite::ranges`).
const PARKED_ORDINAL: i64 = 1 << 40;

pub(crate) use crate::metadata_keys::move_renumber::PROGRESS_PREFIX;

pub fn record_key(harness: &str, session: &str) -> String {
    format!("{PROGRESS_PREFIX}{harness}:{session}")
}

/// Check the endpoint ids a saved plan will leave behind without converting
/// already-converted ordinals again. Pending plans carry their target ids;
/// completed plans are checked against the rows now in the database.
pub(crate) fn check_plan_endpoints(
    conn: &Connection,
    record: &Value,
    numbering: &Numbering,
    harness: &str,
    session: &str,
    destination: Option<(&str, &str)>,
) -> Result<(), String> {
    let pending = matches!(record["state"].as_str(), Some("staging" | "applying"));
    let endpoints: Vec<(i64, String, String)> = if let Some(targets) =
        record.get("summary_endpoints").filter(|_| pending)
    {
        serde_json::from_value(targets.clone())
            .map_err(|e| format!("move_progress_invalid: summary endpoints: {e}"))?
    } else {
        let (target_harness, target_session) = destination.unwrap_or((harness, session));
        conn.prepare("SELECT sequence, COALESCE(start_message_id, ''), COALESCE(end_message_id, '') FROM compartments
                       WHERE ((session_id=?1 AND harness=?2) OR (session_id=?3 AND harness=?4))
                         AND NOT (start_message=0 AND end_message=0
                           AND COALESCE(start_message_id,'')='' AND COALESCE(end_message_id,'')='')")
            .and_then(|mut stmt| stmt.query_map(params![session, harness, target_session, target_harness], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect())
            .map_err(|e| e.to_string())?
    };
    let destinations = numbering.translates_ids().then(|| {
        numbering
            .runner_mids
            .values()
            .map(String::as_str)
            .collect::<HashSet<_>>()
    });
    for (sequence, start, end) in endpoints {
        for mid in [start, end] {
            let present = if let Some(destinations) = &destinations {
                destinations.contains(mid.as_str())
            } else {
                numbering.entry_of(&mid).flatten().is_some()
            };
            if !present {
                return Err(format!("renumber_plan_has_left_out_endpoint: summary {sequence} of {session} names {mid}, which has no runner entry; the saved plan cannot be resumed"));
            }
        }
    }
    Ok(())
}

/// Rewrite stored numbers using a durable plan of absolute targets. All
/// validation precedes staging; each small write batch commits with its cursor.
/// The checksum rejects a different transcript even during an interrupted move.
pub fn renumber(
    conn: &mut Connection,
    harness: &str,
    session: &str,
    numbering: &Numbering,
) -> Result<(), String> {
    renumber_for_move(conn, harness, session, numbering, None)
}

pub(crate) fn renumber_for_move(
    conn: &mut Connection,
    harness: &str,
    session: &str,
    numbering: &Numbering,
    destination: Option<(&str, &str)>,
) -> Result<(), String> {
    let key = record_key(harness, session);
    if let Some(done) = crate::move_batches::record(conn, &key)? {
        if done["checksum"].as_str() != Some(numbering.checksum.as_str()) {
            return Err(format!(
                "renumber_conflict: {session}'s numbers were already converted from a different transcript"
            ));
        }
        check_plan_endpoints(conn, &done, numbering, harness, session, destination)?;
        if crate::move_batches::resume(conn, &key)? {
            return Ok(());
        }
    }
    for _ in 0..4 {
        let plan = crate::move_batches::Plan::default();
        plan.guard(&[session]);
        if let Some((_, to)) = destination {
            plan.guard(&[to]);
        }
        let record = plan_renumber(conn, harness, session, numbering, &plan, None)?;
        match plan.stage(conn, &key, record) {
            Err(error) if error == crate::move_batches::CLEANUP_CHANGED => continue,
            result => return result,
        }
    }
    Err(crate::move_batches::CLEANUP_CHANGED.into())
}

pub(crate) fn plan_renumber(
    conn: &Connection,
    harness: &str,
    session: &str,
    numbering: &Numbering,
    plan: &crate::move_batches::Plan,
    destination: Option<(&str, &str)>,
) -> Result<Value, String> {
    plan.watch_cleanup(conn)?;
    plan_with_report(
        conn,
        (harness, session),
        numbering,
        plan,
        destination,
        SummaryCuts::default(),
        None,
    )
}

pub(crate) fn plan_with_report(
    conn: &Connection,
    (harness, session): (&str, &str),
    numbering: &Numbering,
    plan: &crate::move_batches::Plan,
    destination: Option<(&str, &str)>,
    cuts: SummaryCuts,
    obstacles: Option<&std::cell::RefCell<RunnerMoveObstacles>>,
) -> Result<Value, String> {
    let stats = std::cell::RefCell::new(serde_json::json!({"summary_endpoints": []}));
    if !numbering.is_identity() {
        Rewrite {
            conn,
            plan,
            stats: &stats,
            harness,
            session,
            numbering,
            destination,
            cuts,
            obstacles,
        }
        .all()
        .map_err(|error| error.0)?;
    }
    let mut record = stats.into_inner();
    let missing_interior_source_ordinals = numbering.missing_interior_source_ordinals();
    if obstacles.is_none() && missing_interior_source_ordinals != 0 {
        tracing::info!(
            harness,
            session,
            missing_interior_source_ordinals,
            dropped_search_rows = record["dropped_search_rows"].as_u64().unwrap_or(0),
            "ck-mc: runner move source map has missing interior ordinals"
        );
    }
    record["checksum"] = numbering.checksum.clone().into();
    record["alignment_warnings"] = serde_json::json!(numbering.alignment_warnings);
    Ok(record)
}

/// A read-only inventory of runner translation obstacles. Rehearsal keeps
/// checking independent rows after a refusal; move-in returns the first one.
#[derive(serde::Serialize)]
pub struct RunnerMoveObstacles {
    pub counts: std::collections::BTreeMap<String, u64>,
    pub details: Vec<String>,
    pub hidden_unsummarized: u64,
    pub unmapped_search_rows: u64,
    pub fallback_ranges: u64,
    pub consolidated_blocks: u64,
    #[serde(skip)]
    pub(crate) closed: Option<crate::move_in::ClosedStats>,
    #[serde(skip)]
    detail_kinds: Vec<String>,
}

impl Default for RunnerMoveObstacles {
    fn default() -> Self {
        Self {
            counts: [
                "primer_message_unmapped",
                "primer_candidate_collision",
                "summary_covers_no_runner_entry",
                "history_stretch_unmapped",
                "summaries_do_not_reach_newest",
            ]
            .into_iter()
            .map(|name| (name.into(), 0))
            .collect(),
            details: Vec::new(),
            hidden_unsummarized: 0,
            unmapped_search_rows: 0,
            fallback_ranges: 0,
            consolidated_blocks: 0,
            closed: None,
            detail_kinds: Vec::new(),
        }
    }
}

impl RunnerMoveObstacles {
    pub(crate) fn record(&mut self, kind: &str, count: u64, message: String) {
        *self.counts.entry(kind.into()).or_default() += count;
        self.detail_kinds.push(kind.into());
        self.details.push(message);
    }

    pub(crate) fn details_with_kinds(&self) -> impl Iterator<Item = (&str, &str)> {
        self.detail_kinds
            .iter()
            .map(String::as_str)
            .zip(self.details.iter().map(String::as_str))
    }
}

struct Failure(String);

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self(error.to_string())
    }
}

type Step = Result<(), Failure>;

#[derive(Clone, Copy, Default)]
pub(crate) struct SummaryCuts {
    destination: u64,
    source: Option<u64>,
    hidden: u64,
}

#[derive(Default)]
struct SummaryGaps {
    hidden: Vec<(u64, u64)>,
    hidden_count: u64,
    visible_count: u64,
    first_visible: Option<u64>,
}

impl SummaryGaps {
    fn add(&mut self, first: u64, last: u64, visible: bool) {
        if first > last {
            return;
        }
        if visible {
            self.first_visible.get_or_insert(first);
            self.visible_count += last - first + 1;
        } else {
            self.hidden_count += last - first + 1;
            if let Some((_, end)) = self.hidden.last_mut().filter(|(_, end)| *end + 1 == first) {
                *end = last;
            } else {
                self.hidden.push((first, last));
            }
        }
    }

    fn ordinary(&mut self, first: u64, last: u64, cut: u64) {
        self.add(first, last.min(cut), false);
        self.add(first.max(cut + 1), last, true);
    }
}

struct Rewrite<'a> {
    conn: &'a Connection,
    plan: &'a crate::move_batches::Plan,
    stats: &'a std::cell::RefCell<Value>,
    harness: &'a str,
    session: &'a str,
    numbering: &'a Numbering,
    destination: Option<(&'a str, &'a str)>,
    cuts: SummaryCuts,
    obstacles: Option<&'a std::cell::RefCell<RunnerMoveObstacles>>,
}

impl Rewrite<'_> {
    fn all(&self) -> Step {
        self.summaries()?;
        if self.renumbers_runner() {
            self.stretches()?;
        }
        self.ranges(
            "compartment_chunk_embeddings",
            "start_ordinal",
            "end_ordinal",
            "session_id = ?1 AND harness = ?2",
        )?;
        if self.numbering.translates_ids() {
            self.fact_blocks()?;
            self.classifications()?;
        } else {
            self.ranges(
                "memory_fact_blocks",
                "start_ordinal",
                "end_ordinal",
                "source_session_id = ?1",
            )?;
        }
        self.ranges(
            "memory_observations",
            "source_start_ordinal",
            "source_end_ordinal",
            "session_id = ?1 AND source_start_ordinal IS NOT NULL AND source_end_ordinal IS NOT NULL",
        )?;
        if self.numbering.maps_message_ids() {
            self.primer_candidates()?;
        } else {
            self.ranges(
                "primer_candidates",
                "source_compartment_start",
                "source_compartment_end",
                "session_id = ?1 AND harness = ?2 AND source_compartment_start IS NOT NULL AND source_compartment_end IS NOT NULL",
            )?;
        }
        self.provenance(Provenance::UserMemories)?;
        self.provenance(Provenance::Primers)?;
        self.compression_depth()?;
        self.positions()?;
        self.search_index()
    }

    fn renumbers_runner(&self) -> bool {
        self.numbering.runner_numbers_change()
    }

    fn obstacle(&self, code: &str, count: u64, error: Failure) -> Step {
        let Some(report) = self.obstacles else {
            return Err(error);
        };
        report.borrow_mut().record(code, count, error.0);
        Ok(())
    }

    fn increment(&self, field: &str, count: u64) {
        let mut stats = self.stats.borrow_mut();
        let total = stats[field].as_u64().unwrap_or(0);
        stats[field] = (total + count).into();
    }

    fn evidence_range(&self, start: i64, end: i64) -> ((i64, i64), bool) {
        if let Some(range) = self.numbering.range(start, end) {
            (range, false)
        } else {
            // Evidence can outlive a gap in the source ordinals. Keep any
            // known entries inside the range before using the fallback.
            if let Some(ordinals) = &self.numbering.source_ordinals {
                let rows = ordinals
                    .iter()
                    .filter(|(ordinal, _)| start <= **ordinal && **ordinal <= end)
                    .map(|(_, &index)| &self.numbering.by_plugin[index]);
                if let (Some(first), Some(last)) = (
                    rows.clone().filter_map(|row| row.first).min(),
                    rows.filter_map(|row| row.through).max(),
                ) {
                    return ((first as i64, last as i64), false);
                }
            }
            self.increment("fallback_ranges", 1);
            (self.numbering.fallback_range(start, end), true)
        }
    }

    fn classifications(&self) -> Step {
        self.plan.phase("renumber/memory_classification_items");
        let mut stmt = self.conn.prepare("SELECT enqueue_sequence,save_ordinal FROM memory_classification_items WHERE source_session_id=?1 ORDER BY enqueue_sequence")?;
        let rows = stmt.query_map([self.session], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (id, ordinal) = row?;
            let mapped = self
                .numbering
                .at(ordinal)
                .and_then(|row| row.entry)
                .or_else(|| self.numbering.merged.get(&ordinal).copied())
                .map_or_else(|| self.numbering.position(ordinal), |entry| entry as i64);
            if mapped != ordinal {
                self.plan.execute("UPDATE memory_classification_items SET save_ordinal=?1 WHERE enqueue_sequence=?2 AND source_session_id=?3", params![mapped,id,self.session])?;
            }
        }
        Ok(())
    }

    fn unmapped(&self, what: &str, start: i64, end: i64) -> Failure {
        Failure(format!(
            "ordinal_unmapped: {what} of {} covers messages {start}..{end}, which have no entry in the runner's numbering",
            self.session
        ))
    }

    fn ordinary_summary_gaps(
        newest: u64,
        ranges: impl Iterator<Item = (i64, i64)>,
    ) -> Vec<(u64, u64)> {
        let mut coverage: Vec<_> = ranges
            .map(|(first, last)| (first as u64, last as u64))
            .collect();
        coverage.sort_unstable();
        let mut next = 1;
        let mut gaps = Vec::new();
        for (first, last) in coverage.into_iter().chain([(newest, newest)]) {
            let first = first.min(newest);
            if first > next {
                gaps.push((next, first - 1));
            }
            next = next.max(last + 1);
        }
        gaps
    }

    fn uncovered_merges(
        &self,
        ranges: impl Iterator<Item = (i64, i64)>,
        newest: u64,
    ) -> BTreeMap<u64, bool> {
        let mut merged: Vec<_> = self.numbering.merged.iter().collect();
        if merged.is_empty() {
            return BTreeMap::new();
        }
        merged.sort_unstable();
        let mut ranges: Vec<_> = ranges.collect();
        ranges.sort_unstable();
        let mut ranges = ranges.into_iter().peekable();
        let mut covered_through = 0;
        let mut targets = BTreeMap::new();
        for (&source, &target) in merged {
            while ranges.peek().is_some_and(|&(start, _)| start <= source) {
                let (_, end) = ranges.next().unwrap();
                covered_through = covered_through.max(end);
            }
            if source > covered_through && target < newest {
                // A merge can carry text across the source cut. The target's
                // position alone cannot tell whether that text was visible.
                let visible = target > self.cuts.destination
                    || self.cuts.source.is_some_and(|cut| source as u64 > cut);
                *targets.entry(target).or_default() |= visible;
            }
        }
        targets
    }

    fn classify_summary_gaps(
        &self,
        ordinary: Vec<(u64, u64)>,
        merge_targets: BTreeMap<u64, bool>,
    ) -> SummaryGaps {
        let mut gaps = SummaryGaps::default();
        let mut targets = merge_targets.into_iter().peekable();
        for (first, last) in ordinary {
            while targets.peek().is_some_and(|&(entry, _)| entry < first) {
                let (entry, visible) = targets.next().unwrap();
                gaps.add(entry, entry, visible);
            }
            let mut next = first;
            while targets.peek().is_some_and(|&(entry, _)| entry <= last) {
                let (entry, visible) = targets.next().unwrap();
                gaps.ordinary(next, entry - 1, self.cuts.hidden);
                // Count a target once even when both its own row and one or
                // more merged rows lack a summary. Any visible row wins.
                gaps.add(entry, entry, visible || entry > self.cuts.hidden);
                next = entry + 1;
            }
            gaps.ordinary(next, last, self.cuts.hidden);
        }
        for (entry, visible) in targets {
            gaps.add(entry, entry, visible);
        }
        gaps
    }

    fn report_summary_gaps(&self, gaps: SummaryGaps) -> Step {
        let hidden = gaps.hidden_count;
        // A move with no hidden gaps keeps its existing durable record.
        if hidden != 0 {
            self.stats.borrow_mut()["hidden_unsummarized"] = hidden.into();
        }
        if let Some(report) = self.obstacles {
            report.borrow_mut().hidden_unsummarized = hidden;
        }
        if let Some(first) = gaps.first_visible {
            self.obstacle(
                "summaries_do_not_reach_newest",
                gaps.visible_count,
                Failure(format!(
                    "summaries_do_not_reach_newest: destination entry {first} is not summarized"
                )),
            )?;
        }
        Ok(())
    }

    fn hidden_summary_gap(gaps: &[(u64, u64)], last: i64, first: i64) -> bool {
        let from = last as u64 + 1;
        let through = first as u64 - 1;
        // A summary with another sequence can overlap the proposed gap.
        // Look for the full interval in the gaps of the union of all ranges.
        let at = gaps.partition_point(|&(_, end)| end < from);
        gaps.get(at)
            .is_some_and(|&(start, end)| from <= through && start <= from && through <= end)
    }

    /// Validate summary endpoints against the transcript before mapping the ranges.
    fn summaries(&self) -> Step {
        self.plan.phase("renumber/compartments");
        let mut rows: Vec<(i64, i64, i64, i64, String, String)> = self
            .conn
            .prepare(
                "SELECT id, sequence, start_message, end_message, start_message_id, end_message_id
                 FROM compartments WHERE session_id = ?1 AND harness = ?2",
            )?
            .query_map(params![self.session, self.harness], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(5)?.unwrap_or_default(),
                ))
            })?
            .collect::<Result<_, _>>()?;
        let is_detached = |row: &(i64, i64, i64, i64, String, String)| {
            detached_summary(row.2, row.3, &row.4, &row.5)
        };
        let mapped_first = rows
            .iter()
            .filter(|row| !is_detached(row))
            .map(|row| row.1)
            .min();
        for row in &rows {
            if is_detached(row) && mapped_first.is_some_and(|first| row.1 > first) {
                self.obstacle(
                    "ordinal_unmapped",
                    1,
                    Failure(format!(
                        "Detached summary {} follows a summary that covers messages.",
                        row.1
                    )),
                )?;
            }
        }
        rows.retain(|row| !is_detached(row));
        let ranges: Vec<_> = rows
            .iter()
            .map(|&(_, _, start, end, _, _)| self.numbering.summary_range(start, end))
            .collect();
        let gaps = self
            .numbering
            .translated_newest
            .filter(|_| self.numbering.closed_through().is_none())
            .map(|newest| {
                // A shared entry is no proof that its own message has a summary.
                let claimed = rows.iter().zip(&ranges).filter_map(|(row, range)| {
                    self.numbering.range(row.2, row.3)?;
                    *range
                });
                let ordinary = Self::ordinary_summary_gaps(newest, claimed);
                let merge_targets = self.uncovered_merges(
                    rows.iter().map(|&(_, _, start, end, _, _)| (start, end)),
                    newest,
                );
                self.classify_summary_gaps(ordinary, merge_targets)
            });
        let by_sequence: HashMap<_, _> = rows
            .iter()
            .zip(ranges.iter().copied())
            .map(|((_, sequence, start, end, start_id, end_id), range)| {
                (
                    *sequence,
                    (
                        [(*start, start_id.as_str()), (*end, end_id.as_str())],
                        range,
                    ),
                )
            })
            .collect();
        let newest_sequence = by_sequence.keys().max().copied();
        for (&(id, sequence, start, end, ref start_id, ref end_id), range) in
            rows.iter().zip(ranges)
        {
            if self.numbering.closed_ordinal(start)
                && self.numbering.closed_ordinal(end)
                && start <= end
            {
                continue;
            }
            if self.numbering.source_ordinals.is_some()
                && ((!self.numbering.closed_ordinal(start) && self.numbering.at(start).is_none())
                    || self.numbering.at(end).is_none())
            {
                self.obstacle(
                    "ordinal_unmapped",
                    1,
                    self.unmapped(&format!("summary {sequence}"), start, end),
                )?;
                continue;
            }
            let boundaries = [(start, start_id.as_str()), (end, end_id.as_str())];
            let mut healed = [false; 2];
            for (side, (ordinal, stored)) in boundaries.into_iter().enumerate() {
                let actual = self.numbering.mid(ordinal);
                // A number kept for a message the Pi branch no longer reaches
                // has nothing to compare; its message is gone from the file.
                if self.numbering.closed_ordinal(ordinal)
                    || self.numbering.unreachable(ordinal)
                    || stored.is_empty()
                    || actual == Some(stored)
                {
                    continue;
                }
                let opposite = 1 - side;
                let neighbour = sequence
                    .checked_add(if side == 0 { -1 } else { 1 })
                    .and_then(|key| by_sequence.get(&key));
                healed[side] = self.numbering.summary_boundary_is_pinned(
                    boundaries,
                    side,
                    neighbour.map(|(ends, _)| ends[opposite]),
                );
                if healed[side] {
                    continue;
                }
                // The exact start required by the owner shape rules out a start mismatch.
                let owner_end = self
                    .numbering
                    .summary_end_matches_owner(boundaries[0], boundaries[1]);
                // A deletion inside this range can also put the end id one row early.
                // An exact next start rules out that shift when it is adjacent
                // or separated only by an already hidden, uncovered gap.
                if owner_end
                    && neighbour.is_some_and(|(adjacent, next_range)| {
                        let (next, id) = adjacent[opposite];
                        self.numbering.mid(next) == Some(id)
                            && (end.checked_add(1) == Some(next)
                                || (next > end
                                    && range.zip(*next_range).is_some_and(
                                        |((_, last), (first, _))| {
                                            gaps.as_ref().is_some_and(|gaps| {
                                                Self::hidden_summary_gap(&gaps.hidden, last, first)
                                            })
                                        },
                                    )))
                    })
                {
                    continue;
                }
                let hint = if owner_end && Some(sequence) == newest_sequence {
                    let hint = "The chat's newest summary was stored in an older form. The chat can move once it has a newer summary.";
                    if self.obstacles.is_some() {
                        tracing::info!(
                            reason = hint,
                            "ck-mc: move check refused an older summary boundary"
                        );
                    }
                    format!(". {hint}")
                } else {
                    String::new()
                };
                self.obstacle("ordinal_mismatch", 1, Failure(format!(
                    "ordinal_mismatch: summary {sequence} of {} stores message {stored} at {ordinal}, but the transcript has {} there{hint}",
                    self.session,
                    actual.unwrap_or("no message")
                )))?;
            }
            let Some((first, last)) = range else {
                if start > 0
                    && end >= start
                    && end - start < self.numbering.by_plugin.len() as i64
                    && self.numbering.at(start).is_some()
                    && self.numbering.at(end).is_some()
                {
                    self.obstacle("summary_covers_no_runner_entry", 1, Failure(format!(
                        "summary_covers_no_runner_entry: summary {sequence} of {} covers only rows the runner left out ({start}..{end})",
                        self.session
                    )))?;
                } else {
                    self.obstacle(
                        "ordinal_unmapped",
                        1,
                        self.unmapped(&format!("summary {sequence}"), start, end),
                    )?;
                }
                continue;
            };
            let mapped_endpoint = |side: usize, entry| {
                let (ordinal, stored) = boundaries[side];
                if healed[side] {
                    self.numbering.destination_mid(entry)
                } else {
                    self.numbering.endpoint(ordinal, entry, stored)
                }
            };
            let (Some(first_id), Some(last_id)) =
                (mapped_endpoint(0, first), mapped_endpoint(1, last))
            else {
                self.obstacle(
                    "ordinal_unmapped",
                    1,
                    self.unmapped(&format!("summary {sequence} endpoints"), start, end),
                )?;
                continue;
            };
            self.stats.borrow_mut()["summary_endpoints"]
                .as_array_mut()
                .expect("summary endpoints are an array")
                .push(serde_json::json!([sequence, first_id, last_id]));
            self.plan.execute(
                 "UPDATE compartments SET start_message = ?1, end_message = ?2, start_message_id = ?3, end_message_id = ?4 WHERE id = ?5 AND session_id=?6 AND harness=?7",
                params![first, last, first_id, last_id, id, self.session, self.harness],
            )?;
        }
        if let Some(gaps) = gaps {
            self.report_summary_gaps(gaps)?;
        }
        Ok(())
    }

    fn stretches(&self) -> Step {
        use crate::summary::stretch::{
            fingerprint, stale_suffix, stretches, summaries, writer_input,
        };

        let rows = stretches(self.conn, self.harness, self.session)?;
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Ok(());
        };
        let members = summaries(
            self.conn,
            self.harness,
            self.session,
            first.first_sequence,
            last.last_sequence,
        )?;
        let stale = stale_suffix(&rows, &members);
        if let Some(first) = stale.first() {
            self.plan.phase("renumber/history_stretches/discard");
            // A writer may have rebuilt a stale stretch at the same index
            // since discovery. Delete only the stale inputs we saw.
            for stretch in stale {
                self.plan.execute(
                    "DELETE FROM history_stretches WHERE session_id=?1 AND harness=?2 AND stretch_index=?3
                     AND first_sequence=?4 AND last_sequence=?5 AND first_message=?6 AND last_message=?7 AND input_fingerprint=?8",
                    params![self.session, self.harness, stretch.stretch_index, stretch.first_sequence, stretch.last_sequence, stretch.first_message, stretch.last_message, stretch.input_fingerprint],
                )?;
            }
            let mut stats = self.stats.borrow_mut();
            stats["removed_stale_stretches"] = stale.len().into();
            stats["first_stale_stretch"] = first.stretch_index.into();
        }
        self.plan.phase("renumber/history_stretches");
        'stretch: for stretch in &rows[..rows.len() - stale.len()] {
            let (id, old_first, old_last) = (
                stretch.stretch_index,
                stretch.first_message,
                stretch.last_message,
            );
            let Some((first, last)) = self.numbering.summary_range(old_first, old_last) else {
                self.obstacle(
                    "history_stretch_unmapped",
                    1,
                    self.unmapped(&format!("history stretch {id}"), old_first, old_last),
                )?;
                continue;
            };
            let from = members.partition_point(|member| member.sequence < stretch.first_sequence);
            let through =
                members.partition_point(|member| member.sequence <= stretch.last_sequence);
            let mut mapped_members = members[from..through].to_vec();
            let mut changed = (first, last) != (old_first, old_last);
            // The fingerprint hashes the formatted summaries, including
            // their ordinal headings, not the writer's generated text or
            // the transcript's message ids.
            for member in &mut mapped_members {
                let old = (member.start_message, member.end_message);
                let Some(mapped) = self.numbering.summary_range(old.0, old.1) else {
                    self.obstacle(
                        "history_stretch_unmapped",
                        1,
                        self.unmapped(&format!("history stretch {id} member"), old.0, old.1),
                    )?;
                    continue 'stretch;
                };
                changed |= old != mapped;
                (member.start_message, member.end_message) = mapped;
            }
            if changed {
                let mapped_fingerprint = fingerprint(&writer_input(&mapped_members));
                self.plan.execute(
                    "UPDATE history_stretches SET first_message=?1,last_message=?2,input_fingerprint=?3
                         WHERE session_id=?4 AND harness=?5 AND stretch_index=?6
                         AND first_sequence=?7 AND last_sequence=?8 AND first_message=?9 AND last_message=?10 AND input_fingerprint=?11",
                     params![first, last, mapped_fingerprint, self.session, self.harness, id,
                         stretch.first_sequence, stretch.last_sequence, old_first, old_last, stretch.input_fingerprint],
                )?;
                self.plan
                    .note_stretch_coordinates(id, first, last, mapped_fingerprint);
            }
        }
        Ok(())
    }

    /// The `start`..`end` range columns of `table`'s rows matching `filter`
    /// (whose `?1` is the session and `?2`, if used, the harness).
    fn ranges(&self, table: &str, start: &str, end: &str, filter: &str) -> Step {
        self.plan.phase(&format!("renumber/{table}"));
        let select = format!("SELECT id, {start}, {end} FROM {table} WHERE {filter}");
        let mut statement = self.conn.prepare(&select)?;
        let bound = if filter.contains("?2") {
            statement.query_map(params![self.session, self.harness], range_row)
        } else {
            statement.query_map(params![self.session], range_row)
        }?;
        let rows: Vec<(i64, i64, i64)> = bound.collect::<Result<_, _>>()?;
        let mut moves = Vec::new();
        for (id, from, to) in rows {
            if table == "compartment_chunk_embeddings" && from == 0 && to == 0 {
                // Detached summary embeddings keep their text search evidence
                // without claiming a window of raw messages.
                let detached = self.conn.query_row(
                    "SELECT c.start_message, c.end_message, c.start_message_id, c.end_message_id
                       FROM compartment_chunk_embeddings e JOIN compartments c ON c.id=e.compartment_id
                      WHERE e.id=?1",
                    [id],
                    |row| Ok(detached_summary(row.get(0)?, row.get(1)?,
                        &row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        &row.get::<_, Option<String>>(3)?.unwrap_or_default())),
                ).optional()?.unwrap_or(false);
                if detached {
                    continue;
                }
            }
            let (first, last) = if self.numbering.translates_ids()
                && matches!(
                    table,
                    "memory_observations" | "compartment_chunk_embeddings"
                ) {
                let (first, last) = self.evidence_range(from, to).0;
                match self.numbering.summary_limit {
                    // A vector describes a part of its summary's range.
                    Some(limit) if table == "compartment_chunk_embeddings" => {
                        (first.min(limit), last.min(limit))
                    }
                    _ => (first, last),
                }
            } else if let Some(range) = self.numbering.range(from, to) {
                range
            } else {
                self.obstacle(
                    "ordinal_unmapped",
                    1,
                    self.unmapped(&format!("{table} row {id}"), from, to),
                )?;
                continue;
            };
            if (first, last) != (from, to) {
                moves.push((id, first, last));
            }
        }
        // A table can hold its ranges unique (fact blocks per publication).
        // The final ranges are unique, but writing them one row at a time can
        // land a row on a range another row hasn't left yet, so every moving
        // row first parks on a range no ordinal reaches.
        let scope = filter.replace("?2", "?5").replace("?1", "?4");
        let sql = format!("UPDATE {table} SET {start} = ?1, {end} = ?2 WHERE id = ?3 AND {scope}");
        let update = |first, last, id| {
            if filter.contains("?2") {
                self.plan
                    .execute(&sql, params![first, last, id, self.session, self.harness])
            } else {
                self.plan
                    .execute(&sql, params![first, last, id, self.session])
            }
        };
        self.plan.phase(&format!("renumber/{table}/park"));
        for (id, _, _) in &moves {
            let parked = PARKED_ORDINAL + id;
            update(parked, parked, *id)?;
        }
        self.plan.phase(&format!("renumber/{table}/place"));
        for (id, first, last) in moves {
            update(first, last, id)?;
        }
        Ok(())
    }

    fn primer_candidates(&self) -> Step {
        let Some((harness, session)) = self.destination else {
            return Ok(());
        };
        self.plan.phase("renumber/primer_candidates");
        let mut stmt = self.conn.prepare(
            "SELECT id, project_path, source_compartment_start, source_compartment_end,
                    source_start_message_id, source_end_message_id
               FROM primer_candidates WHERE session_id=?1 AND harness=?2",
        )?;
        let rows = stmt.query_map(params![self.session, self.harness], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                (row.get::<_, Option<i64>>(2)?, row.get::<_, Option<i64>>(3)?),
                (row.get::<_, String>(4)?, row.get::<_, String>(5)?),
            ))
        })?;
        let mut citations = HashMap::new();
        'candidate: for row in rows {
            let (id, project, (start, end), (start_id, end_id)) = row?;
            let what = format!("primer_candidates row {id}");
            let range = match (start, end) {
                (Some(start), Some(end)) => {
                    let Some(range) = self.numbering.citation_range(start, end) else {
                        self.obstacle(
                            "primer_message_unmapped",
                            1,
                            Failure(format!("primer_message_unmapped: {what} covers messages {start}..{end}, which cannot be mapped to destination entries")),
                        )?;
                        continue 'candidate;
                    };
                    Some(range)
                }
                _ => None,
            };
            let first_id = self.citation_mid(&what, &start_id, range.map(|(first, _)| first));
            let last_id = self.citation_mid(&what, &end_id, range.map(|(_, last)| last));
            let (first_id, last_id) = match (first_id, last_id) {
                (Ok(first), Ok(last)) => (first, last),
                (Err(err), _) | (_, Err(err)) => {
                    self.obstacle("primer_message_unmapped", 1, err)?;
                    continue 'candidate;
                }
            };
            let old = (start, end);
            let new = (
                range.map(|(first, _)| first).or(start),
                range.map(|(_, last)| last).or(end),
            );
            let key = (project, first_id.to_owned(), last_id.to_owned());
            match citations.entry(key) {
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert((id, old, new));
                }
                std::collections::hash_map::Entry::Occupied(slot) => {
                    let (other, other_old, other_new) = slot.get();
                    self.obstacle("primer_candidate_collision", 1, Failure(format!(
                        "primer_candidate_collision: candidate {other} range {other_old:?} -> {other_new:?} and candidate {id} range {old:?} -> {new:?} both name destination ids {first_id}..{last_id}"
                    )))?;
                    continue 'candidate;
                }
            }
            self.plan.execute(
                "UPDATE primer_candidates SET session_id=?1, harness=?2, source_compartment_start=?3,
                         source_compartment_end=?4, source_start_message_id=?5, source_end_message_id=?6 WHERE id=?7 AND session_id=?8 AND harness=?9",
                 params![session, harness, new.0, new.1, first_id, last_id, id, self.session, self.harness],
            )?;
        }
        Ok(())
    }

    fn citation_mid<'a>(
        &'a self,
        what: &str,
        source: &'a str,
        entry: Option<i64>,
    ) -> Result<&'a str, Failure> {
        if source.is_empty() || entry.is_some_and(|entry| self.numbering.closed_ordinal(entry)) {
            return Ok(source);
        }
        // A numbered citation follows the mapped range, including an added
        // results entry at its end. Older id-only citations use the id map.
        entry.or_else(|| self.numbering.entry_of(source).flatten().map(|n| n as i64))
            .or_else(|| self.numbering.source_by_mid.get(source).and_then(|ordinal| self.numbering.merged.get(ordinal)).map(|&n| n as i64))
            .and_then(|entry| self.numbering.destination_mid(entry))
            .ok_or_else(|| Failure(format!("primer_message_unmapped: {what} names {source}, which has no destination entry")))
    }

    /// The source ranges inside `table`'s `source_candidate_provenance`
    /// lists that belong to this session (and harness, where recorded).
    fn provenance(&self, kind: Provenance) -> Step {
        let (table, has_harness) = (kind.name(), kind.has_harness());
        self.plan.phase(&format!("renumber/{table}"));
        let rows: Vec<(i64, String)> = self
            .conn
            .prepare(&format!(
                "SELECT id, provenance FROM (SELECT id, {} AS provenance FROM {} WHERE {})
                 WHERE provenance LIKE '%' || ?1 || '%'",
                kind.column(),
                kind.from(),
                kind.filter(),
            ))?
            .query_map(params![self.session], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (id, text) in rows {
            let Ok(mut list) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let mut changed = false;
            'citation: for source in list.as_array_mut().into_iter().flatten() {
                let ours = source["session_id"].as_str() == Some(self.session)
                    && (!has_harness
                        || source
                            .get("harness")
                            .and_then(Value::as_str)
                            .is_none_or(|harness| harness == self.harness));
                if !ours {
                    continue;
                }
                let mut range = None;
                if let (Some(from), Some(to)) = (
                    source["source_compartment_start"].as_i64(),
                    source["source_compartment_end"].as_i64(),
                ) {
                    let Some((first, last)) = self.numbering.citation_range(from, to) else {
                        let error = self.unmapped(&format!("{table} row {id}"), from, to);
                        if self.numbering.maps_message_ids() {
                            self.obstacle("primer_message_unmapped", 1, error)?;
                            continue 'citation;
                        }
                        self.obstacle("ordinal_unmapped", 1, error)?;
                        continue 'citation;
                    };
                    source["source_compartment_start"] = first.into();
                    source["source_compartment_end"] = last.into();
                    range = Some((first, last));
                    changed = true;
                }
                if self.numbering.maps_message_ids() {
                    for (field, entry) in [
                        ("source_start_message_id", range.map(|(first, _)| first)),
                        ("source_end_message_id", range.map(|(_, last)| last)),
                    ] {
                        if let Some(mid) = source[field].as_str() {
                            match self.citation_mid(&format!("{table} row {id}"), mid, entry) {
                                Ok(mid) => source[field] = mid.into(),
                                Err(error) => {
                                    self.obstacle("primer_message_unmapped", 1, error)?;
                                    continue 'citation;
                                }
                            }
                            changed = true;
                        }
                    }
                }
                if let Some((harness, session)) = self.destination {
                    source["session_id"] = session.into();
                    if has_harness || source.get("harness").is_some() {
                        source["harness"] = harness.into();
                    }
                    changed = true;
                }
            }
            if changed {
                self.plan
                    .execute(&kind.update(), params![list.to_string(), id, text])?;
            }
        }
        Ok(())
    }

    /// Per-message depth rows, keyed by number: each moves to its message's
    /// entry; a marker row's has nothing to describe and goes.
    fn compression_depth(&self) -> Step {
        self.plan.phase("renumber/compression_depth/delete");
        let rows: Vec<(i64, i64, i64)> = self
            .conn
            .prepare(
                "SELECT rowid, message_ordinal, depth FROM compression_depth
                 WHERE session_id = ?1 AND harness = ?2",
            )?
            .query_map(params![self.session, self.harness], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<_, _>>()?;
        for (id, ordinal, depth) in &rows {
            if self.numbering.closed_ordinal(*ordinal) {
                let (harness, session) = self.destination.unwrap_or((self.harness, self.session));
                self.plan.execute(
                    "UPDATE compression_depth SET session_id=?1,harness=?2 WHERE rowid=?3 AND session_id=?4 AND harness=?5",
                    params![session, harness, id, self.session, self.harness],
                )?;
                continue;
            }
            self.plan.execute(
                "DELETE FROM compression_depth WHERE rowid=?1 AND session_id=?2 AND harness=?3 AND message_ordinal=?4 AND depth=?5",
                params![id, self.session, self.harness, ordinal, depth],
            )?;
        }
        self.plan.phase("renumber/compression_depth/insert");
        for (_, ordinal, depth) in rows {
            if self.numbering.closed_ordinal(ordinal) {
                continue;
            }
            let Some(numbered) = self.numbering.at(ordinal) else {
                self.obstacle(
                    "ordinal_unmapped",
                    1,
                    self.unmapped("a compression depth", ordinal, ordinal),
                )?;
                continue;
            };
            if let Some(entry) = numbered.entry {
                let (harness, session) = self.destination.unwrap_or((self.harness, self.session));
                self.plan.execute(
                    "INSERT INTO compression_depth (session_id, message_ordinal, depth, harness)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![session, entry as i64, depth, harness],
                )?;
            }
        }
        Ok(())
    }

    /// Positions in the session: note anchors and the search indexer's
    /// progress.
    fn positions(&self) -> Step {
        // anchor_block_id is a legacy part handle the module does not read.
        self.plan.phase("renumber/notes");
        let notes: Vec<(i64, i64)> = self
            .conn
            .prepare(
                "SELECT id, anchor_ordinal FROM notes
                 WHERE session_id = ?1 AND harness = ?2 AND anchor_ordinal IS NOT NULL",
            )?
            .query_map(params![self.session, self.harness], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        for (id, anchor) in notes {
            if self.numbering.closed_ordinal(anchor) {
                continue;
            }
            self.check_position("note anchor", anchor)?;
            self.plan.execute(
                "UPDATE notes SET anchor_ordinal = ?1 WHERE id = ?2 AND session_id=?3 AND harness=?4",
                params![self.numbering.position(anchor), id,self.session,self.harness],
            )?;
        }
        let progress: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT last_indexed_ordinal, dirty_floor_ordinal FROM message_history_index
                 WHERE session_id = ?1",
                params![self.session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((last, dirty)) = progress {
            self.check_position("search progress", last)?;
            if self.numbering.closed_through().is_none() {
                self.check_position("search dirty floor", dirty)?;
            }
            if self.numbering.translates_ids() && self.destination.is_some() {
                // Runner moves either carry progress with its owner or keep
                // one shared progress row when the search key stays the same.
                return Ok(());
            }
            self.plan.phase("renumber/message_history_index");
            self.plan.execute(
                "UPDATE message_history_index SET last_indexed_ordinal = ?1, dirty_floor_ordinal = ?2
                 WHERE session_id = ?3",
                params![
                    self.numbering.position(last),
                    self.numbering.position(dirty),
                    self.session
                ],
            )?;
        }
        Ok(())
    }

    fn check_position(&self, what: &str, ordinal: i64) -> Step {
        if self.numbering.source_ordinals.is_some()
            && ordinal != 0
            && !self.numbering.closed_ordinal(ordinal)
            && self.numbering.at(ordinal).is_none()
        {
            return self.obstacle("ordinal_unmapped", 1, self.unmapped(what, ordinal, ordinal));
        }
        Ok(())
    }

    /// Raw search rows normally move by message id; rows for markers or for
    /// messages no longer on the active path go. A runner omission also drops
    /// the source metadata, rowid-map entries and mapped FTS rows at that
    /// ordinal. Displaced FTS rows on a translated move still move by id.
    fn search_index(&self) -> Step {
        if let Some(border) = self.numbering.closed_through() {
            return self.closed_search(border);
        }
        if self.numbering.source_ordinals.is_some() {
            // Refuse unknown search positions unless the runner omitted them.
            let mut dropped = 0u64;
            for table in [
                "message_history_source",
                "message_history_fts",
                "message_fts_rowid_map",
            ] {
                let query = if table == "message_history_source" {
                    "SELECT message_ordinal,harness FROM message_history_source WHERE session_id=?1"
                        .into()
                } else if table == "message_history_fts" && self.numbering.translates_ids() {
                    // A displaced FTS row's ordinal is stale by definition.
                    // Its message id, not that ordinal, decides where it goes.
                    "SELECT DISTINCT f.message_ordinal,NULL,f.rowid FROM message_fts_rowid_map m JOIN message_history_fts f ON f.rowid=m.fts_rowid AND f.session_id=m.session_id WHERE m.session_id=?1".into()
                } else {
                    format!("SELECT message_ordinal,NULL FROM {table} WHERE session_id=?1")
                };
                let mut statement = self.conn.prepare(&query)?;
                let mut rows = statement.query([self.session])?;
                while let Some(row) = rows.next()? {
                    let ordinal = row.get(0)?;
                    if self.numbering.left_out_by_runner(ordinal) {
                        if table != "message_history_source"
                            || row.get::<_, String>(1)? == self.harness
                        {
                            dropped += 1;
                        }
                    } else {
                        self.check_position(table, ordinal)?;
                    }
                }
            }
            if dropped != 0 {
                self.stats.borrow_mut()["dropped_search_rows"] = dropped.into();
            }
        }
        if self.numbering.translates_ids()
            && self
                .destination
                .is_some_and(|(_, session)| session == self.session)
        {
            // A harness-only move has the same search positions under the
            // same session key. Leave paired rows in place while the source's
            // indexer may still replace them. Adopt unpaired legacy rows
            // without replacing a pointer that the indexer already wrote.
            let mapped = self.search_map()?;
            self.plan.phase("renumber/message_fts_rowid_map/adopt");
            for row in crate::move_batches::message_rows_with_positions(
                self.conn,
                &StorageId::own(self.session),
            )? {
                if mapped.contains_key(&row.id) {
                    continue;
                }
                let args = params![self.session, row.ordinal, row.id, row.mid];
                self.plan.execute(
                    "INSERT INTO message_fts_rowid_map (session_id,message_ordinal,fts_rowid)
                     SELECT ?1,?2,?3 WHERE EXISTS (SELECT 1 FROM message_history_fts
                         WHERE rowid=?3 AND session_id=?1 AND message_ordinal=?2 AND message_id=?4)
                     ON CONFLICT(session_id,message_ordinal) DO NOTHING",
                    args,
                )?;
                self.plan.execute(
                    "DELETE FROM message_history_fts WHERE rowid=?3 AND session_id=?1
                       AND message_ordinal=?2 AND message_id=?4
                       AND NOT EXISTS (SELECT 1 FROM message_fts_rowid_map
                           WHERE session_id=?1 AND message_ordinal=?2 AND fts_rowid=?3)",
                    args,
                )?;
            }
            let mut stmt = self.conn.prepare("SELECT message_ordinal,message_time_ms FROM message_fts_rowid_map WHERE session_id=?1")?;
            let rows = stmt.query_map([self.session], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in rows {
                let (ordinal, time) = row?;
                self.plan.note_moved_time(ordinal, time);
            }
            return Ok(());
        }
        self.plan.phase("renumber/message_history_source");
        let sources = crate::move_batches::search_source_rows(
            self.conn,
            &StorageName::own(self.harness, self.session),
        )?;
        self.stats.borrow_mut()["source_rows"] = sources
            .iter()
            .filter(|row| {
                !self.numbering.left_out_by_runner(row.ordinal)
                    && self.numbering.entry_of(&row.mid).flatten().is_some()
            })
            .count()
            .into();
        // Move the owner and id together so a new id can equal some other
        // row's old id without colliding with the source primary key.
        let translated = self.destination.filter(|_| self.numbering.translates_ids());
        if let Some(target) = translated {
            let rows = crate::move_batches::all_message_rows_for_rewrite(
                self.conn,
                &StorageId::own(self.session),
            )?;
            let mapped = self.search_map()?;
            let leftovers = rows
                .iter()
                .filter(|row| !mapped.contains_key(&row.id))
                .count();
            if leftovers != 0 {
                self.stats.borrow_mut()["unmapped_search_rows"] = leftovers.into();
            }
            let mut entries = HashSet::new();
            let removes_rows = rows.iter().any(|row| {
                !self
                    .numbering
                    .entry_of(&row.mid)
                    .flatten()
                    .is_some_and(|entry| entries.insert(entry))
            }) || (self.session == target.1
                && sources
                    .iter()
                    .any(|row| self.numbering.entry_of(&row.mid).flatten().is_none()));
            // Write the destination FTS owner before attaching any new
            // map entry. This order matters even when the message IDs agree.
            let changes_owner = self.session != target.1
                && !(rows.is_empty() && mapped.is_empty() && sources.is_empty());
            if changes_owner || self.numbering.maps_message_ids() || leftovers != 0 || removes_rows
            {
                self.stats.borrow_mut()["direct_search_rekey"] = true.into();
                return self.translated_search(target, rows, mapped);
            }
        }
        for crate::move_batches::SearchRow { mid, ordinal, .. } in sources {
            match self.numbering.entry_of(&mid).flatten().filter(|_| !self.numbering.left_out_by_runner(ordinal)) {
                Some(entry) => self.plan.execute(
                    "UPDATE message_history_source SET message_ordinal = ?1
                      WHERE session_id=?2 AND message_id=?3 AND harness=?4 AND message_ordinal=?5",
                     params![entry as i64, self.session, mid, self.harness, ordinal],
                )?,
                None => self.plan.execute(
                     "DELETE FROM message_history_source WHERE session_id=?1 AND message_id=?2 AND harness=?3 AND message_ordinal=?4",
                     params![self.session, mid, self.harness, ordinal],
                )?,
            };
        }
        self.plan.phase(crate::move_batches::FTS_PHASE);
        let rows = crate::move_batches::message_rows_with_positions(
            self.conn,
            &StorageId::own(self.session),
        )?;
        let ordinal_update = crate::move_batches::ordinal_update(self.conn)?;
        // A message can hold two search rows: an old indexer filed a row
        // under the id of the message after it (seen on a real head). The map
        // keeps one row per message number, so only one row per entry stays,
        // the newest, and the others are deleted with the rows of messages
        // the move doesn't keep. The count the end of the move checks is the
        // rows that stay.
        let mut newest: HashMap<u64, i64> = HashMap::new();
        for row in &rows {
            if self.numbering.left_out_by_runner(row.ordinal) {
                continue;
            }
            if let Some(entry) = self.numbering.entry_of(&row.mid).flatten() {
                let kept = newest.entry(entry).or_insert(row.id);
                *kept = (*kept).max(row.id);
            }
        }
        self.stats.borrow_mut()["search_rows"] = newest.len().into();
        let mut surviving_mids = HashMap::new();
        let mut done = HashSet::new();
        for crate::move_batches::SearchRow {
            id: rowid,
            mid,
            ordinal,
            ..
        } in rows
        {
            if !done.insert(rowid) {
                continue;
            }
            let entry = self.numbering.entry_of(&mid).flatten();
            if entry.is_some_and(|entry| newest.get(&entry) == Some(&rowid)) {
                surviving_mids.insert(rowid, mid.clone());
            }
            match entry.filter(|entry| newest.get(entry) == Some(&rowid)) {
                Some(entry) if ordinal_update == crate::move_batches::FTS_PUBLIC_ORDINAL_UPDATE => {
                    self.plan.execute_search(
                        ordinal_update,
                        params![entry as i64, rowid, self.session, mid, ordinal],
                        crate::move_batches::fts_body_bytes(self.conn, rowid)?,
                    )?
                }
                Some(entry) => self.plan.execute(
                    // The validated UNINDEXED content-column path avoids
                    // reindexing unchanged tokens on every small commit.
                    // No token count or ranking depends on this metadata;
                    // a different FTS layout uses its public UPDATE instead.
                    ordinal_update,
                    params![entry as i64, rowid, self.session, mid, ordinal],
                )?,
                None if ordinal_update == crate::move_batches::FTS_PUBLIC_ORDINAL_UPDATE => {
                    self.plan.execute_search(
                        crate::move_batches::FTS_DELETE,
                        params![rowid, self.session, mid, ordinal],
                        0,
                    )?
                }
                None => self.plan.execute(
                    crate::move_batches::FTS_DELETE,
                    params![rowid, self.session, mid, ordinal],
                )?,
            };
        }
        // The rowid map points each message number at its search row; it
        // follows the rows it points at.
        self.plan.phase("renumber/message_fts_rowid_map/delete");
        type MapRow = (i64, i64, Option<i64>, i64);
        let mapped: Vec<MapRow> = self
            .conn
            .prepare(
                "SELECT rowid, fts_rowid, message_time_ms, message_ordinal
                 FROM message_fts_rowid_map WHERE session_id=?1",
            )?
            .query_map(params![self.session], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        for (id, rowid, _, ordinal) in &mapped {
            self.plan.execute(
                 "DELETE FROM message_fts_rowid_map WHERE rowid=?1 AND session_id=?2 AND fts_rowid=?3 AND message_ordinal=?4",
                 params![id, self.session, rowid, ordinal],
            )?;
        }
        self.plan.phase("renumber/message_fts_rowid_map/insert");
        // Map each survivor, even when its old row did not have a pointer.
        let times: HashMap<_, _> = mapped
            .into_iter()
            .map(|(_, rowid, time, _)| (rowid, time))
            .collect();
        let ordered: BTreeMap<_, _> = newest.into_iter().collect();
        for (entry, rowid) in ordered {
            let ordinal = entry as i64;
            let time = times.get(&rowid).copied().flatten();
            let mid = &surviving_mids[&rowid];
            self.plan.note_moved_time(ordinal, time);
            self.plan.execute(
                "INSERT INTO message_fts_rowid_map (session_id, message_ordinal, fts_rowid, message_time_ms)
                      SELECT ?1,?2,?3,?4 WHERE EXISTS (
                          SELECT 1 FROM message_history_fts WHERE rowid=?3 AND session_id=?5 AND message_ordinal=?2 AND message_id=?6)",
                params![self.destination.map_or(self.session, |(_, session)| session), ordinal, rowid, time, self.session, mid],
            )?;
        }
        self.search_skips(translated)
    }

    // Messages the indexer skipped as too large are keyed by message id.
    fn search_skips(&self, translated: Option<(&str, &str)>) -> Step {
        let (low, high) = crate::move_batches::search_skip_bounds(self.session);
        let skips: Vec<(String, String)> = self
            .conn
            .prepare(crate::move_batches::SEARCH_SKIP_ROWS)?
            .query_map(params![low, high], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        self.plan.phase("renumber/message_index_skip");
        let mut inserts = Vec::new();
        let mut target_keys = HashSet::new();
        for (key, value) in skips {
            let Some(Ok(Value::Array(names))) = key
                .strip_prefix("message_index_skip:")
                .map(serde_json::from_str::<Value>)
            else {
                continue;
            };
            let (Some(owner), Some(mid)) = (
                names.first().and_then(Value::as_str),
                names.get(1).and_then(Value::as_str),
            ) else {
                continue;
            };
            if owner != self.session {
                continue;
            }
            let entry = self.numbering.entry_of(mid).flatten();
            if let Ok(record) = serde_json::from_str::<Value>(&value) {
                if let Some(ordinal) = record["ordinal"].as_i64() {
                    if self.numbering.closed_ordinal(ordinal) {
                        if let Some((_, session)) = self
                            .destination
                            .filter(|(_, session)| *session != self.session)
                        {
                            let target_key =
                                format!("message_index_skip:{}", serde_json::json!([session, mid]));
                            self.plan.execute("UPDATE schema_migrations_meta SET key=?1 WHERE key=?2 AND value=?3", params![target_key, key, value])?;
                        }
                        continue;
                    }
                    self.check_position("search skip", ordinal)?;
                }
            }
            match (entry, serde_json::from_str::<Value>(&value)) {
                (Some(entry), Ok(mut record)) if record.get("ordinal").is_some() => {
                    record["ordinal"] = (entry as i64).into();
                    if let Some((_, session)) = self.destination {
                        let dest_mid = if self.numbering.translates_ids() {
                            self.numbering
                                .destination_mid(entry as i64)
                                .expect("entry is in the destination list")
                        } else {
                            mid
                        };
                        let target_key = format!(
                            "message_index_skip:{}",
                            serde_json::json!([session, dest_mid])
                        );
                        if translated.is_some() && !target_keys.insert(target_key.clone()) {
                            self.obstacle("invalid_search_skip", 1, Failure(format!("invalid_search_skip: multiple source markers map to {target_key}")))?;
                            continue;
                        }
                        let new_value = record.to_string();
                        if translated.is_some_and(|(_, session)| session == self.session) {
                            self.plan.execute(
                                "DELETE FROM schema_migrations_meta WHERE key=?1 AND value=?2",
                                params![key, value],
                            )?;
                            inserts.push((target_key, new_value));
                        } else {
                            self.plan.execute(
                                "UPDATE schema_migrations_meta SET key=?1,value=?2 WHERE key=?3 AND value=?4",
                                params![target_key, new_value, key, value],
                            )?;
                        }
                    } else {
                        self.plan.execute(
                            "UPDATE schema_migrations_meta SET value=?1 WHERE key=?2 AND value=?3",
                            params![record.to_string(), key, value],
                        )?;
                    }
                }
                (Some(entry), _) if translated.is_some() => {
                    let dest_mid = self
                        .numbering
                        .destination_mid(entry as i64)
                        .expect("entry is in the destination list");
                    let target_key = format!(
                        "message_index_skip:{}",
                        serde_json::json!([translated.unwrap().1, dest_mid])
                    );
                    if !target_keys.insert(target_key.clone()) {
                        self.obstacle(
                            "invalid_search_skip",
                            1,
                            Failure(format!(
                                "invalid_search_skip: multiple source markers map to {target_key}"
                            )),
                        )?;
                        continue;
                    }
                    if translated.is_some_and(|(_, session)| session == self.session) {
                        self.plan.execute(
                            "DELETE FROM schema_migrations_meta WHERE key=?1 AND value=?2",
                            params![key, value],
                        )?;
                        inserts.push((target_key, value));
                    } else {
                        self.plan.execute(
                            "UPDATE schema_migrations_meta SET key=?1 WHERE key=?2 AND value=?3",
                            params![target_key, key, value],
                        )?;
                    }
                }
                (Some(_), _) => {}
                (None, _) => {
                    self.plan.execute(
                        "DELETE FROM schema_migrations_meta WHERE key=?1 AND value=?2",
                        params![key, value],
                    )?;
                }
            }
        }
        for (key, value) in inserts {
            self.plan.execute(
                "INSERT INTO schema_migrations_meta(key,value) VALUES (?1,?2)",
                params![key, value],
            )?;
        }
        Ok(())
    }
}

fn range_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, i64, i64)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

/// Rows whose `source_candidate_provenance` cites a session's messages.
#[derive(Clone, Copy)]
enum Provenance {
    /// Global memories moved from the old user-memory table, which keep
    /// their candidates' provenance in `metadata_json`.
    UserMemories,
    Primers,
}

impl Provenance {
    /// The name the plan's phases and errors use.
    fn name(self) -> &'static str {
        match self {
            Provenance::UserMemories => "user_memories",
            Provenance::Primers => "primers",
        }
    }

    fn has_harness(self) -> bool {
        matches!(self, Provenance::Primers)
    }

    fn from(self) -> &'static str {
        match self {
            Provenance::UserMemories => "memories",
            Provenance::Primers => "primers",
        }
    }

    fn filter(self) -> &'static str {
        match self {
            Provenance::UserMemories => "level = 'global'",
            Provenance::Primers => "1",
        }
    }

    fn column(self) -> &'static str {
        match self {
            Provenance::UserMemories => {
                "json_extract(metadata_json, '$.source_candidate_provenance')"
            }
            Provenance::Primers => "source_candidate_provenance",
        }
    }

    fn update(self) -> String {
        match self {
            Provenance::UserMemories => "UPDATE memories
                SET metadata_json = json_set(metadata_json, '$.source_candidate_provenance', ?1)
                WHERE id = ?2 AND level = 'global' AND json_extract(metadata_json, '$.source_candidate_provenance') = ?3"
                .into(),
            Provenance::Primers => {
                "UPDATE primers SET source_candidate_provenance = ?1 WHERE id = ?2 AND source_candidate_provenance = ?3".into()
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod runner_tests;

#[cfg(test)]
mod checksum_tests {
    use super::*;

    #[test]
    fn runner_numbering_checksum_keeps_the_recorded_move_valid_after_parts_arrive() {
        let recorded: crate::move_in::MoveRequest = serde_json::from_slice(include_bytes!(
            "../testdata/broca-harness-move-onto-1204/sealed-list.json"
        ))
        .unwrap();
        let mut rows = recorded.messages.unwrap();
        // The checksum of the recorded coordinates using the original row shape.
        let expected = "runner:39a67e56993904f20d313799627f64776111376249faf9c9d1ed707d7ab7d9e1";
        assert_eq!(Numbering::runner_checksum(&rows), expected);

        rows[0].numbers.push(PartNumber {
            part: 0,
            number: 41,
        });
        rows[0].parts.push(HostPart {
            part: "text-key".into(),
            edit_id: Some("41".into()),
            digest: Some("native-digest".into()),
            kind: "text".into(),
            text_ordinal: Some(0),
            empty: false,
            call_id: None,
            signed: false,
        });
        rows[0].source_parts = Some(vec![Some(1)]);
        assert_eq!(Numbering::runner_checksum(&rows), expected);

        rows[0].entry = Some(2);
        assert_ne!(Numbering::runner_checksum(&rows), expected);
    }
}
